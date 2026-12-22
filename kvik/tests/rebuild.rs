//! `Store::rebuild(Rebuild::Derived)` (restore design 2.5, 4.4, I-12): the trees are recomputed from the facts, no
//! fact or manifest file changes, and `REBUILD` makes an interrupted rebuild finish at the next start.

mod common;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::block_on;
use common::durable::{World, gauge, num};
use kvik::{Aggregate, BackupError, Rebuild, SeriesId, Store, TreeConfig, Window};
use kvik_log::fs::FaultOp;

const MARKER: &str = "REBUILD";

fn open(w: &World) -> Store {
    let mut tree = TreeConfig::default();
    tree.enabled = true;
    block_on(Store::open(w.config().tree(tree))).unwrap()
}

fn fill(name: &str) -> (World, Store, Vec<SeriesId>) {
    let w = World::new(name);
    let s = open(&w);
    let ids: Vec<SeriesId> = (0..3)
        .map(|k| block_on(s.define_series(gauge(&format!("site/meter/p{k}")))).unwrap())
        .collect();
    for i in 0..400 {
        let r: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(k, &g)| num(g, i * 60, (i as f64) * (k as f64 + 1.0)))
            .collect();
        block_on(s.emit(&r)).unwrap();
    }
    common::settle::settle_retrying(|| s.settle());
    (w, s, ids)
}

/// Every file outside the tree directory, by path.
fn facts_and_manifest(w: &World) -> BTreeMap<PathBuf, Vec<u8>> {
    let tree = Path::new(&w.dir).join("tree");
    w.fs.paths()
        .into_iter()
        .filter(|p| !p.starts_with(&tree) && !p.ends_with("LOCK"))
        .filter_map(|p| w.fs.read(&p).map(|b| (p, b)))
        .collect()
}

fn answers(s: &Store, ids: &[SeriesId]) -> Vec<String> {
    let r = s.reader();
    ids.iter()
        .flat_map(|&g| {
            [Aggregate::Avg, Aggregate::Max, Aggregate::Min].map(|a| {
                let range = common::at(0)..common::at(400 * 60);
                format!("{:?}", r.window(g, Window::absolute(range), a))
            })
        })
        .chain(ids.iter().map(|&g| {
            format!(
                "{:?}",
                r.window(
                    g,
                    Window::rolling(Duration::from_secs(3600)),
                    Aggregate::Avg
                )
            )
        }))
        .collect()
}

fn marker(w: &World) -> PathBuf {
    Path::new(&w.dir).join(MARKER)
}

/// The trees as a fresh start builds them from the facts alone: the oracle of I-12.
fn from_the_facts(w: &World, s: Store, ids: &[SeriesId]) -> Vec<String> {
    block_on(s.shutdown()).unwrap();
    drop(s);
    let tree = Path::new(&w.dir).join("tree");
    for p in w.fs.paths().into_iter().filter(|p| p.starts_with(&tree)) {
        use kvik::env::Fs;
        w.fs.remove_file(&p).unwrap();
    }
    let s = open(w);
    common::settle::settle_retrying(|| s.settle());
    let a = answers(&s, ids);
    block_on(s.shutdown()).unwrap();
    a
}

#[test]
fn a_rebuild_leaves_every_fact_and_manifest_file_byte_identical_and_the_trees_equal_to_the_facts() {
    let (w, s, ids) = fill("rebuild-i12");
    let before = facts_and_manifest(&w);
    block_on(s.rebuild(Rebuild::Derived)).unwrap();
    assert_eq!(
        facts_and_manifest(&w),
        before,
        "a fact or manifest file changed"
    );
    assert!(
        w.fs.read(&marker(&w)).is_none(),
        "the marker outlived the rebuild"
    );
    let rebuilt = answers(&s, &ids);
    assert_eq!(rebuilt, from_the_facts(&w, s, &ids));
}

#[test]
fn a_rebuild_is_refused_while_the_store_is_read_only() {
    let (w, s, ids) = fill("rebuild-read-only");
    w.fs.fail_syncs(true);
    let _ = block_on(s.emit(&[num(ids[0], 400 * 60, 1.0)]));
    w.fs.fail_syncs(false);
    let r = block_on(s.rebuild(Rebuild::Derived));
    assert!(matches!(r, Err(BackupError::ReadOnly(_))), "{r:?}");
    assert!(
        w.fs.read(&marker(&w)).is_none(),
        "a refused rebuild wrote its marker"
    );
}

#[test]
fn rebuild_interrupted_is_finished_by_the_next_start() {
    let (mut w, s, ids) = fill("rebuild-interrupted");
    w.fs.fail_nth(FaultOp::SyncDir, &w.dir, 0, io::ErrorKind::Other);
    let first = block_on(s.rebuild(Rebuild::Derived));
    assert!(
        matches!(first, Err(BackupError::Rebuild { .. })),
        "{first:?}"
    );
    w.power_loss(s);
    let s = open(&w);
    common::settle::settle_retrying(|| s.settle());
    assert!(
        w.fs.read(&marker(&w)).is_none(),
        "the start's rebuild left its marker"
    );
    let rebuilt = answers(&s, &ids);
    assert_eq!(rebuilt, from_the_facts(&w, s, &ids));
}

#[test]
fn a_marker_on_disk_makes_the_start_rebuild_and_the_settle_remove_it() {
    let (w, s, ids) = fill("rebuild-marker-at-start");
    block_on(s.shutdown()).unwrap();
    drop(s);
    {
        use kvik::env::{Fs, OpenMode};
        let f = w.fs.open(&marker(&w), OpenMode::CreateNew).unwrap();
        f.write_at(b"1 1\n", 0).unwrap();
        f.sync_all().unwrap();
    }
    let s = open(&w);
    assert!(w.fs.read(&marker(&w)).is_some());
    common::settle::settle_retrying(|| s.settle());
    assert!(w.fs.read(&marker(&w)).is_none());
    let rebuilt = answers(&s, &ids);
    assert_eq!(rebuilt, from_the_facts(&w, s, &ids));
}

#[test]
fn a_fault_at_each_write_of_the_marker_fails_the_rebuild_and_the_next_rebuild_succeeds() {
    for (k, op) in [
        FaultOp::Create,
        FaultOp::Write,
        FaultOp::Sync,
        FaultOp::Rename,
    ]
    .into_iter()
    .enumerate()
    {
        let (w, s, ids) = fill(&format!("rebuild-fault-{k}"));
        let before = facts_and_manifest(&w);
        w.fs.fail_nth(op, MARKER, 0, io::ErrorKind::Other);
        let r = block_on(s.rebuild(Rebuild::Derived));
        assert!(
            matches!(r, Err(BackupError::Rebuild { .. })),
            "{op:?}: {r:?}"
        );
        assert!(
            w.fs.read(&marker(&w)).is_none(),
            "{op:?}: a failed marker write left the marker"
        );
        block_on(s.rebuild(Rebuild::Derived)).unwrap();
        assert!(w.fs.read(&marker(&w)).is_none());
        let after: BTreeMap<_, _> = facts_and_manifest(&w)
            .into_iter()
            .filter(|(p, _)| !p.ends_with(format!("{MARKER}.tmp")))
            .collect();
        assert_eq!(after, before, "{op:?}");
        let rebuilt = answers(&s, &ids);
        assert_eq!(rebuilt, from_the_facts(&w, s, &ids), "{op:?}");
    }
}

fn tree_files(w: &World) -> BTreeMap<PathBuf, Vec<u8>> {
    let tree = Path::new(&w.dir).join("tree");
    w.fs.paths()
        .into_iter()
        .filter(|p| p.starts_with(&tree))
        .filter_map(|p| w.fs.read(&p).map(|b| (p, b)))
        .collect()
}

#[test]
fn a_rebuild_rewrites_the_trees_of_a_settled_store() {
    let (w, s, _) = fill("rebuild-rewrites");
    let before = tree_files(&w);
    common::settle::settle_retrying(|| s.settle());
    assert_eq!(
        tree_files(&w),
        before,
        "a settled store's tree changed on its own"
    );
    block_on(s.rebuild(Rebuild::Derived)).unwrap();
    assert!(tree_files(&w) != before, "the rebuild wrote no tree file");
}

#[test]
fn a_start_that_finds_the_marker_rewrites_the_trees() {
    let (w, s, _) = fill("rebuild-start-rewrites");
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = open(&w);
    common::settle::settle_retrying(|| s.settle());
    let before = tree_files(&w);
    block_on(s.shutdown()).unwrap();
    drop(s);
    {
        use kvik::env::{Fs, OpenMode};
        let f = w.fs.open(&marker(&w), OpenMode::CreateNew).unwrap();
        f.write_at(b"1 1\n", 0).unwrap();
        f.sync_all().unwrap();
    }
    let s = open(&w);
    common::settle::settle_retrying(|| s.settle());
    assert_ne!(
        tree_files(&w),
        before,
        "the start's rebuild wrote no tree file"
    );
    block_on(s.shutdown()).unwrap();
}

#[test]
fn the_marker_rename_is_made_durable_by_a_directory_sync_before_any_tree_write() {
    let (w, s, _) = fill("rebuild-marker-order");
    w.fs.clear_ops();
    block_on(s.rebuild(Rebuild::Derived)).unwrap();
    let ops = w.fs.ops();
    let dir = Path::new(&w.dir);
    let renamed = ops
        .iter()
        .position(|o| o.op == FaultOp::Rename && o.path == marker(&w))
        .expect("the marker was renamed into place");
    let synced = ops[renamed..]
        .iter()
        .position(|o| o.op == FaultOp::SyncDir && o.path == dir)
        .map(|i| i + renamed)
        .expect("no directory sync after the rename");
    let tree = dir.join("tree");
    assert!(
        !ops[renamed..synced]
            .iter()
            .any(|o| o.path.starts_with(&tree)),
        "a tree write came before the marker was durable"
    );
}

fn open_tree_off(w: &World) -> Store {
    block_on(Store::open(
        w.config().tree(TreeConfig::default().enabled(false)),
    ))
    .unwrap()
}

fn put_marker(w: &World) {
    use kvik::env::{Fs, OpenMode};
    let f = w.fs.open(&marker(w), OpenMode::CreateNew).unwrap();
    f.write_at(b"1 1\n", 0).unwrap();
    f.sync_all().unwrap();
}

fn shut(s: Store) {
    block_on(s.shutdown()).unwrap();
}

/// Q-8460: a rebuild mark of unknown outcome does not hold `settle`.
#[test]
fn a_settle_returns_after_an_entry_of_unknown_outcome() {
    let (w, s, ids) = fill("rebuild-unknown-outcome");
    w.fs.fail_syncs(true);
    assert!(block_on(s.retire(ids[0], common::at(400 * 60))).is_err());
    w.fs.fail_syncs(false);
    let s = std::sync::Arc::new(s);
    let (tx, rx) = std::sync::mpsc::channel();
    let s2 = s.clone();
    std::thread::spawn(move || tx.send(s2.settle().is_ok()));
    assert!(
        rx.recv_timeout(Duration::from_secs(30)).is_ok(),
        "settle did not return in 30 s"
    );
}

/// Q-8461: the owed rebuild outlives a start with no tree job.
#[test]
fn a_settle_with_the_tree_off_keeps_the_marker_for_a_start_with_the_tree_on() {
    let (w, s, ids) = fill("rebuild-tree-off-settle");
    shut(s);
    put_marker(&w);
    let s = open_tree_off(&w);
    common::settle::settle_retrying(|| s.settle());
    assert!(w.fs.read(&marker(&w)).is_some(), "the marker was removed");
    shut(s);
    let s = open(&w);
    common::settle::settle_retrying(|| s.settle());
    assert!(w.fs.read(&marker(&w)).is_none());
    let rebuilt = answers(&s, &ids);
    assert_eq!(rebuilt, from_the_facts(&w, s, &ids));
}

#[test]
fn a_rebuild_with_the_tree_off_is_refused_and_writes_no_marker() {
    let (w, s, _) = fill("rebuild-tree-off-call");
    shut(s);
    let s = open_tree_off(&w);
    let r = block_on(s.rebuild(Rebuild::Derived));
    assert!(matches!(r, Err(BackupError::Rebuild { .. })), "{r:?}");
    assert!(w.fs.paths().iter().all(|p| !p.ends_with(MARKER)));
}

/// Q-8221: a start beside the marker reads the log, not a seed.
#[test]
fn a_start_beside_the_marker_is_not_seeded() {
    let w = World::new("rebuild-start-unseeded");
    let sealing = || {
        let mut c = w.config();
        c.log.seal_interval = Duration::from_millis(300);
        block_on(Store::open(c)).unwrap()
    };
    let mut s = sealing();
    let g = block_on(s.define_series(gauge("site/meter/p0"))).unwrap();
    let r: Vec<_> = (0..50).map(|k| num(g, k * 60, k as f64)).collect();
    block_on(s.emit(&r)).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !s.stats().ingest.start_seeded {
        assert!(
            std::time::Instant::now() < deadline,
            "control: no start was seeded"
        );
        std::thread::sleep(Duration::from_millis(400));
        common::settle::settle_retrying(|| s.settle());
        shut(s);
        s = sealing();
    }
    let seeded = s;
    shut(seeded);
    put_marker(&w);
    let s = sealing();
    assert!(!s.stats().ingest.start_seeded);
    shut(s);
}

#[test]
fn a_settle_whose_marker_removal_fails_removes_it_on_the_next_settle() {
    let (w, s, _) = fill("rebuild-remove-fails");
    shut(s);
    put_marker(&w);
    let s = open(&w);
    w.fs.fail_nth(FaultOp::Remove, MARKER, 0, io::ErrorKind::Other);
    assert!(s.settle().is_err());
    assert!(w.fs.read(&marker(&w)).is_some());
    common::settle::settle_retrying(|| s.settle());
    assert!(w.fs.read(&marker(&w)).is_none());
    shut(s);
}

#[test]
fn the_marker_removal_is_made_durable_by_a_directory_sync() {
    let (w, s, _) = fill("rebuild-remove-durable");
    w.fs.clear_ops();
    block_on(s.rebuild(Rebuild::Derived)).unwrap();
    let ops = w.fs.ops();
    let removed = ops
        .iter()
        .position(|o| o.op == FaultOp::Remove && o.path == marker(&w))
        .expect("the marker was removed");
    assert!(
        ops[removed..]
            .iter()
            .any(|o| o.op == FaultOp::SyncDir && o.path == Path::new(&w.dir)),
        "no directory sync after the removal"
    );
}

#[test]
fn a_rebuild_after_shutdown_is_refused_and_writes_no_marker() {
    let (w, s, _) = fill("rebuild-after-shutdown");
    block_on(s.shutdown()).unwrap();
    assert!(block_on(s.rebuild(Rebuild::Derived)).is_err());
    assert!(w.fs.paths().iter().all(|p| !p.ends_with(MARKER)));
}
