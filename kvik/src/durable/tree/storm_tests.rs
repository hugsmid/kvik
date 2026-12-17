//! Backfill storms (design 7.1b A2.3): escalation, the work bound and the rebuild in hand.

use std::sync::Arc;
use std::time::Duration;

use super::Job;
use super::job::{INTERVAL, STEP_WORK};
use super::rebuild_tests::newest_root;
use super::tests::{Store, assert_t1, history, is_root, later, tree_state};
use crate::types::Intent;
use kvik_log::fs::Fs;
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

/// Measured, not pinned (A2.3 (c), Q-8161): quarter-hours a second of checkpoint recompute, from the difference of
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
