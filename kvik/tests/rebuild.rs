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
    s.settle().unwrap();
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
    s.settle().unwrap();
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
    s.settle().unwrap();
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
    s.settle().unwrap();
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
