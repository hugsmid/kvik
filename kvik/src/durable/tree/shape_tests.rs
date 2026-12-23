//! Q-7160: a root published by a start's scan of `(K, mark]` and one published from the dirty set hold different
//! spans of the same readings (design 7.1b section 4, T1 and T2): the scan writes a settled period merged, with
//! its roll-ups and no minute entries before `tree.minute_keep`; the dirty set writes the folded levels.

use std::collections::BTreeMap;
use std::time::Duration;

use kvik_tree::root::Root;
use kvik_tree::set::{DAY, Key, Seen, covered, served};
use kvik_tree::{Node, Value as TreeValue, fold};

use super::job::HAND_STEPPED_AT_OPEN;
use super::rebuild_tests::{remove_tree, walk_to_rest};
use super::tests::{Store, tree_state, wait};
use crate::durable::buckets_of;
use crate::durable::windows::nodes::NODES_USED;
use crate::health::Health;
use crate::read::Resolution;
use crate::time::{TimeRange, Timestamp};
use crate::types::{Intent, Reading, Value};

const MIN_NS: i64 = 60_000_000_000;
const HOUR_NS: i64 = 60 * MIN_NS;

/// Readings in the partial first day, in two minutes of one quarter-hour of the first whole day, and in a later
/// quarter-hour and roll-up span of it.
const TS: [i64; 4] = [
    FIRST_QUARTER,
    FIRST_DAY_NS + QUARTER_NS,
    FIRST_DAY_NS + QUARTER_NS + 61_000_000_000,
    FIRST_DAY_NS + 3 * HOUR_NS + 7_000_000_000,
];

fn store(name: &str, unstarted: bool) -> Store {
    HAND_STEPPED_AT_OPEN.set(unstarted);
    let st = Store::new(name);
    HAND_STEPPED_AT_OPEN.set(false);
    st
}

/// The maintenance thread has not started the files by the stop, as on a loaded machine: the start's scan publishes
/// the first whole day as a settled period, its quarter-hours and roll-ups covered and no minute entry.
#[test]
fn a_stop_before_the_maintenance_thread_starts_the_files_publishes_the_day_settled() {
    let (root, vis) = checkpoint_near_an_end_in(store("unstarted", true), &TS);
    let levels: std::collections::BTreeSet<u8> = vis.keys().map(|k| k.1).collect();
    assert_eq!(levels, [2, 3, 4].into(), "{vis:?}");
    assert!(!covered(&root, 1, FIRST_DAY_NS, FIRST_DAY_NS + MIN_NS));
    assert!(covered(&root, 4, FIRST_DAY_NS, FIRST_DAY_NS + DAY));
}

/// Either shape answers every chart over the first whole day as the facts do, read after a restart.
#[test]
fn a_root_from_the_starts_scan_or_the_dirty_set_charts_as_the_facts_do_after_a_restart() {
    for unstarted in [true, false] {
        let mut st = store(
            if unstarted {
                "scan-reads"
            } else {
                "dirty-reads"
            },
            unstarted,
        );
        for t in TS {
            emit_at(&st, t);
        }
        st.stop();
        let (root, _) = tree_state(&st.fs, &st.dir);
        assert!(root.checkpoint.sequence > 0, "a checkpoint is published");
        st.hand = true;
        st.reopen();
        st.read_now();
        let ranges = [
            (FIRST_DAY_NS, FIRST_DAY_NS + DAY),
            (
                FIRST_DAY_NS + 7 * MIN_NS,
                FIRST_DAY_NS + 5 * HOUR_NS + 11_000_000_000,
            ),
            (FIRST_DAY_NS + QUARTER_NS, FIRST_DAY_NS + 2 * QUARTER_NS),
            (FIRST_DAY_NS, FIRST_DAY_NS + 3 * DAY),
        ];
        let used = charts_as_the_facts(&st, &ranges);
        assert!(used > 0, "the tree served nodes (unstarted {unstarted})");
        st.w.shutdown().unwrap();
    }
}

/// Charts of the store's series over `ranges` at several steps, through the tree and from facts, compared; returns
/// the stored nodes the tree reads used.
fn charts_as_the_facts(st: &Store, ranges: &[(i64, i64)]) -> u64 {
    let r = st.w.reader().unwrap();
    let step = |m: u64| Resolution::Step(Duration::from_secs(m * 60));
    let resolutions = [
        step(1),
        step(7),
        step(15),
        step(120),
        step(1_440),
        Resolution::Auto { max_points: 40 },
        Resolution::Auto { max_points: 700 },
    ];
    let before = NODES_USED.with(std::cell::Cell::get);
    for &(a, b) in ranges {
        let range = TimeRange::new(Timestamp(a), Timestamp(b));
        for res in resolutions {
            r.no_tree.store(true, std::sync::atomic::Ordering::Relaxed);
            let want = buckets_of(&r, &[st.id], range, res);
            r.no_tree.store(false, std::sync::atomic::Ordering::Relaxed);
            let got = buckets_of(&r, &[st.id], range, res);
            assert_eq!(format!("{got:?}"), format!("{want:?}"), "{range:?} {res:?}");
        }
    }
    NODES_USED.with(std::cell::Cell::get) - before
}

/// A retirement that no root follows (as after a stop with the start's scan in hand; here the tree is off) is above
/// K: after a restart charts read through that root equal the facts.
#[test]
fn a_retirement_above_the_newest_roots_k_charts_as_the_facts_do() {
    let mut st = store("retired-above-k", false);
    super::tests::history(&mut st);
    st.stop();
    let (before, _) = tree_state(&st.fs, &st.dir);
    let now = st.clock.wall().0;
    let ranges = [(now - 3 * HOUR_NS, now + 10 * MIN_NS)];
    st.hand = true;
    st.reopen();
    st.read_now();
    assert!(
        charts_as_the_facts(&st, &ranges) > 0,
        "the tree serves the series"
    );
    st.w.shutdown().unwrap();
    st.reopen_with(false);
    st.w.retire(st.id, st.clock.wall()).unwrap();
    st.read_now();
    st.w.shutdown().unwrap();
    assert_eq!(
        tree_state(&st.fs, &st.dir).0.seq,
        before.seq,
        "no root is published"
    );
    st.reopen();
    st.read_now();
    charts_as_the_facts(&st, &ranges);
    st.w.shutdown().unwrap();
}

/// The retirement test's schedule with the files unstarted by the first stop.
#[test]
fn a_retirement_after_a_stop_before_the_files_start_stops_the_tree_serving_the_series() {
    super::tests::retirement_and_retention_change_in(store("floors-unstarted", true), false);
}

/// The retirement test's schedule with the files of the reopened store unstarted by the retirement's stop.
#[test]
fn a_retirement_stopped_before_the_reopened_files_start_publishes_a_root_not_serving_the_series() {
    super::tests::retirement_and_retention_change_in(store("floors-reopen-unstarted", false), true);
}

fn emit_at(st: &Store, t: i64) {
    let r = Reading::new(st.id, crate::time::Timestamp(t), Value::F64(1.0));
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        st.w.emit(&[r], Intent::Normal, true).map(wait)
    }));
    assert!(out.is_ok(), "emit panicked at {t}");
}

#[test]
fn a_reading_at_the_least_instants_is_taken_and_checkpointed() {
    let st = Store::new("least");
    emit_at(&st, i64::MIN + 1);
    emit_at(&st, i64::MIN);
    st.stop();
}

#[test]
fn a_reading_at_the_greatest_instant_is_taken_and_checkpointed() {
    checkpoint_near_an_end("greatest", &[i64::MAX, i64::MAX - QUARTER_NS]);
}

#[test]
fn a_reading_in_the_last_partial_day_leaves_the_tree_and_a_root_is_published() {
    checkpoint_near_an_end(
        "last-day",
        &[LAST_DAY_NS - QUARTER_NS, i64::MAX - QUARTER_NS],
    );
}

const QUARTER_NS: i64 = kvik_tree::set::QUARTER;
const FIRST_QUARTER: i64 = i64::MIN + (QUARTER_NS - i64::MIN.rem_euclid(QUARTER_NS));
const FIRST_DAY_NS: i64 =
    i64::MIN + (kvik_tree::set::DAY - i64::MIN.rem_euclid(kvik_tree::set::DAY));
const LAST_DAY_NS: i64 = i64::MAX - i64::MAX.rem_euclid(kvik_tree::set::DAY);

/// Emits at each of `ts`, stops, and checks the published root against T1 over the readings in whole UTC days: the
/// partial days at either end leave the tree (Q-4163, Q-4200).
fn checkpoint_near_an_end(name: &str, ts: &[i64]) {
    checkpoint_near_an_end_in(Store::new(name), ts);
}

/// T1 and T2 (design 7.1b section 4) against the readings, for a series the root serves: every quarter-hour holding
/// one is covered at level 2;
/// every covered span of a folded level holds the fold of its readings; every visible entry, roll-ups included, is
/// the fold of the readings in its span. A start's scan and the dirty set may publish different spans (Q-7160).
pub(super) fn assert_t1_t2_covered(
    root: &Root,
    p: &kvik_tree::Params,
    series: u32,
    current: &BTreeMap<i64, Option<f64>>,
    vis: &BTreeMap<Key, Seen>,
) {
    let width = |l: u8| {
        root.levels
            .iter()
            .find(|x| x.id == l)
            .expect("a level")
            .width
    };
    let fold_of = |s: i64, w: i64| {
        let readings: Vec<(i64, TreeValue)> = current
            .range(s..s.saturating_add(w))
            .filter_map(|(&t, v)| v.map(|v| (t, TreeValue::F64(v))))
            .collect();
        fold(p, s, s + w, &readings)
    };
    let got: BTreeMap<(u8, i64), Node> = vis
        .iter()
        .filter(|((s, _, _), _)| *s == u64::from(series))
        .map(|(&(_, l, start), seen)| ((l, start), seen.node.clone().expect("a node")))
        .collect();
    if !served(root, u64::from(series)) {
        assert!(got.is_empty(), "a series not served shows no entry");
        return;
    }
    for t in current.keys() {
        let q = t - t.rem_euclid(QUARTER_NS);
        assert!(
            covered(root, 2, q, q + QUARTER_NS),
            "the quarter-hour at {q} is covered"
        );
    }
    for (&(l, s), n) in &got {
        assert_eq!(*n, fold_of(s, width(l)), "level {l} at {s}");
    }
    for l in &root.levels {
        let mut spans: Vec<i64> = current.keys().map(|t| t - t.rem_euclid(l.width)).collect();
        spans.dedup();
        for s in spans
            .into_iter()
            .filter(|&s| covered(root, l.id, s, s + l.width))
        {
            let n = fold_of(s, l.width);
            assert_eq!(
                got.get(&(l.id, s)),
                (!n.is_empty()).then_some(&n),
                "level {} at {s}",
                l.id
            );
        }
    }
}

fn checkpoint_near_an_end_in(st: Store, ts: &[i64]) -> (Root, BTreeMap<Key, Seen>) {
    for &t in ts {
        emit_at(&st, t);
    }
    let p = st.params();
    st.stop();
    assert!(
        !matches!(st.w.health(), Health::Degraded { .. }),
        "{:?}",
        st.w.health()
    );
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(root.checkpoint.sequence > 0, "a checkpoint is published");
    assert!(
        root.parts
            .iter()
            .all(|r| r.period_start.rem_euclid(kvik_tree::set::DAY) == 0),
        "every part period is a UTC day"
    );
    let kept: BTreeMap<i64, Option<f64>> = ts
        .iter()
        .filter(|&&t| (FIRST_DAY_NS..LAST_DAY_NS).contains(&t))
        .map(|&t| (t, Some(1.0)))
        .collect();
    assert_t1_t2_covered(&root, &p, st.id.0, &kept, &vis);
    (root, vis)
}

#[test]
fn a_reading_in_the_first_whole_quarter_hour_leaves_the_tree() {
    checkpoint_near_an_end("first-quarter", &[FIRST_QUARTER + QUARTER_NS]);
}

#[test]
fn a_reading_in_the_first_whole_day_is_checkpointed() {
    checkpoint_near_an_end("first-day", &[FIRST_DAY_NS + QUARTER_NS]);
}

#[test]
fn a_series_on_both_sides_of_the_first_whole_day_checkpoints_in_one_root() {
    checkpoint_near_an_end("both-sides", &[FIRST_QUARTER, FIRST_DAY_NS + QUARTER_NS]);
}

/// Q-4163: the walk down finds a reading below the first whole day, which no part holds, and ends there.
#[test]
fn a_backfill_over_a_reading_in_the_first_partial_day_ends() {
    let mut st = Store::new("walk-first-day");
    let wall = st.clock.wall().0;
    let kept = [FIRST_DAY_NS + 40 * DAY, wall - DAY];
    for t in [FIRST_QUARTER, kept[0], kept[1]] {
        emit_at(&st, t);
    }
    st.stop();
    remove_tree(&st.fs, &st.dir);
    st.reopen();
    st.w.tree
        .clone()
        .unwrap()
        .unit_cost(Some(Duration::from_millis(30)));
    walk_to_rest(&st);
    let p = st.params();
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(covered(&root, 2, FIRST_DAY_NS, wall));
    let kept = kept.map(|t| (t, Some(1.0))).into();
    assert_t1_t2_covered(&root, &p, st.id.0, &kept, &vis);
}

/// The start at a stop rebuilds a series with a reading in the last partial day, closing its floor (Q-4200).
#[test]
fn a_stop_before_the_files_start_rebuilds_a_series_with_a_reading_in_the_last_partial_day() {
    let (root, vis) = checkpoint_near_an_end_in(
        store("unstarted-last-day", true),
        &[LAST_DAY_NS - QUARTER_NS, i64::MAX - QUARTER_NS],
    );
    assert!(
        !root.floors.iter().any(|f| f.rebuilding),
        "{:?}",
        root.floors
    );
    assert!(!vis.is_empty(), "the series is served");
}

/// Q-4200: a series with a reading in the last partial day, its files started after the readings, is rebuilt (its
/// floor closes) and served, with no tree file refused.
#[test]
fn a_series_with_a_reading_in_the_last_partial_day_is_rebuilt_and_served() {
    let mut st = store("rebuilt-last-day", true);
    let ts = [LAST_DAY_NS - QUARTER_NS, i64::MAX - QUARTER_NS];
    for t in ts {
        emit_at(&st, t);
    }
    st.stop();
    st.hand = true;
    st.reopen();
    st.read_now();
    let synced = st.synced();
    let job = st.w.tree.clone().unwrap();
    for _ in 0..8 {
        job.step(synced, super::tests::later(Duration::from_secs(600)), false);
    }
    assert_eq!(job.behind(), None);
    let p = st.params();
    st.w.shutdown().unwrap();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(
        !root.floors.iter().any(|f| f.rebuilding),
        "{:?}",
        root.floors
    );
    assert!(!vis.is_empty(), "the series is served");
    let kept = [(LAST_DAY_NS - QUARTER_NS, Some(1.0))].into();
    assert_t1_t2_covered(&root, &p, st.id.0, &kept, &vis);
}
