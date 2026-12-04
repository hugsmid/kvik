//! A backfill under a restart loop (Q-3084): each stop drops the walk in hand, so the cover must move down by
//! what is published between stops, across gaps and below the oldest fact.

use std::time::Duration;

use kvik_log::fs::Fs;
use std::collections::BTreeMap;

use kvik_tree::root::Root;
use kvik_tree::set::{DAY, Key, QUARTER, Seen};
use kvik_tree::write::DIR;

use super::job::{INTERVAL, UNITS_AT_OPEN};
use super::rebuild_tests::{assert_model, covers_everything, newest_root, remove_tree};
use super::tests::{Store, is_root, later, tree_state, wait};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Intent, Reading, Value};

const S: i64 = 1_000_000_000;

/// A hand-stepped store at a wall of 2026-11-30T12:00Z, and that wall in nanoseconds.
fn store_at_wall(name: &str) -> (Store, i64) {
    let st = Store::new_hand(name);
    let wall: jiff::Timestamp = "2026-11-30T12:00:00Z".parse().unwrap();
    let w = i64::try_from(wall.as_nanosecond()).unwrap();
    st.clock.advance(Duration::from_nanos(
        u64::try_from(w - st.clock.wall().0).unwrap(),
    ));
    (st, w)
}

/// The tree removed and reopened hand-stepped at 100 ms a unit while a reading arrives at the head every minute, the
/// store stopped every `every` steps; asserts full quarter-hour cover within `bound` steps, then steps unstopped to
/// rest and returns the tree's root and visible state.
fn cover_then_rest(st: &mut Store, w: i64, every: u64, bound: u64) -> (Root, BTreeMap<Key, Seen>) {
    let unit = Duration::from_millis(100);
    st.stop();
    remove_tree(&st.fs, &st.dir);
    st.reopen();
    let mut j = st.w.tree.clone().unwrap();
    j.unit_cost(Some(unit));
    st.w.reader().unwrap();
    let mut now = later(2 * INTERVAL);
    let mut covered = false;
    for i in 0..bound {
        j.step(st.synced(), now, false);
        now = later(Duration::from_secs(1));
        st.clock.advance(Duration::from_secs(1));
        if i % every == every - 1 {
            st.w.shutdown().unwrap();
            UNITS_AT_OPEN.set(Some(unit));
            st.reopen();
            UNITS_AT_OPEN.set(None);
            j = st.w.tree.clone().unwrap();
            j.unit_cost(Some(unit));
            st.w.reader().unwrap();
        }
        if i % 60 == 0 {
            st.emit(Intent::Normal, &[(0, Some(i as f64))]);
        }
        let has_root = st
            .fs
            .read_dir(&st.dir.join(DIR))
            .is_ok_and(|es| es.iter().any(|e| is_root(&e.name)));
        if i % 10 == 0 && has_root && covers_everything(&newest_root(&st.fs, &st.dir)) {
            covered = true;
            break;
        }
    }
    let lowest = newest_root(&st.fs, &st.dir)
        .covered
        .iter()
        .filter(|c| c.level == 2)
        .map(|c| w.saturating_sub(c.from) / DAY)
        .max();
    assert!(
        covered,
        "no full cover within {bound} steps stopped every {every}: cover reaches {lowest:?} days below the wall"
    );
    j.unit_cost(None);
    let mut quiet = 0;
    for _ in 0..40_000 {
        j.step(st.synced(), now, false);
        now = later(Duration::from_secs(1));
        st.clock.advance(Duration::from_secs(1));
        quiet = if j.in_hand().is_none() && !j.merging() {
            quiet + 1
        } else {
            0
        };
        if quiet > 1_200 {
            break;
        }
    }
    assert!(quiet > 1_200, "the job did not come to rest");
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(covers_everything(&root));
    (root, vis)
}

/// Readings `ks` (one per 20 minutes) behind the wall, driven by [`cover_then_rest`]; checks the model and the parts.
fn restart_loop_covers_within(name: &str, ks: impl Iterator<Item = u64>, every: u64, bound: u64) {
    let (mut st, w) = store_at_wall(name);
    let rs: Vec<(u64, Option<f64>)> = ks.map(|k| (k * 1_200 + 7, Some(k as f64 / 8.0))).collect();
    st.emit(Intent::Normal, &rs);
    let (root, vis) = cover_then_rest(&mut st, w, every, bound);
    assert_model(&st, &root, &vis);
    assert!(
        root.parts.len() <= REST_PARTS,
        "{} parts at rest",
        root.parts.len()
    );
}

/// The parts at rest of the shapes below unstopped (19 to 25): the parts each stop adds are merged once the
/// backfill ends.
const REST_PARTS: usize = 25;

const SIXTY_DAYS: std::ops::Range<u64> = 0..60 * 72;

fn gap(days: u64) -> impl Iterator<Item = u64> {
    (0..28 * 72).chain((28 + days) * 72..60 * 72)
}

fn old_reading() -> impl Iterator<Item = u64> {
    (0..20 * 72).chain([400 * 72])
}

#[test]
fn stops_every_97_steps_cover_below_an_eight_day_gap_and_end_the_backfill() {
    restart_loop_covers_within("gap8-97", gap(8), 97, 20_000);
}

#[test]
fn stops_every_300_steps_cover_below_an_eight_day_gap_and_end_the_backfill() {
    restart_loop_covers_within("gap8-300", gap(8), 300, 20_000);
}

#[test]
fn stops_every_97_steps_cover_below_a_two_day_gap_and_end_the_backfill() {
    restart_loop_covers_within("gap2-97", gap(2), 97, 20_000);
}

#[test]
fn stops_every_97_steps_cover_below_the_oldest_fact_and_end_the_backfill() {
    restart_loop_covers_within("long-97", SIXTY_DAYS, 97, 20_000);
}

#[test]
fn stops_every_300_steps_cover_below_the_oldest_fact_and_end_the_backfill() {
    restart_loop_covers_within("long-300", SIXTY_DAYS, 300, 20_000);
}

#[test]
fn stops_every_400_steps_cover_below_the_oldest_fact_and_end_the_backfill() {
    restart_loop_covers_within("long-400", SIXTY_DAYS, 400, 20_000);
}

#[test]
fn stops_every_97_steps_cover_one_reading_far_below_the_rest_and_end_the_backfill() {
    restart_loop_covers_within("old-97", old_reading(), 97, 20_000);
}

#[test]
fn stops_every_300_steps_cover_one_reading_far_below_the_rest_and_end_the_backfill() {
    restart_loop_covers_within("old-300", old_reading(), 300, 20_000);
}

/// The probe leaves early only on a fact in the day below its window: series a has two recent days, one reading 29 h
/// above F and more 10 to 12 days back; series b (the higher id) one reading 10 h above F, six days below today.
#[test]
fn a_probe_over_two_series_covers_every_reading_of_both() {
    let (mut st, w) = store_at_wall("probe-two");
    let today = w - w.rem_euclid(DAY);
    let f = today - 6 * DAY;
    let h = DAY / 24;
    let mut a: Vec<i64> = (0..180).map(|k| w - k * 1_200 * S - 7 * S).collect();
    a.retain(|&t| t >= today - 2 * DAY);
    a.push(f + DAY + 5 * h);
    a.extend((0..144).map(|k| today - 10 * DAY - k * 1_200 * S - 7 * S));
    let b = [f + 10 * h];
    let rs: Vec<(u64, Option<f64>)> = a
        .iter()
        .map(|&t| (u64::try_from((w - t) / S).unwrap(), Some(t as f64 / 1e12)))
        .collect();
    st.emit(Intent::Normal, &rs);
    let spec = SeriesSpec::new(
        "a/b/d",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    )
    .expected_interval(Duration::from_secs(5));
    let id = st.w.define(&spec).unwrap();
    let rs: Vec<Reading> = b
        .iter()
        .map(|&t| Reading::new(id, crate::time::Timestamp(t), Value::F64(2.0)))
        .collect();
    wait(st.w.emit(&rs, Intent::Normal, true).unwrap());
    let (_, vis) = cover_then_rest(&mut st, w, u64::MAX, 20_000);
    for (s, ts) in [(st.id, &a[..]), (id, &b[..])] {
        for &t in ts {
            let q = t - t.rem_euclid(QUARTER);
            assert!(
                vis.contains_key(&(u64::from(s.0), 2, q)),
                "series {}'s reading at {} h below the wall is covered but has no node",
                s.0,
                (w - t) / h
            );
        }
    }
}
