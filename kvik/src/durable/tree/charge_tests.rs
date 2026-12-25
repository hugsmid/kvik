//! A clock that jumps inside a unit of tree work, as after a suspend: what the step is charged (Q-13733, Q-13734).

use std::sync::Arc;
use std::time::Duration;

use kvik_log::writer::Position as LogPos;
use kvik_log::writer::share::MOST_CHARGED;

use super::Job;
use super::job::{CAP_WINDOW, CLOSE_WORK, INTERVAL};
use super::paced_tests::{assert_folded, job, run_paced, step_spent, with_backlog};
use super::tests::{Store, later, tree_state};
use crate::types::Intent;

const JUMP: Duration = Duration::from_secs(3_600);
const SMALL: Duration = Duration::from_millis(1);

/// A store at rest after a checkpoint, with 200 quarter-hours written since and the next checkpoint due at the step
/// time returned; a checkpoint folds five of them a unit.
fn due(name: &str) -> (Store, Arc<Job>, LogPos, Duration) {
    let (mut st, _) = with_backlog(name, 4);
    run_paced(&st, Duration::ZERO);
    let rs: Vec<(u64, Option<f64>)> = (0..200u64)
        .map(|k| (k * 900 + 11, Some(-(k as f64))))
        .collect();
    st.emit(Intent::Normal, &rs);
    st.read_now();
    let j = job(&st);
    j.set_series_piece(5);
    let k = tree_state(&st.fs, &st.dir).0.checkpoint;
    (st, j, k, later(2 * INTERVAL))
}

/// Follows the waits the job returns from `wait` on until a step works; returns when it began and its own wait.
fn next_work(st: &Store, j: &Job, mut wait: Option<Duration>) -> (Duration, Option<Duration>) {
    for _ in 0..1_000 {
        let now = later(wait.expect("a wait"));
        let (next, spent) = step_spent(j, st, now);
        if !spent.is_zero() {
            return (now, next);
        }
        wait = next;
    }
    panic!("no step worked");
}

/// Steps `due`'s store with a jump in the checkpoint's preparation, or in its first series unit; returns the jumped
/// step's start and wait, the checkpoint in hand and units small again.
fn jumped(st: &Store, j: &Job, at: Duration, in_series: bool) -> (Duration, Option<Duration>) {
    let mut now = at;
    if in_series {
        j.unit_cost(Some(Duration::from_millis(30)));
        let (wait, _) = step_spent(j, st, now);
        now = later(wait.unwrap());
    }
    j.unit_cost(Some(JUMP));
    let (wait, spent) = step_spent(j, st, now);
    assert_eq!(spent, JUMP, "one unit ends the step");
    assert_eq!(j.in_hand(), Some("checkpoint"));
    j.unit_cost(Some(SMALL));
    (now, wait)
}

#[test]
fn a_unit_over_an_hours_clock_jump_is_followed_by_the_next_step_within_a_minute() {
    for (name, in_series) in [("charge-prepare", false), ("charge-series", true)] {
        let (st, j, _, at) = due(name);
        let (began, wait) = jumped(&st, &j, at, in_series);
        let (resumed, _) = next_work(&st, &j, wait);
        assert!(
            resumed - began <= Duration::from_secs(60),
            "{name}: resumed after {:?}",
            resumed - began
        );
        st.w.shutdown().unwrap();
    }
}

#[test]
fn the_steps_after_a_clock_jump_keep_the_usual_pace() {
    for (name, in_series) in [("charge-pace", false), ("charge-pace-series", true)] {
        let (st, j, _, at) = due(name);
        let (_, wait) = jumped(&st, &j, at, in_series);
        // Nine steps of 50 ms fit the cap; a jump kept as the longest unit would leave room for one.
        j.unit_cost(Some(Duration::from_millis(50)));
        let (resumed, mut wait) = next_work(&st, &j, wait);
        let mut steps = 0;
        loop {
            let (now, next) = next_work(&st, &j, wait);
            if now >= resumed + CAP_WINDOW {
                break;
            }
            steps += 1;
            wait = next;
        }
        assert!(steps >= 5, "{name}: {steps} steps in the next minute");
        st.w.shutdown().unwrap();
    }
}

#[test]
fn a_stop_after_a_clock_jump_in_a_unit_finishes_its_checkpoint() {
    for (name, in_series) in [("charge-stop", false), ("charge-stop-series", true)] {
        let (st, j, k, at) = due(name);
        let p = st.params();
        jumped(&st, &j, at, in_series);
        let mark = st.synced();
        st.w.shutdown().unwrap();
        assert!(j.units_spent() <= CLOSE_WORK);
        let root = tree_state(&st.fs, &st.dir).0;
        assert!(mark > k);
        assert_eq!(root.checkpoint, mark, "{name}");
        assert_folded(&st, &p);
    }
}

#[test]
fn a_stop_still_abandons_a_checkpoint_whose_own_unit_passes_close_work() {
    let (mut st, j, k, at) = due("charge-in-stop");
    let p = st.params();
    j.unit_cost(Some(Duration::from_millis(30)));
    step_spent(&j, &st, at);
    assert_eq!(j.in_hand(), Some("checkpoint"));
    j.unit_cost(Some(JUMP));
    st.w.shutdown().unwrap();
    assert_eq!(j.units_spent(), JUMP, "no unit follows the one that jumped");
    assert_eq!(tree_state(&st.fs, &st.dir).0.checkpoint, k);
    st.reopen();
    run_paced(&st, Duration::ZERO);
    assert!(tree_state(&st.fs, &st.dir).0.checkpoint > k);
    assert_folded(&st, &p);
    st.w.shutdown().unwrap();
}

#[test]
fn a_unit_of_the_most_charged_counts_as_the_longest_and_one_above_it_does_not() {
    for (name, unit, finished) in [
        ("charge-at-most", MOST_CHARGED, false),
        (
            "charge-above-most",
            MOST_CHARGED + Duration::from_nanos(1),
            true,
        ),
    ] {
        let (st, j, k, at) = due(name);
        j.unit_cost(Some(unit));
        step_spent(&j, &st, at);
        // The preparation is not a unit of the task: the series unit after it is.
        step_spent(&j, &st, later(CAP_WINDOW));
        assert_eq!(j.in_hand(), Some("checkpoint"));
        j.unit_cost(Some(SMALL));
        st.w.shutdown().unwrap();
        let now = tree_state(&st.fs, &st.dir).0.checkpoint;
        assert_eq!(now > k, finished, "{name}");
    }
}
