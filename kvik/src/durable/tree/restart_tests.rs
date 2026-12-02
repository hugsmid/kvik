//! A backfill under a restart loop (Q-3084): each stop drops the walk in hand, so the cover must move down by
//! what is published between stops, across gaps and below the oldest fact.

use std::time::Duration;

use kvik_log::fs::Fs;
use kvik_tree::set::DAY;
use kvik_tree::write::DIR;

use super::job::{INTERVAL, UNITS_AT_OPEN};
use super::rebuild_tests::{assert_model, covers_everything, newest_root, remove_tree};
use super::tests::{Store, is_root, later, tree_state};
use crate::types::Intent;

/// Readings `ks` (one per 20 minutes) behind a wall of 2026-11-30T12:00Z, the tree removed and reopened hand-stepped
/// at 100 ms a unit while a reading arrives at the head every minute, the store stopped every `every` steps; asserts
/// full quarter-hour cover within `bound` steps, then steps unstopped to rest and checks the model and the parts.
fn restart_loop_covers_within(name: &str, ks: impl Iterator<Item = u64>, every: u64, bound: u64) {
    let unit = Duration::from_millis(100);
    let mut st = Store::new_hand(name);
    let wall: jiff::Timestamp = "2026-11-30T12:00:00Z".parse().unwrap();
    let w = i64::try_from(wall.as_nanosecond()).unwrap();
    st.clock.advance(Duration::from_nanos(
        u64::try_from(w - st.clock.wall().0).unwrap(),
    ));
    let rs: Vec<(u64, Option<f64>)> = ks.map(|k| (k * 1_200 + 7, Some(k as f64 / 8.0))).collect();
    st.emit(Intent::Normal, &rs);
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
