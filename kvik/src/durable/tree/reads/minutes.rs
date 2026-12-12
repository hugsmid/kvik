//! Charts at whole-minute steps from the stored minute level (Q-2071): T7 at minute steps,
//! T-min-1 (a minute node only where level 1 covers it, its quarter-hour is clean and its entry is not stale) and
//! T-min-2 (a step on the quarter-hours uses none), checked in [`super::assert_t7_at`].

use std::sync::Arc;
use std::time::Duration;

use kvik_tree::part::write_part;
use kvik_tree::read::read_part;
use kvik_tree::root::{Covered, Root};
use kvik_tree::write::part_name;

use super::{
    HOUR, MIN, QUARTERS_ONLY, Rig, S, WITH_MINUTES, assert_t7, assert_t7_at, assert_t7_on, history,
    resolutions,
};
use crate::durable::reader::DurableReader;
use crate::durable::windows::nodes::{FETCHED_MOST, MINUTES_USED, NODES_USED};
use crate::read::Resolution;
use crate::types::Intent;

const Q: i64 = 15 * MIN;

pub(super) fn quarter(t: i64) -> i64 {
    t - t.rem_euclid(Q)
}

fn minutes_used() -> u64 {
    MINUTES_USED.with(std::cell::Cell::get)
}

fn by_minute() -> [Resolution; 3] {
    [1, 2, 5].map(|m| Resolution::Step(Duration::from_secs(m * 60)))
}

/// A rig whose series store the minute level, with a reading every 20 s over the last 30 hours, checkpointed; the
/// stretch then holds only the readings of the last few minutes.
pub(super) fn dense(name: &str) -> Rig {
    let mut rig = Rig::new_in(name, true, WITH_MINUTES);
    let first: Vec<(i64, u8)> = (0..5_400i64)
        .map(|k| (2 * MIN + k * 20 * S + (k % 3) * S, (k * 37 % 251) as u8))
        .collect();
    rig.emit(Intent::Normal, &first);
    rig.checkpoint();
    rig
}

/// Charts of every series over `[a, b)` at a one-minute step; returns the minute nodes they used.
fn minute_nodes_over(r: &Arc<DurableReader>, rig: &Rig, a: i64, b: i64) -> u64 {
    let before = minutes_used();
    assert_t7_at(r, rig, &[(a, b)], &by_minute()[..1]);
    minutes_used() - before
}

#[test]
fn minute_charts_through_the_tree_equal_the_fact_path_for_every_kind_step_and_edge() {
    let mut rig = Rig::new_in("minutes-every-kind", false, WITH_MINUTES);
    let first: Vec<(i64, u8)> = (0..4_000i64)
        .map(|k| (k * 41 * S + (k % 7) * S, (k * 37 % 251) as u8))
        .collect();
    let late: Vec<(i64, u8)> = (0..60i64)
        .map(|k| (HOUR + k * 1_931 * S, (k * 13) as u8))
        .collect();
    history(&mut rig, &first, &late, true);
    let before = minutes_used();
    assert_t7(&rig, &super::ranges(rig.now()));
    let used = minutes_used() - before;
    assert!(used > 1_000, "minute nodes used: {used}");
}

#[test]
fn a_covered_clean_stretch_at_a_one_minute_step_reads_minute_nodes_and_no_facts() {
    let rig = dense("minutes-no-facts");
    let now = rig.now();
    let (a, b) = (quarter(now - 20 * HOUR), quarter(now - 2 * HOUR));
    let r = rig.reader();
    FETCHED_MOST.with(|c| c.set(0));
    let used = minute_nodes_over(&r, &rig, a, b);
    let minutes = ((b - a) / MIN) as u64;
    // Five series have a reading in every minute; the two interval series, whose readings sit on their minute, in 994
    // of the 1,080 (measured). Counted after the lookup, so a chart that fell back to facts shows as missing nodes.
    assert_eq!(used, minutes * 5 + 2 * 994, "minute nodes used");
    assert_eq!(FETCHED_MOST.with(std::cell::Cell::get), 0, "facts held");
}

#[test]
fn a_dirty_quarter_hour_is_read_from_facts_whole_at_a_minute_step() {
    let rig = dense("minutes-dirty");
    let now = rig.now();
    let q = quarter(now - 10 * HOUR);
    let r = rig.reader();
    let first = minute_nodes_over(&r, &rig, q, q + Q);
    let both = minute_nodes_over(&r, &rig, q, q + 2 * Q);
    assert!(first > 0 && both > first);
    rig.emit(Intent::Normal, &[(now - (q + 7 * MIN + 3 * S), 9)]);
    assert_eq!(minute_nodes_over(&r, &rig, q, q + Q), 0);
    assert_eq!(
        minute_nodes_over(&r, &rig, q, q + 2 * Q),
        both - first,
        "the dirty quarter-hour took facts, the next stayed on minutes"
    );
    assert_t7_on(&r, &rig, &[(q - HOUR + 7 * S, q + HOUR - 3 * S)]);
}

/// The newest root with one more part that marks the minute entry at `m` of the first series stale.
pub(super) fn stale_minute_root(rig: &Rig, m: i64) -> Root {
    let fs: Arc<dyn kvik_log::fs::Fs> = Arc::new(rig.fs.clone());
    let mut root = rig.newest_root();
    let (id, _) = rig.ids[0];
    let s = u64::from(id.0);
    let holder = root
        .parts
        .iter()
        .find(|p| {
            p.least_series <= s
                && s <= p.greatest_series
                && p.least_start <= m
                && m < p.greatest_end
        })
        .copied()
        .expect("a part holds the minute");
    let mut p = read_part(&*fs, &rig.dir, &root, holder.file_id).unwrap();
    let mut run = p
        .runs
        .iter()
        .find(|r| r.series == s && r.level == 1)
        .cloned()
        .expect("the series stores minutes");
    let mut e = run
        .entries
        .iter()
        .find(|e| e.start == m)
        .cloned()
        .expect("a minute entry with readings");
    e.stale = true;
    e.node = None;
    run.entries = vec![e];
    p.runs = vec![run];
    p.seq = root.parts.iter().map(|r| r.seq).max().unwrap() + 1;
    p.header.file_id = root.next_file_id;
    root.next_file_id += 1;
    let (over, bytes) = write_part(&p, Vec::new()).unwrap();
    rig.write(&part_name(root.header.generation, over.file_id), &bytes);
    root.parts.push(over);
    root
}

#[test]
fn a_stale_minute_entry_falls_to_facts_and_the_chart_still_equals_the_fact_path() {
    let rig = dense("minutes-stale");
    let now = rig.now();
    let m = quarter(now - 6 * HOUR) + 4 * MIN;
    let root = stale_minute_root(&rig, m);
    let r = rig.reader();
    let (a, b) = (quarter(m), quarter(m) + Q);
    let clean = minute_nodes_over(&r, &rig, a, b);
    r.pin_tree_root(root);
    assert_eq!(minute_nodes_over(&r, &rig, a, b), clean - 1);
    assert_t7_on(&r, &rig, &[(m - HOUR - 11 * S, m + HOUR + 5 * S)]);
}

#[test]
fn minutes_outside_the_minute_levels_cover_read_facts() {
    let rig = dense("minutes-cover");
    let now = rig.now();
    let keep = quarter(now - 8 * HOUR) + 7 * MIN;
    let mut covered: Vec<Covered> = rig
        .newest_root()
        .covered
        .into_iter()
        .filter(|c| c.level != 1)
        .collect();
    covered.push(Covered {
        level: 1,
        from: keep,
        to: keep + HOUR,
    });
    rig.narrow(covered);
    let r = rig.reader();
    assert_eq!(minute_nodes_over(&r, &rig, keep - 3 * HOUR, keep), 0);
    assert_eq!(minute_nodes_over(&r, &rig, keep + HOUR, keep + 3 * HOUR), 0);
    let inside = minute_nodes_over(&r, &rig, keep, keep + HOUR);
    assert!(inside > 0);
    assert_eq!(
        minute_nodes_over(&r, &rig, keep - HOUR, keep + 2 * HOUR),
        inside
    );
    assert_t7_on(
        &r,
        &rig,
        &[(keep - 2 * HOUR - 13 * S, keep + 3 * HOUR + 2 * S)],
    );
}

#[test]
fn a_series_that_stores_only_quarter_hours_keeps_its_minute_edges_on_facts() {
    let mut rig = Rig::new_in("minutes-quarters-only", true, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..3_000i64)
        .map(|k| (2 * MIN + k * 30 * S, (k % 251) as u8))
        .collect();
    rig.emit(Intent::Normal, &first);
    rig.checkpoint();
    let now = rig.now();
    let (a, b) = (
        quarter(now - 20 * HOUR) + 7 * MIN,
        quarter(now - 2 * HOUR) + 4 * MIN,
    );
    let r = rig.reader();
    assert_eq!(minute_nodes_over(&r, &rig, a, b), 0);
    let nodes = NODES_USED.with(std::cell::Cell::get);
    let twenty = [Resolution::Step(Duration::from_secs(20 * 60))];
    assert_t7_at(&r, &rig, &[(a, b)], &twenty);
    assert!(
        NODES_USED.with(std::cell::Cell::get) > nodes,
        "whole quarter-hours inside 20-minute buckets come from the tree"
    );
}

#[test]
fn a_damaged_part_retakes_the_window_at_a_minute_step_and_equals_the_fact_path() {
    let rig = dense("minutes-damaged");
    rig.damage(0);
    let now = rig.now();
    let r = rig.reader();
    assert_t7_at(&r, &rig, &super::ranges(now), &resolutions());
    assert!(r.tree_counts().damaged > 0);
}

#[test]
fn the_automatic_resolution_over_a_day_charts_by_minute_from_the_tree() {
    let rig = dense("minutes-auto");
    let now = rig.now();
    let r = rig.reader();
    let before = minutes_used();
    let auto = [Resolution::Auto { max_points: 1_500 }];
    assert_t7_at(&r, &rig, &[(now - 24 * HOUR, now)], &auto);
    assert!(minutes_used() - before > 1_000 * rig.ids.len() as u64);
}

/// Q-3495: the credit limit clamps a minute edge. An observed reading whose minute began before `now` but ends after it
/// is not credited yet, so the minute node holding it is not taken.
#[test]
fn an_observed_reading_straddling_the_minute_of_now_is_not_credited_from_a_minute_node() {
    let mut rig = Rig::new_in("minutes-straddle", true, WITH_MINUTES);
    rig.advance(8 * MIN + 10 * S);
    let q = quarter(rig.now());
    let first: Vec<(i64, u8)> = (0..540i64)
        .map(|k| (k * 20 * S + S, (k * 37 % 251) as u8))
        .collect();
    rig.emit(Intent::Normal, &first);
    rig.checkpoint();
    let r = rig.reader();
    let before = minutes_used();
    assert_t7_at(&r, &rig, &[(q, q + Q)], &by_minute()[..1]);
    assert!(
        minutes_used() > before,
        "minute nodes serve the quarter-hour of now"
    );
}
