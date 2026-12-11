//! The premise of the node version (tree design Amendment 2, A2.2): a rebuild after compaction and release reads the
//! same rows at the same positions, so it gives the same entries and `as_of` as the tree before the release.

use std::collections::BTreeMap;
use std::time::Duration;

use kvik_files::release::Rules;
use kvik_log::lease::LeaseTable;
use kvik_tree::root::Root;
use kvik_tree::set::{self, Key, Seen};

use super::job::INTERVAL;
use super::rebuild_tests::{assert_t3, newest_root, remove_tree};
use super::tests::{later, tree_state};
use crate::durable::read::chunk_rig::{ChunkRig, T0};
use crate::durable::release_executor::{Did, Inputs, Releaser};
use crate::env::Monotonic;
use crate::series::{ChangedAtKind, Kind, SeriesSpec, ValueType};
use crate::time::Timestamp;
use crate::types::{Intent, Reading, Value};

const S: i64 = 1_000_000_000;
const MIN: i64 = 60 * S;
const HOUR: i64 = 60 * MIN;
const DAY: i64 = 24 * HOUR;

fn reading(rig: &ChunkRig, k: usize, t: i64, v: f64, changed_at: Option<u64>) -> Reading {
    let mut r = Reading::new(rig.ids[k], Timestamp(T0 + t), Value::F64(v));
    r.changed_at = changed_at;
    r
}

/// Steps the tree job until a root at the synced mark covers the quarter-hour level everywhere.
fn checkpointed(rig: &ChunkRig) -> (Root, BTreeMap<Key, Seen>) {
    let job = rig.w.tree.as_ref().expect("the tree is on");
    rig.w.reader().unwrap().with_latest(|_| Ok(())).unwrap();
    let synced = rig.w.log().as_ref().unwrap().sync_mark().unwrap();
    for _ in 0..10_000 {
        job.step(synced, later(INTERVAL), false);
        let tree = rig.dir.join(kvik_tree::write::DIR);
        let has_root = kvik_log::fs::Fs::read_dir(&rig.fs, &tree)
            .is_ok_and(|es| es.iter().any(|e| super::tests::is_root(&e.name)));
        if has_root {
            let r = newest_root(&rig.fs, &rig.dir);
            if r.checkpoint >= synced && set::covered(&r, 2, i64::MIN / 2, i64::MAX / 2) {
                return tree_state(&rig.fs, &rig.dir);
            }
        }
    }
    panic!("no root at the synced mark covering the quarter-hour level");
}

/// Runs the releaser to rest with the process `days` old on the monotonic clock, the reader reading the latest
/// between rounds so its lease moves past the release records; returns the segments released.
fn release(rig: &ChunkRig, days: u64) -> u64 {
    let rules = Rules {
        release_after: Some(Duration::from_secs(7 * 24 * 3_600)),
        grace: Duration::from_secs(3_600),
    };
    let boot = rig.config.env.boot.current().unwrap_or_default();
    let mut rel = Releaser::new(Monotonic(0), rules);
    let mut leases = LeaseTable::new(boot);
    for round in 0..4 {
        release_round(rig, &mut rel, &mut leases, days + round);
        rig.w.reader().unwrap().with_latest(|_| Ok(())).unwrap();
    }
    let s = rel.stats();
    s.released_segments
}

fn release_round(rig: &ChunkRig, rel: &mut Releaser, leases: &mut LeaseTable, days: u64) {
    let slot = rig
        .w
        .manifest
        .as_ref()
        .and_then(|m| m.slot.clone())
        .unwrap();
    let mut d = slot.drive().unwrap();
    let damaged = kvik_files::damage::Damaged::default();
    let x = Inputs {
        fs: &rig.fs,
        dir: &rig.dir,
        store_id: rig.w.store_id,
        now: rig.clock.wall().0,
        synchronised: true,
        monotonic: Monotonic(days * 86_400_000_000_000),
        damaged: &damaged,
        backup: false,
        budget: 1 << 20,
    };
    for _ in 0..1_000_000 {
        match rel.step(&mut *d, &x, leases).unwrap() {
            Did::Nothing | Did::Held(_) => break,
            _ => {}
        }
    }
}

#[test]
fn a_tree_rebuilt_after_its_segments_were_released_equals_the_tree_before() {
    let mut rig = ChunkRig::new("released-rebuild", 1);
    let spec = SeriesSpec::new(
        "a/b/v",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    )
    .versioned(ChangedAtKind::Version);
    let v = rig.define(&spec);

    let first: Vec<(usize, i64, f64)> = (0..120)
        .map(|k| (0, -3 * HOUR + k * 61 * S, k as f64 / 4.0))
        .collect();
    rig.emit(&first);
    let ranked = [
        reading(&rig, v, -2 * HOUR, 1.0, Some(5)),
        reading(&rig, v, -HOUR - 7 * MIN, 2.0, Some(3)),
    ];
    assert!(rig.emit_readings(&ranked, Intent::Normal));
    rig.seal_then(&[(0, -5 * HOUR, 7.0), (0, -5 * HOUR + 600 * S, -1.0)]);
    let revised = [
        reading(&rig, 0, -3 * HOUR + 61 * S, 99.0, None),
        reading(&rig, 0, -3 * HOUR + 4 * 61 * S, 1.5, None),
    ];
    assert!(rig.emit_readings(&revised, Intent::Revise));
    // One outranked (a lower version than the fact held) and one that outranks (a higher one).
    let versions = [
        reading(&rig, v, -2 * HOUR, 9.0, Some(3)),
        reading(&rig, v, -HOUR - 7 * MIN, 4.0, Some(8)),
    ];
    rig.emit_readings(&versions, Intent::Normal);
    rig.seal_then(&[(0, 30 * S, 2.0)]);
    rig.clock.advance(Duration::from_nanos(8 * DAY as u64));
    rig.seal_then(&[(0, 8 * DAY, 3.0)]);
    rig.seal_then(&[(0, 8 * DAY + 2 * HOUR, 4.0)]);
    assert!(rig.compact() > 0, "the sealed segments compact");

    let before = checkpointed(&rig);
    assert!(release(&rig, 9) > 0, "segments are released");

    rig.w.shutdown().unwrap();
    remove_tree(&rig.fs, &rig.dir);
    rig.reopen();
    let after = checkpointed(&rig);
    assert_t3(&before, &after);
    let w = |m: &BTreeMap<Key, Seen>| m.keys().filter(|k| k.0 == u64::from(rig.ids[v].0)).count();
    assert!(
        w(&before.1) > 0 && w(&after.1) > 0,
        "the versioned series has nodes"
    );
}
