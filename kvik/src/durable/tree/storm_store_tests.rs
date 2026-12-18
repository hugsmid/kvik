//! Backfill storms through a whole store (design 7.1b A2.3 (g)): day marks, two series, a crash and failing writes.

use std::collections::BTreeMap;
use std::time::Duration;

use kvik_log::fs::FaultOp;
use kvik_tree::root::Root;
use kvik_tree::set::{Key, Seen};

use super::dirty::{BOUNDS_AT_OPEN, DAYS_MAX, KEYS_MAX, WORK_MAX, quarter_of};
use super::job::{HAND_STEPPED_AT_OPEN, INTERVAL, STEP_WORK};
use super::rebuild_tests::{assert_model, assert_t3, covers_everything, rebuilt};
use super::tests::{Store, history, later, open_with, tree_state, wait};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Intent, Reading, SeriesId, Value};

/// Reopens `st` with its dirty set bounded at `(keys, days, work)`.
fn reopen_bounded(st: &mut Store, bounds: (usize, usize, usize)) {
    BOUNDS_AT_OPEN.set(Some(bounds));
    st.reopen();
    BOUNDS_AT_OPEN.set(None);
}

/// A store with a history on the tree, reopened with its dirty set bounded at `bounds`.
fn on_the_tree(name: &str, bounds: (usize, usize, usize)) -> Store {
    let mut st = Store::new_hand(name);
    history(&mut st);
    st.stop();
    reopen_bounded(&mut st, bounds);
    st
}

fn define_other(st: &Store) -> SeriesId {
    let spec = SeriesSpec::new(
        "a/b/d",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    )
    .expected_interval(Duration::from_secs(5));
    st.w.define(&spec).unwrap()
}

/// Readings every `every` quarter-hours over the days `days` ago, one call a day, newest day first.
fn late_days(days: std::ops::RangeInclusive<u64>, every: u64) -> Vec<Vec<(u64, Option<f64>)>> {
    days.map(|d| {
        (0..96u64)
            .step_by(every as usize)
            .map(|i| (d * 86_400 + i * 900 + 7, Some(((d + i) % 17) as f64)))
            .collect()
    })
    .collect()
}

fn late(st: &mut Store, days: std::ops::RangeInclusive<u64>, every: u64) {
    for rs in late_days(days, every) {
        st.emit(Intent::Normal, &rs);
    }
}

/// [`late`] into the series `id`, which the store's model checks leave out.
fn late_to(st: &Store, id: SeriesId, days: std::ops::RangeInclusive<u64>, every: u64) {
    let now = st.clock.wall().0;
    for day in late_days(days, every) {
        let rs: Vec<Reading> = day
            .iter()
            .map(|&(ago, v)| {
                Reading::new(
                    id,
                    crate::time::Timestamp(now - ago as i64 * 1_000_000_000),
                    Value::F64(v.unwrap()),
                )
            })
            .collect();
        wait(st.w.emit(&rs, Intent::Normal, true).unwrap());
    }
}

/// The quarter-hour key of a reading `ago` seconds before now in series `id`.
fn key_of(st: &Store, id: SeriesId, ago: u64) -> (u32, i64) {
    let t = st.clock.wall().0 - ago as i64 * 1_000_000_000;
    (id.0, quarter_of(t).unwrap())
}

fn rebuilding(root: &Root, id: SeriesId) -> bool {
    root.floors
        .iter()
        .any(|f| f.series == u64::from(id.0) && f.rebuilding)
}

/// [`assert_model`] over the store's own series only.
fn assert_own_model(st: &Store, root: &Root, vis: &BTreeMap<Key, Seen>) {
    let own: BTreeMap<Key, Seen> = vis
        .iter()
        .filter(|(k, _)| k.0 == u64::from(st.id.0))
        .map(|(k, v)| (*k, v.clone()))
        .collect();
    assert!(!own.is_empty());
    assert_model(st, root, &own);
}

/// No visible node of the store's series at the minute or quarter-hour level spans no good reading.
fn assert_no_empty_nodes(st: &Store, root: &Root, vis: &BTreeMap<Key, Seen>) {
    for &(s, level, start) in vis.keys() {
        if s != u64::from(st.id.0) || level > 2 {
            continue;
        }
        let w = root.levels.iter().find(|l| l.id == level).unwrap().width;
        assert!(
            st.current.range(start..start + w).any(|(_, v)| v.is_some()),
            "level {level} at {start} holds no reading"
        );
    }
}

#[test]
fn a_month_of_late_data_folded_to_day_marks_checkpoints_on_the_tree_equal_to_a_rebuild() {
    let mut st = on_the_tree("late-month-days", (64, DAYS_MAX, WORK_MAX));
    late(&mut st, 1..=30, 3);
    let ((keys, days, series), _) = st.w.dirty.sizes();
    assert!(
        keys <= 64 && days >= 30 && series == 0,
        "{keys} keys, {days} days"
    );
    assert!(st.w.dirty.routing_holds());
    st.stop();
    let live = tree_state(&st.fs, &st.dir);
    assert!(!rebuilding(&live.0, st.id), "day marks stay on the tree");
    assert!(covers_everything(&live.0));
    assert_no_empty_nodes(&st, &live.0, &live.1);
    assert_model(&st, &live.0, &live.1);
    st.hand = false;
    let again = rebuilt(&mut st);
    assert_t3(&live, &again);
}

/// A start's scan finds the month above K and folds it while it fills (A2.3 D3): the set stays bounded, and the
/// checkpoint after it ends as the model. Every call is settled before the crash; an unsettled one ends the same,
/// as the scan marks its facts again from the log.
#[test]
fn a_crash_between_a_fold_and_the_next_checkpoint_loses_no_mark() {
    let bounds = (64, DAYS_MAX, WORK_MAX);
    let mut st = on_the_tree("crash-after-fold", bounds);
    late(&mut st, 1..=30, 3);
    assert!(st.w.dirty.sizes().0.1 >= 30, "folded before the crash");
    let crashed = st.fs.snapshot();
    st.w.shutdown().unwrap();
    st.fs = crashed;
    BOUNDS_AT_OPEN.set(Some(bounds));
    HAND_STEPPED_AT_OPEN.set(true);
    st.w = open_with(&st.fs, &st.clock, &st.dir, true);
    HAND_STEPPED_AT_OPEN.set(false);
    BOUNDS_AT_OPEN.set(None);
    let j = st.w.tree.clone().unwrap();
    j.unit_cost(Some(STEP_WORK));
    st.w.reader().unwrap();
    let k = tree_state(&st.fs, &st.dir).0.checkpoint;
    for _ in 0..1_000 {
        j.step(st.synced(), later(Duration::from_secs(1)), false);
        if st.w.dirty.sizes().0.1 > 0 {
            break;
        }
    }
    assert_eq!(
        tree_state(&st.fs, &st.dir).0.checkpoint,
        k,
        "no checkpoint yet"
    );
    let ((keys, days, series), _) = st.w.dirty.sizes();
    assert!(
        keys <= 64 && days >= 30 && series == 0,
        "the scan folded: {keys} keys, {days} days"
    );
    assert!(st.w.dirty.routing_holds());
    st.stop();
    let live = tree_state(&st.fs, &st.dir);
    assert!(!rebuilding(&live.0, st.id));
    assert!(covers_everything(&live.0));
    assert_model(&st, &live.0, &live.1);
    st.hand = false;
    let again = rebuilt(&mut st);
    assert_t3(&live, &again);
}

#[test]
fn a_checkpoint_over_the_work_bound_escalates_the_largest_series_before_taking_k() {
    let mut st = Store::new_hand("two-work");
    let other = define_other(&st);
    history(&mut st);
    late_to(&st, other, 0..=0, 1);
    st.stop();
    reopen_bounded(&mut st, (KEYS_MAX, DAYS_MAX, 300));
    late_to(&st, other, 1..=5, 1);
    late(&mut st, 3..=3, 12);
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(rebuilding(&root, other), "480 quarter-hours over 300");
    assert!(
        !rebuilding(&root, st.id),
        "8 quarter-hours stay on the tree"
    );
    assert_own_model(&st, &root, &vis);
    assert!(
        vis.keys()
            .any(|k| k.0 == u64::from(st.id.0) && k.2 < st.clock.wall().0 - 2 * 86_400_000_000_000),
        "the late facts are on the tree"
    );
}

#[test]
fn a_key_storm_on_one_series_leaves_ordinary_late_facts_of_another_on_the_tree() {
    let mut st = Store::new_hand("two-keys");
    let other = define_other(&st);
    history(&mut st);
    st.stop();
    reopen_bounded(&mut st, (64, DAYS_MAX, WORK_MAX));
    late(&mut st, 3..=3, 12);
    late_to(&st, other, 1..=2, 1);
    for i in (0..96).step_by(12) {
        let k = key_of(&st, st.id, 3 * 86_400 + i * 900 + 7);
        assert_eq!(st.w.dirty.covering(k).map(|c| c.0), Some(0), "{k:?}");
    }
    let k = key_of(&st, other, 86_400 + 7);
    assert_eq!(st.w.dirty.covering(k).map(|c| c.0), Some(1));
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(!rebuilding(&root, st.id) && !rebuilding(&root, other));
    assert_own_model(&st, &root, &vis);
}

#[test]
fn a_storm_on_one_series_leaves_the_others_on_the_tree_within_a_checkpoint() {
    let mut st = Store::new_hand("two-days");
    let other = define_other(&st);
    history(&mut st);
    late_to(&st, other, 0..=0, 1);
    st.stop();
    reopen_bounded(&mut st, (16, 4, WORK_MAX));
    late(&mut st, 3..=3, 24);
    late_to(&st, other, 1..=10, 1);
    let k = key_of(&st, st.id, 3 * 86_400 + 7);
    assert_eq!(st.w.dirty.covering(k).map(|c| c.0), Some(0));
    let k = key_of(&st, other, 86_400 + 7);
    assert_eq!(st.w.dirty.covering(k).map(|c| c.0), Some(2));
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(rebuilding(&root, other));
    assert!(!rebuilding(&root, st.id));
    assert_own_model(&st, &root, &vis);
}

/// A store with day marks over three late days in hand, its job started.
fn storm(name: &str) -> Store {
    let mut st = on_the_tree(name, (8, DAYS_MAX, WORK_MAX));
    late(&mut st, 1..=3, 2);
    assert!(st.w.dirty.sizes().0.1 >= 3);
    st
}

/// Steps the job until the marks are cleared and it rests; whether it got there.
fn to_rest(st: &Store) -> bool {
    let j = st.w.tree.clone().unwrap();
    for _ in 0..4_000 {
        j.step(st.synced(), later(INTERVAL), false);
        if st.w.dirty.len() == 0 && j.in_hand().is_none() {
            return true;
        }
    }
    false
}

#[test]
fn a_failed_write_at_any_step_of_a_storm_checkpoint_keeps_its_marks_until_one_succeeds() {
    let ops: Vec<FaultOp> = {
        let st = storm("storm-fault-probe");
        st.fs.clear_ops();
        assert!(to_rest(&st));
        st.fs
            .ops()
            .into_iter()
            .filter(|o| {
                o.path
                    .to_string_lossy()
                    .replace('\\', "/")
                    .contains("/tree/")
            })
            .map(|o| o.op)
            .collect()
    };
    assert!(ops.len() > 4, "{} operations", ops.len());
    for (n, &op) in ops.iter().enumerate() {
        let skip = ops[..n].iter().filter(|&&o| o == op).count();
        let st = storm(&format!("storm-fault-{n}"));
        st.fs.clear_ops();
        st.fs
            .fail_nth(op, "/tree/", skip, std::io::ErrorKind::Other);
        assert!(to_rest(&st), "fault at {n} ({op:?})");
        assert!(
            st.fs.ops().iter().any(|o| !o.ok),
            "the fault at {n} ({op:?}) fired"
        );
        st.stop();
        let (root, vis) = tree_state(&st.fs, &st.dir);
        assert!(!rebuilding(&root, st.id), "fault at {n}");
        assert!(covers_everything(&root), "fault at {n}");
        assert_model(&st, &root, &vis);
    }
}
