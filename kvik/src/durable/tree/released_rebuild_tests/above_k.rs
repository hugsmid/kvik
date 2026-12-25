//! The log released above the root's K, which the start's scan would pass over in silence (format-tree.md T.12
//! Released log): the tree starts again, and every read gives what the facts give.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use kvik_log::fs::{FaultOp, Fs, OpenMode};
use kvik_tree::root::CHECKED_MINOR;

use super::*;
use crate::durable::reader::DurableReader;
use crate::durable::tree::job::HAND_STEPPED_AT_OPEN;
use crate::durable::windows::nodes::NODES_USED;
use crate::durable::windows::{buckets, window_of};
use crate::read::{Aggregate, CalendarWindow, Resolution, Window};
use crate::time::TimeRange;

/// 175 facts over the three hours up to `T0`, and a root over them.
fn rooted(name: &str) -> (ChunkRig, Root) {
    let rig = ChunkRig::new(name, 1);
    let first: Vec<(usize, i64, f64)> = (0..175)
        .map(|k| (0, -3 * HOUR + k * 61 * S, k as f64 / 4.0))
        .collect();
    rig.emit(&first);
    let (root, _) = checkpointed(&rig);
    (rig, root)
}

fn restart(rig: &mut ChunkRig, tree: bool) {
    rig.w.shutdown().unwrap();
    rig.config.tree.enabled = tree;
    rig.reopen();
}

/// `rows`, then eight days in further segments, all but the last of them compacted.
fn go_on(rig: &mut ChunkRig, rows: &[(usize, i64, f64)]) {
    rig.emit(rows);
    rig.seal_then(&[(0, 7 * HOUR, 2.0)]);
    rig.clock.advance(Duration::from_nanos(8 * DAY as u64));
    rig.seal_then(&[(0, 8 * DAY, 3.0)]);
    rig.seal_then(&[(0, 8 * DAY + 2 * HOUR, 4.0)]);
    assert!(rig.compact() > 0);
}

fn late() -> Vec<(usize, i64, f64)> {
    (0..100)
        .map(|k| (0, -3 * HOUR + 30 * S + k * 61 * S, 1_000.0))
        .collect()
}

/// Reads over the first day and the calendar's, by the tree and by the facts; returns the nodes the tree gave.
fn tree_agrees(rig: &ChunkRig, at: &str) -> u64 {
    let r: Arc<DurableReader> = Arc::new(rig.reader());
    let id = rig.ids[0];
    let range = TimeRange::new(Timestamp(T0 - 3 * HOUR), Timestamp(T0 + 6 * HOUR));
    let calendar = |window| Window::Calendar { window, zone: None };
    let windows = [
        Window::Absolute(range),
        calendar(CalendarWindow::Day(-8)),
        calendar(CalendarWindow::Day(0)),
        calendar(CalendarWindow::ThisMonth),
        calendar(CalendarWindow::Month(-1)),
    ];
    let before = NODES_USED.with(std::cell::Cell::get);
    let both = |read: &dyn Fn() -> String, what: String| {
        r.no_tree.store(true, Relaxed);
        let facts = read();
        r.no_tree.store(false, Relaxed);
        assert_eq!(read(), facts, "{at}: {what}");
    };
    for w in &windows {
        for agg in [Aggregate::Count, Aggregate::Max, Aggregate::Avg] {
            both(
                &|| format!("{:?}", window_of(&r, &[id], w, &agg)),
                format!("{agg:?} over {w:?}"),
            );
        }
    }
    let hourly = Resolution::Step(Duration::from_secs(3_600));
    both(
        &|| format!("{:?}", buckets(&r, id, range, hourly)),
        "hourly buckets".into(),
    );
    NODES_USED.with(std::cell::Cell::get) - before
}

fn floor(rig: &ChunkRig) -> u64 {
    newest_root(&rig.fs, &rig.dir).floor
}

/// Every root as an earlier build writes it, which sets no minor version.
fn as_an_earlier_build(rig: &ChunkRig) {
    let tree = rig.dir.join(kvik_tree::write::DIR);
    for e in rig.fs.read_dir(&tree).unwrap() {
        if !crate::durable::tree::tests::is_root(&e.name) {
            continue;
        }
        let path = tree.join(&e.name);
        let bytes = kvik_tree::write::read_file(&rig.fs, &path, kvik_log::fs::NO_LIMIT).unwrap();
        let mut root = Root::decode(&bytes).unwrap();
        root.header.format_minor = 0;
        rig.fs.remove_file(&path).unwrap();
        let f = rig.fs.open(&path, OpenMode::CreateNew).unwrap();
        f.write_at(&root.encode().unwrap(), 0).unwrap();
        f.sync_all().unwrap();
    }
}

#[test]
fn a_tree_turned_on_over_a_release_above_its_root_starts_again() {
    let new_time: Vec<(usize, i64, f64)> = (0..350).map(|k| (0, k * 61 * S, 1_000.0)).collect();
    for (name, rows) in [("above-late", late()), ("above-new-time", new_time)] {
        for released in [false, true] {
            let at = format!("{name}, released {released}");
            let (mut rig, root) = rooted(&format!("{name}-{released}"));
            restart(&mut rig, false);
            go_on(&mut rig, &rows);
            if released {
                assert!(release(&rig, 9) > 0);
            }
            tree_agrees(&rig, &format!("{at}, tree off"));
            restart(&mut rig, true);
            let (after, _) = checkpointed(&rig);
            assert_eq!(after.floor > root.floor, released, "{at}");
            assert!(tree_agrees(&rig, &format!("{at}, tree on")) > 0, "{at}");
        }
    }
}

/// The third turn is a downgrade: the earlier build wrote its own root over the checked one.
#[test]
fn an_earlier_builds_root_over_a_released_log_is_discarded_once() {
    let (mut rig, _) = rooted("above-old-root");
    go_on(&mut rig, &late());
    checkpointed(&rig);
    assert!(release(&rig, 9) > 0);
    for turn in 0..3 {
        rig.w.shutdown().unwrap();
        as_an_earlier_build(&rig);
        let before = floor(&rig);
        assert_eq!(tree_agrees(&rig, "an earlier build's root"), 0);
        rig.reopen();
        checkpointed(&rig);
        let after = floor(&rig);
        assert!(after > before, "turn {turn}");
        assert_eq!(
            newest_root(&rig.fs, &rig.dir).header.format_minor,
            CHECKED_MINOR
        );
        restart(&mut rig, true);
        checkpointed(&rig);
        assert_eq!(floor(&rig), after, "turn {turn}: once");
        assert!(tree_agrees(&rig, "rebuilt") > 0);
    }
}

#[test]
fn an_earlier_builds_root_is_kept_while_the_log_has_released_nothing() {
    let (mut rig, _) = rooted("above-old-kept");
    go_on(&mut rig, &late());
    checkpointed(&rig);
    rig.w.shutdown().unwrap();
    as_an_earlier_build(&rig);
    let before = newest_root(&rig.fs, &rig.dir);
    assert!(tree_agrees(&rig, "an earlier build's root") > 0);
    rig.reopen();
    checkpointed(&rig);
    let after = newest_root(&rig.fs, &rig.dir);
    assert_eq!(after.floor, before.floor);
    assert!(before.parts.iter().any(|p| after.parts.contains(p)));
}

#[test]
fn checkpoints_that_fail_until_the_segments_are_released_leave_no_wrong_tree() {
    let (mut rig, root) = rooted("above-failing");
    let fail = |rig: &ChunkRig| {
        for _ in 0..2_000 {
            let kind = std::io::ErrorKind::StorageFull;
            rig.fs.fail_nth(FaultOp::Create, "/tree/", 0, kind);
        }
    };
    fail(&rig);
    go_on(&mut rig, &late());
    assert!(release(&rig, 9) > 0);
    let synced = rig.w.log().as_ref().unwrap().sync_mark().unwrap();
    let job = rig.w.tree.as_ref().unwrap();
    for _ in 0..50 {
        job.step(synced, later(INTERVAL), false);
    }
    assert_eq!(newest_root(&rig.fs, &rig.dir).checkpoint, root.checkpoint);
    tree_agrees(&rig, "another reader beside the failing job");
    let _ = rig.w.shutdown();
    assert_eq!(newest_root(&rig.fs, &rig.dir).checkpoint, root.checkpoint);
    rig.fs.restart();
    rig.reopen();
    let (after, _) = checkpointed(&rig);
    assert!(after.floor > root.floor);
    assert!(tree_agrees(&rig, "started again") > 0);
}

#[test]
fn a_discard_the_disk_refuses_is_tried_again_and_a_clean_stop_publishes_nothing_of_the_old_tree() {
    for op in [FaultOp::Create, FaultOp::Sync] {
        for step in [false, true] {
            let at = format!("{op:?}, stepped {step}");
            let (mut rig, root) = rooted(&format!("above-refused-{op:?}-{step}"));
            restart(&mut rig, false);
            go_on(&mut rig, &late());
            assert!(release(&rig, 9) > 0);
            rig.w.shutdown().unwrap();
            rig.config.tree.enabled = true;
            let kind = std::io::ErrorKind::StorageFull;
            rig.fs.fail_nth(op, "/tree/", 0, kind);
            // A step of `kvik-maint` would meet the fault first.
            HAND_STEPPED_AT_OPEN.set(true);
            rig.reopen();
            HAND_STEPPED_AT_OPEN.set(false);
            let synced = rig.w.log().as_ref().unwrap().sync_mark().unwrap();
            let job = rig.w.tree.as_ref().unwrap();
            job.step(synced, Duration::ZERO, false);
            assert_eq!(floor(&rig), root.floor, "{at}: refused");
            if step {
                checkpointed(&rig);
                assert!(floor(&rig) > root.floor, "{at}");
            }
            rig.w.shutdown().unwrap();
            tree_agrees(&rig, &format!("{at}, stopped"));
            rig.reopen();
            checkpointed(&rig);
            assert!(floor(&rig) > root.floor, "{at}");
            assert!(tree_agrees(&rig, &format!("{at}, opened again")) > 0);
        }
    }
}

#[test]
fn a_store_without_a_manifest_released_nothing_and_one_that_does_not_read_may_have() {
    let fs = kvik_log::fs::MemFs::new();
    let mut env = crate::env::Env::test(crate::env::ManualClock::new(crate::Timestamp(0)));
    env.fs = Arc::new(fs.clone());
    let dir = std::path::Path::new("tree-unit/ever-released");
    let ever = || crate::durable::tree::stretch::ever_released(dir, &env, &[0; 16]).unwrap();
    assert!(!ever());
    fs.create_dir_all(dir).unwrap();
    let path = dir.join(kvik_log::store::MANIFEST);
    fs.open(&path, kvik_log::fs::OpenMode::CreateNew).unwrap();
    fs.poke(&path, 0, &[0xff; 128]);
    assert!(ever());
}
