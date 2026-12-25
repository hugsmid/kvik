//! The premise of the node version (tree design Amendment 2, A2.2): a rebuild after compaction and release reads the
//! same rows at the same positions, so it gives the same entries and `as_of` as the tree before the release.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::mpsc;
use std::time::Duration;

use proptest::prelude::*;

use kvik_files::release::{Held, Rules};
use kvik_log::lease::LeaseTable;
use kvik_log::writer::SYNC_BURST;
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

mod above_k;

const S: i64 = 1_000_000_000;
const MIN: i64 = 60 * S;
const HOUR: i64 = 60 * MIN;
const DAY: i64 = 24 * HOUR;

fn versioned_spec() -> SeriesSpec {
    SeriesSpec::new(
        "a/b/v",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    )
    .versioned(ChangedAtKind::Version)
}

fn spare_spec() -> SeriesSpec {
    SeriesSpec::new(
        "a/b/s",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    )
}

fn reading(rig: &ChunkRig, k: usize, t: i64, v: f64, changed_at: Option<u64>) -> Reading {
    let mut r = Reading::new(rig.ids[k], Timestamp(T0 + t), Value::F64(v));
    r.changed_at = changed_at;
    r
}

/// Steps the tree job until a root at the synced mark covers the quarter-hour level everywhere.
pub(super) fn checkpointed(rig: &ChunkRig) -> (Root, BTreeMap<Key, Seen>) {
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
/// between rounds so its lease moves past the release records; returns the segments released. The first waits for the
/// registry file over it, which `kvik-maint` writes within a series interval of the seal (Q-10480).
pub(super) fn release(rig: &ChunkRig, days: u64) -> u64 {
    let rules = Rules {
        release_after: Some(Duration::from_secs(7 * 24 * 3_600)),
        grace: Duration::from_secs(3_600),
    };
    let boot = rig.config.env.boot.current().unwrap_or_default();
    let mut rel = Releaser::new(Monotonic(0), rules);
    let mut leases = LeaseTable::new(boot);
    for round in 0..4 {
        let mut tries = 0;
        while release_round(rig, &mut rel, &mut leases, days + round) == Did::Held(Held::NoSeed)
            && rel.stats().released_segments == 0
        {
            tries += 1;
            assert!(tries < 10_000, "no registry file over the first segment");
            rig.clock.advance(Duration::from_millis(100));
            std::thread::sleep(Duration::from_millis(3));
        }
        rig.w.reader().unwrap().with_latest(|_| Ok(())).unwrap();
    }
    rel.stats().released_segments
}

/// Steps the releaser until it rests; returns why.
fn release_round(rig: &ChunkRig, rel: &mut Releaser, leases: &mut LeaseTable, days: u64) -> Did {
    let slot = rig
        .w
        .manifest
        .as_ref()
        .and_then(|m| m.slot.clone())
        .unwrap();
    let mut d = slot.wait().unwrap();
    let damaged = kvik_files::damage::Damaged::default();
    let x = Inputs {
        fs: &rig.fs,
        dir: &rig.dir,
        store_id: rig.w.store_id,
        now: rig.clock.wall().0,
        synchronised: true,
        monotonic: Monotonic(days * 86_400_000_000_000),
        damaged: &damaged,
        backup: None,
        budget: 1 << 20,
    };
    for _ in 0..1_000_000 {
        let did = rel.step(&mut *d, &x, leases).unwrap();
        if matches!(did, Did::Nothing | Did::Held(_)) {
            return did;
        }
    }
    panic!("the releaser does not rest");
}

#[test]
fn a_tree_rebuilt_after_its_segments_were_released_equals_the_tree_before() {
    let mut rig = ChunkRig::new("released-rebuild", 1);
    let v = rig.define(&versioned_spec());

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

#[derive(Clone, Debug)]
enum Op {
    /// A fact `ago` minutes back on the plain series; `None` is bad quality.
    Late(i64, Option<u8>),
    /// A revision `ago` minutes back on the plain series.
    Revise(i64, u8),
    /// A fact on the versioned series at `ago` minutes back with `changed_at`.
    Ranked(i64, u64, u8),
    /// Retires the spare series, which opens a floor on it (design A1.2); a second retirement changes nothing.
    Retire,
    /// Commits on a still clock until the log's batch-sync budget is spent, then retires the spare series, the clock
    /// still until the log holds the retirement; not generated.
    RetireSpent,
    /// Stops the store and opens it again on the same files.
    Restart,
    Checkpoint,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0..180i64, proptest::option::weighted(0.8, any::<u8>())).prop_map(|(a, v)| Op::Late(a, v)),
        1 => (0..180i64, any::<u8>()).prop_map(|(a, v)| Op::Revise(a, v)),
        2 => (0..12i64, 1..6u64, any::<u8>()).prop_map(|(a, c, v)| Op::Ranked(a * 15, c, v)),
        1 => Just(Op::Retire),
        1 => Just(Op::Restart),
        1 => Just(Op::Checkpoint),
    ]
}

/// A checkpointed root and what it serves.
type Checkpointed = (Root, BTreeMap<Key, Seen>);

/// Runs `ops` from one fact of each series, checkpointing after each `Checkpoint` and at the end; with the roots, the
/// budget holds its [`Op::RetireSpent`] met.
fn run(rig: &mut ChunkRig, v: usize, spare: usize, ops: &[Op]) -> (Vec<Checkpointed>, u64) {
    let mut held = 0;
    let at = |ago: i64| -ago * MIN - 7 * S;
    rig.emit(&[(0, -S, 1.0), (spare, -S, 1.0)]);
    assert!(rig.emit_readings(&[reading(rig, v, -S, 1.0, Some(1))], Intent::Normal));
    let mut roots = vec![checkpointed(rig)];
    for o in ops {
        match *o {
            Op::Late(ago, x) => {
                let mut r = reading(rig, 0, at(ago), f64::from(x.unwrap_or(0)), None);
                if x.is_none() {
                    r.quality = crate::types::Quality::Bad;
                }
                rig.emit_readings(&[r], Intent::Normal);
            }
            Op::Revise(ago, x) => {
                rig.emit_readings(
                    &[reading(rig, 0, at(ago), f64::from(x), None)],
                    Intent::Revise,
                );
            }
            Op::Ranked(ago, c, x) => {
                rig.emit_readings(
                    &[reading(rig, v, at(ago), f64::from(x), Some(c))],
                    Intent::Normal,
                );
            }
            Op::Retire => {
                let t_r = rig.clock.wall();
                rig.moving(|| rig.w.retire(rig.ids[spare], t_r).unwrap());
            }
            Op::RetireSpent => {
                rig.clock.advance(Duration::from_secs(1));
                for k in 0..SYNC_BURST {
                    let r = reading(rig, 0, at(70) - k as i64 * S, 1.0, None);
                    assert!(rig.emit_still(&[r]), "each spends one batch sync");
                }
                let t_r = rig.clock.wall();
                let before = rig.sync_holds();
                rig.moving_once_held(|| rig.w.retire(rig.ids[spare], t_r).unwrap());
                held += rig.sync_holds() - before;
            }
            Op::Restart => {
                rig.w.shutdown().unwrap();
                rig.reopen();
            }
            Op::Checkpoint => roots.push(checkpointed(rig)),
        }
    }
    roots.push(checkpointed(rig));
    (roots, held)
}

/// For every key in two roots of one history: different bytes mean different versions.
fn bytes_differ_implies_version_differs(roots: &[Checkpointed]) -> Result<(), TestCaseError> {
    for (i, (ra, a)) in roots.iter().enumerate() {
        for (rb, b) in &roots[i + 1..] {
            for (k, x) in a {
                let Some(y) = b.get(k) else { continue };
                let vx = set::Version {
                    floor: set::floor_of(ra, k.0),
                    as_of: x.as_of,
                };
                let vy = set::Version {
                    floor: set::floor_of(rb, k.0),
                    as_of: y.as_of,
                };
                prop_assert!(vx <= vy, "versions do not go back: {k:?}");
                if x.node != y.node || x.stale != y.stale {
                    prop_assert_ne!(vx, vy, "bytes changed under one version at {:?}", k);
                }
            }
        }
    }
    Ok(())
}

/// `PROPTEST_CASES / 32` cases within 8..=64: a case takes about a second in release, and `proptest!` would let the
/// variable override any configured count.
fn history_cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(8, |n: u32| (n / 32).clamp(8, 64))
}

/// T3 with versions over late, revised, outranked and bad-quality facts, a retirement, restarts and checkpoints.
#[test]
fn generated_histories_change_versions_with_bytes_and_rebuild_to_the_same_as_of() {
    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: history_cases(),
        max_shrink_iters: 64,
        ..ProptestConfig::default()
    });
    runner
        .run(&proptest::collection::vec(op(), 1..24), |ops| {
            history(&ops).map(|_| ())
        })
        .unwrap();
}

/// One generated history: versions over its roots, then T3 against a rebuild from nothing. Returns the budget holds its
/// [`Op::RetireSpent`] met.
fn history(ops: &[Op]) -> Result<u64, TestCaseError> {
    let _watchdog = Watchdog::arm(ops, Duration::from_secs(120));
    let mut rig = ChunkRig::new("versions", 1);
    let v = rig.define(&versioned_spec());
    let spare = rig.define(&spare_spec());
    let (roots, held) = run(&mut rig, v, spare, ops);
    bytes_differ_implies_version_differs(&roots)?;
    let live = roots.last().unwrap().clone();
    rig.w.shutdown().unwrap();
    remove_tree(&rig.fs, &rig.dir);
    rig.reopen();
    // A retired series is unserved in the live tree and served by a rebuild from nothing: its floor is the tree's own
    // (Q-8285), so T3 compares the other series.
    let spare_id = u64::from(rig.ids[spare].0);
    let without =
        |(r, m): Checkpointed| (r, m.into_iter().filter(|(k, _)| k.0 != spare_id).collect());
    assert_t3(&without(live), &without(checkpointed(&rig)));
    Ok(held)
}

/// Aborts the process, naming the case, if the history has not returned within `within`: a call that never returns
/// fails the run loudly instead of holding it until the job is cancelled.
struct Watchdog(Option<mpsc::Sender<()>>);

impl Watchdog {
    fn arm(ops: &[Op], within: Duration) -> Watchdog {
        let (tx, rx) = mpsc::channel::<()>();
        let what = format!("history {ops:?} still running after {within:?}");
        std::thread::spawn(move || {
            if rx.recv_timeout(within) == Err(mpsc::RecvTimeoutError::Timeout) {
                // Past the test harness's capture, which an abort would discard.
                let _ = writeln!(std::io::stderr(), "{what}");
                std::process::abort();
            }
        });
        Watchdog(Some(tx))
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        drop(self.0.take());
    }
}

/// Commits back to back spend the log's batch-sync budget, which refills on the manual clock; the retirement after
/// them blocks on its commit until the clock moves, which it does once the log holds the retirement.
#[test]
fn a_retirement_after_back_to_back_commits_returns() {
    let held = history(&[
        Op::Late(110, Some(148)),
        Op::Revise(101, 72),
        Op::Late(15, Some(104)),
        Op::Late(151, Some(127)),
        Op::Revise(161, 95),
        Op::Late(58, Some(185)),
        Op::RetireSpent,
        Op::Revise(111, 56),
        Op::Late(104, Some(84)),
        Op::Checkpoint,
        Op::Ranked(60, 1, 60),
        Op::Restart,
        Op::Checkpoint,
    ])
    .unwrap();
    assert!(held >= 1, "the retirement met a spent budget");
}

#[test]
fn history_cases_ignore_a_large_proptest_cases() {
    assert!((8..=64).contains(&history_cases()));
}

#[test]
fn an_outranked_fact_moves_no_version() {
    let mut rig = ChunkRig::new("outranked", 1);
    let v = rig.define(&versioned_spec());
    let ago = 20 * MIN;
    assert!(rig.emit_readings(&[reading(&rig, v, -ago, 5.0, Some(4))], Intent::Normal));
    let before = checkpointed(&rig);
    rig.emit_readings(&[reading(&rig, v, -ago, 9.0, Some(2))], Intent::Normal);
    let after = checkpointed(&rig);
    let series = u64::from(rig.ids[v].0);
    let mine = |m: &BTreeMap<Key, Seen>| -> BTreeMap<Key, Seen> {
        m.iter()
            .filter(|(k, _)| k.0 == series)
            .map(|(k, s)| (*k, s.clone()))
            .collect()
    };
    assert!(!mine(&before.1).is_empty());
    assert_eq!(
        mine(&before.1),
        mine(&after.1),
        "entries and as_of unchanged"
    );
    assert_eq!(
        set::floor_of(&before.0, series),
        set::floor_of(&after.0, series)
    );
}

#[test]
fn a_retirement_raises_the_series_floor_above_every_earlier_version() {
    let mut rig = ChunkRig::new("floor-raised", 1);
    // Q-1832: a start whose scan reaches the define marks the series for rebuilding, raising its floor first.
    let synced = rig.w.log().as_ref().unwrap().sync_mark().unwrap();
    rig.w
        .tree
        .as_ref()
        .unwrap()
        .step_unstarted(synced, later(INTERVAL));
    let s = rig.define(&spare_spec());
    rig.emit(&[(s, -20 * MIN, 1.0), (s, -5 * MIN, 2.0)]);
    let before = checkpointed(&rig);
    let series = u64::from(rig.ids[s].0);
    assert_eq!(set::floor_of(&before.0, series), 0);
    let t_r = rig.clock.wall();
    rig.moving(|| rig.w.retire(rig.ids[s], t_r).unwrap());
    rig.w.shutdown().unwrap();
    rig.reopen();
    let after = checkpointed(&rig);
    assert!(set::floor_of(&after.0, series) > set::floor_of(&before.0, series));
}
