//! Backfill storms (design 7.1b A2.3): escalation, the work bound and the rebuild in hand.

use std::sync::Arc;
use std::time::Duration;

use super::Job;
use super::job::{INTERVAL, POLICY, STEP_WORK};
use super::rebuild_tests::{
    assert_model, assert_t3, covers_everything, newest_root, rebuilt, step_until,
};
use super::tests::{Store, assert_t1, history, is_root, later, tree_state};
use crate::types::Intent;
use kvik_log::fs::Fs;
use kvik_tree::part::Class;
use kvik_tree::root::{PartRef, Root};
use kvik_tree::set::{DAY, plan};
use kvik_tree::write::DIR;

fn stepped(name: &str) -> Store {
    let mut st = Store::new_hand(name);
    history(&mut st);
    job(&st).unit_cost(Some(STEP_WORK));
    st.w.reader().unwrap();
    job(&st).step(st.synced(), later(Duration::ZERO), false);
    st
}

fn job(st: &Store) -> Arc<Job> {
    st.w.tree.clone().unwrap()
}

/// The newest root's floor of the store's series: `(seq, rebuilding)`.
fn floor(st: &Store) -> (u64, bool) {
    let rooted = st
        .fs
        .read_dir(&st.dir.join(DIR))
        .is_ok_and(|es| es.iter().any(|e| is_root(&e.name)));
    if !rooted {
        return (0, false);
    }
    let r = newest_root(&st.fs, &st.dir);
    let f = r.floors.iter().find(|f| f.series == u64::from(st.id.0));
    f.map_or((0, false), |f| (f.seq, f.rebuilding))
}

/// Steps the job one unit a step until `done` or no task is in hand; returns each change of the floor seen.
fn step_watching(st: &Store, seen: &mut Vec<(u64, bool)>, done: impl Fn(&Store) -> bool) {
    let j = job(st);
    for _ in 0..2_000 {
        j.step(st.synced(), later(Duration::from_secs(1)), false);
        let f = floor(st);
        if seen.last() != Some(&f) {
            seen.push(f);
        }
        if done(st) || j.in_hand().is_none() {
            return;
        }
    }
    panic!("the job never came to rest: {seen:?}");
}

/// A series escalated as a storm escalates it: marked for rebuilding and settled at the mark.
fn escalate(st: &Store) {
    let at = st.synced();
    st.w.dirty.rebuild(st.id.0);
    st.w.dirty.settle_rebuild(st.id.0, Ok(Some(at)));
}

#[test]
fn a_series_marked_again_mid_rebuild_finishes_the_rebuild_in_hand_then_rebuilds_once_more() {
    let mut st = stepped("again-mid-rebuild");
    let j = job(&st);
    let mut seen = vec![floor(&st)];
    step_watching(&st, &mut seen, |_| false);
    escalate(&st);
    later(2 * INTERVAL);
    step_watching(&st, &mut seen, |s| floor(s).1);
    assert_eq!(j.in_hand(), Some("maintain"), "the rebuild is in hand");
    st.emit(Intent::Normal, &[(20, Some(4.0))]);
    escalate(&st);
    step_watching(&st, &mut seen, |_| false);
    later(2 * INTERVAL);
    step_watching(&st, &mut seen, |_| false);
    let opened = seen.iter().filter(|f| f.1).count();
    assert_eq!(
        opened, 2,
        "one rebuild in hand, one more after it: {seen:?}"
    );
    assert!(!seen.last().unwrap().1, "the floor ends closed: {seen:?}");
    st.stop();
    let (_, vis) = tree_state(&st.fs, &st.dir);
    assert_t1(&st.params(), st.id.0, &st.current, &vis);
}

#[test]
fn a_series_marked_again_before_its_rebuild_runs_is_rebuilt_once_for_both_marks() {
    let mut st = stepped("again-before-rebuild");
    let mut seen = vec![floor(&st)];
    step_watching(&st, &mut seen, |_| false);
    escalate(&st);
    later(2 * INTERVAL);
    step_watching(&st, &mut seen, |s| floor(s).1);
    st.emit(Intent::Normal, &[(20, Some(4.0))]);
    escalate(&st);
    later(2 * INTERVAL);
    step_watching(&st, &mut seen, |_| false);
    assert_eq!(seen.iter().filter(|f| f.1).count(), 1, "{seen:?}");
    assert!(!seen.last().unwrap().1, "the floor ends closed: {seen:?}");
    assert!(st.w.dirty.take().2.is_empty());
    st.stop();
    let (_, vis) = tree_state(&st.fs, &st.dir);
    assert_t1(&st.params(), st.id.0, &st.current, &vis);
}

/// Seconds the stop checkpoint takes over `days` of readings every `every` seconds, all written since the start.
fn recompute_secs(name: &str, days: u64, every: u64) -> f64 {
    let mut st = Store::new_hand(name);
    let per_day = 86_400 / every;
    for d in 0..days {
        let rs: Vec<(u64, Option<f64>)> = (0..per_day)
            .map(|m| {
                (
                    days * 86_400 - d * 86_400 - m * every,
                    Some((m % 13) as f64),
                )
            })
            .collect();
        st.emit(Intent::Normal, &rs);
    }
    let t0 = std::time::Instant::now();
    st.stop();
    t0.elapsed().as_secs_f64()
}

/// Measured, not pinned (A2.3 (c), Q-10811): quarter-hours a second of checkpoint recompute, from the difference of
/// two backlogs so that the stop's fixed cost cancels. Run with `--ignored --nocapture` on an optimised build.
#[test]
#[ignore = "a measurement"]
fn measure_quarter_hours_a_second_of_recompute() {
    for every in [60, 5] {
        let (lo, hi) = (2, 16);
        let a = recompute_secs(&format!("rate-lo-{every}"), lo, every);
        let b = recompute_secs(&format!("rate-hi-{every}"), hi, every);
        let q = ((hi - lo) * 96) as f64;
        eprintln!(
            "recompute every={every}s quarter_hours={q} secs={:.3} rate={:.0}/s work_max_at_18s={:.0}",
            b - a,
            q / (b - a),
            18.0 * q / (b - a)
        );
    }
}

/// Readings every 15 minutes over `days` days ending a day ago, one call a day, newest day first; one in `good` of
/// good quality.
fn backfill(st: &mut Store, days: u64, good: u64) {
    for d in 1..=days {
        let rs: Vec<(u64, Option<f64>)> = (0..96u64)
            .map(|i| {
                let v = (i % good == 0).then_some(((d + i) % 17) as f64);
                (d * 86_400 + i * 900, v)
            })
            .collect();
        st.emit(Intent::Normal, &rs);
    }
}

/// Closed floors, every instant covered and no merge due.
fn at_rest(st: &Store, r: &Root) -> bool {
    r.floors.iter().all(|f| !f.rebuilding)
        && covers_everything(r)
        && plan(r, st.clock.wall().0, &POLICY).is_empty()
}

/// The parts of settled periods wider than a day, rebuilt or merged.
fn settled(r: &Root) -> Vec<PartRef> {
    let wide = |p: &&PartRef| p.class != Class::Delta && p.period_len > DAY as u64;
    r.parts.iter().filter(wide).copied().collect()
}

/// Readings every hour, 7 s off any the backfill gives, over the UTC days starting at `days`.
fn late_days(st: &mut Store, days: &[i64]) {
    let now = st.clock.wall().0;
    let rs: Vec<(u64, Option<f64>)> = (days.iter())
        .flat_map(|d| (0..24).map(move |i| d + (i * 3_600 + 7) * 1_000_000_000))
        .map(|t| (u64::try_from((now - t) / 1_000_000_000).unwrap(), t))
        .map(|(ago, t)| (ago, Some((t / 900_000_000_000 % 23) as f64)))
        .collect();
    st.emit(Intent::Normal, &rs);
}

/// Makes a checkpoint due and steps a hand-stepped job until the newest root satisfies `done`.
fn step_by_hand(st: &Store, what: &str, done: impl Fn(&Root) -> bool) {
    let (j, synced) = (job(st), st.synced());
    let mut now = later(2 * INTERVAL);
    for _ in 0..20_000 {
        j.step(synced, now, false);
        if floor(st).0 > 0 && done(&newest_root(&st.fs, &st.dir)) {
            return;
        }
        now = later(Duration::from_secs(1));
    }
    panic!("no root where {what}: {:?}", st.w.health());
}

/// A year at rest on the tree, then late days over a settled week and the settled 52 weeks, each checkpoint's under
/// the work bound: both parts are merged again with what overlays them, and no other settled part is touched.
fn trickle_over_a_settled_year(st: &mut Store) {
    backfill(st, 365, 4);
    st.w.reader().unwrap();
    let at = st.synced();
    step_by_hand(st, "the backfilled year is at rest", |r| {
        r.checkpoint >= at && at_rest(st, r)
    });
    let before = newest_root(&st.fs, &st.dir);
    let bases = settled(&before);
    let of = |len: i64| bases.iter().find(|p| p.period_len == len as u64);
    let week = *of(7 * DAY).expect("a settled week");
    let year = *of(364 * DAY).expect("a settled 52 weeks");
    let year_end = year.period_start + year.period_len as i64;
    let live = |r: &Root, p: &PartRef| r.parts.iter().any(|x| x.file_id == p.file_id);
    // Five late days over the week pass the floor of four; twenty over the 52 weeks pass an eighth of its bytes.
    // The round is where the bytes cross an eighth: if entry or block sizes change, re-tune it, never weaken it.
    for round in 0..5 {
        let mut days: Vec<i64> = (1..=4).map(|i| year_end - (round * 4 + i) * DAY).collect();
        days.push(week.period_start + round * DAY);
        late_days(st, &days);
        let at = st.synced();
        step_by_hand(st, "the late days are at rest", |r| {
            r.checkpoint >= at && at_rest(st, r)
        });
        let r = newest_root(&st.fs, &st.dir);
        let both = (live(&r, &week), live(&r, &year));
        assert_eq!(both, (round < 4, round < 4), "after round {round}");
    }
    let after = newest_root(&st.fs, &st.dir);
    assert_eq!(after.floors, before.floors, "overlaid, never escalated");
    for base in &bases {
        let same =
            |p: &&PartRef| (p.period_start, p.period_len) == (base.period_start, base.period_len);
        let now: Vec<PartRef> = settled(&after).iter().filter(same).copied().collect();
        assert_eq!(now.len(), 1, "one part of the period: {now:?}");
        let again = [week.file_id, year.file_id].contains(&base.file_id);
        let new = before.parts.iter().all(|p| p.file_id != now[0].file_id);
        assert_eq!(new, again, "{base:?}");
        assert_eq!(now[0].class == Class::Merged, again, "{:?}", now[0]);
    }
}

#[test]
fn a_year_of_late_data_ends_equal_to_a_rebuild() {
    let mut st = Store::new("late-year");
    history(&mut st);
    st.stop();
    // The threaded job's pace makes the merges' real time its share's; the merges are the same stepped by hand.
    st.hand = true;
    st.reopen();
    trickle_over_a_settled_year(&mut st);
    st.stop();
    st.hand = false;
    // The storm's readings are a minute off the first backfill's, so every one is a new fact.
    st.clock.advance(Duration::from_secs(60));
    st.reopen();
    backfill(&mut st, 365, 1);
    st.stop();
    assert!(
        tree_state(&st.fs, &st.dir).0.floors[0].rebuilding,
        "35,040 quarter-hours are over the work bound: the series is escalated, not checkpointed"
    );
    st.reopen();
    step_until(&st, "the floor is closed and the year covered", |r| {
        r.floors.iter().all(|f| !f.rebuilding) && covers_everything(r)
    });
    st.stop();
    let live = tree_state(&st.fs, &st.dir);
    assert_model(&st, &live.0, &live.1);
    let again = rebuilt(&mut st);
    assert_t3(&live, &again);
}
