//! Paced tree work (tree-memory design section 5 M6 to M8, section 6): steps measured in units of work.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use proptest::prelude::*;

use super::Job;
use super::job::{
    CAP_WINDOW, CAP_WORK, CLOSE_WORK, DUTY, DUTY_BEHIND, DUTY_RETRY, INTERVAL, RETRY, STEP_WORK,
    STOP_READ, capped, near, rest_at,
};
use super::tests::{Store, assert_t1, history, later, skew, tree_state};
use crate::durable::lock;
use crate::env::{Env, ManualClock, MemFs};
use crate::types::Intent;
use kvik_log::entries::{Entry, ParameterChange};
use kvik_log::fs::{FaultOp, Fs};
use kvik_tree::LEVELS;
use kvik_tree::write::folded_levels;
use std::collections::BTreeSet;

/// Interval steps until no task is in hand, each checked against M6; returns the steps that left one in hand.
pub(super) fn run_paced(st: &Store, unit: Duration) -> usize {
    let job = st.w.tree.clone().unwrap();
    st.w.reader().unwrap();
    let mut now = later(Duration::ZERO);
    let mut held = 0;
    for i in 0.. {
        assert!(i < 10_000, "the job never came to rest");
        let before = job.units_spent();
        job.step(st.synced(), now, false);
        let spent = job.units_spent() - before;
        assert!(spent <= STEP_WORK + unit, "a step ran {spent:?}");
        if job.in_hand().is_none() {
            if i > 0 {
                return held;
            }
        } else {
            held += 1;
        }
        now = later(if i == 0 {
            2 * INTERVAL
        } else {
            Duration::from_secs(1)
        });
    }
    unreachable!()
}

/// A store with a root, reopened with `pairs` quarter-hours written since it.
pub(super) fn with_backlog(name: &str, pairs: u64) -> (Store, kvik_tree::root::Root) {
    let mut st = Store::new_hand(name);
    history(&mut st);
    st.stop();
    let (first, _) = tree_state(&st.fs, &st.dir);
    st.reopen();
    // One call a reading, so that the start's scan takes several pieces.
    for k in 0..pairs {
        st.emit(Intent::Normal, &[(k * 900 + 7, Some(k as f64))]);
    }
    (st, first)
}

/// T1 over the folded levels: the maintenance's roll-ups are T3's, not the facts'.
pub(super) fn assert_folded(st: &Store, p: &kvik_tree::Params) {
    let ids: BTreeSet<u8> = folded_levels(&LEVELS).iter().map(|l| l.id).collect();
    let (_, vis) = tree_state(&st.fs, &st.dir);
    let vis = vis
        .into_iter()
        .filter(|((_, l, _), _)| ids.contains(l))
        .collect();
    assert_t1(p, st.id.0, &st.current, &vis);
}

/// One interval step; returns its wait and the work it did.
pub(super) fn step_spent(j: &Job, st: &Store, now: Duration) -> (Option<Duration>, Duration) {
    let before = j.units_spent();
    let rest = j.step(st.synced(), now, false);
    (rest, j.units_spent() - before)
}

pub(super) fn job(st: &Store) -> Arc<Job> {
    st.w.tree.clone().unwrap()
}

/// Moves the store's wall clock, and the log's, on by `by`.
fn advance(st: &Store, by: Duration) {
    st.clock.advance(by);
    skew().fetch_add(u64::try_from(by.as_nanos()).unwrap(), Ordering::SeqCst);
}

/// Temporary files in the tree's directory.
fn temporaries(st: &Store) -> usize {
    st.fs
        .read_dir(&st.dir.join(kvik_tree::write::DIR))
        .map_or(0, |es| {
            es.iter().filter(|e| e.name.ends_with(".tmp")).count()
        })
}

/// A store whose day of readings is due for its day merge, stepped at `unit` a unit until a merge is in hand with its
/// part open.
fn with_merge_in_hand(name: &str, unit: Duration) -> Store {
    let mut st = Store::new_hand(name);
    history(&mut st);
    let j = job(&st);
    j.unit_cost(Some(unit));
    st.w.reader().unwrap();
    j.step(st.synced(), later(Duration::ZERO), false);
    advance(&st, Duration::from_secs(2 * 86_400 + 3_600));
    let mut now = later(2 * INTERVAL);
    for _ in 0..10_000 {
        j.step(st.synced(), now, false);
        if j.merging() && temporaries(&st) > 0 {
            return st;
        }
        now = later(Duration::from_secs(1));
    }
    panic!("no merge was taken in hand");
}

/// Whether the root holds a merged part of the readings' day.
fn day_merged(st: &Store) -> bool {
    let t = *st.current.keys().next().unwrap();
    let d = t - t.rem_euclid(kvik_tree::set::DAY);
    tree_state(&st.fs, &st.dir)
        .0
        .parts
        .iter()
        .any(|r| r.class == kvik_tree::part::Class::Merged && r.period_start == d)
}

#[test]
fn a_merge_in_hand_is_kept_across_a_due_checkpoint_and_publishes_after_it() {
    let mut st = with_merge_in_hand("paced-merge-kept", Duration::from_millis(10));
    let p = st.params();
    let j = job(&st);
    st.emit(Intent::Normal, &[(30, Some(5.0))]);
    let k0 = tree_state(&st.fs, &st.dir).0.checkpoint;
    let mut now = later(2 * INTERVAL);
    for i in 0.. {
        assert!(i < 10_000, "the merge never published");
        j.step(st.synced(), now, false);
        if !j.merging() && j.in_hand().is_none() {
            break;
        }
        now = later(Duration::from_secs(1));
    }
    let root = tree_state(&st.fs, &st.dir).0;
    assert!(root.checkpoint > k0);
    assert!(day_merged(&st));
    let merged = root
        .parts
        .iter()
        .find(|r| r.class == kvik_tree::part::Class::Merged)
        .unwrap();
    assert!(
        root.parts
            .iter()
            .any(|r| r.class == kvik_tree::part::Class::Delta && r.file_id > merged.file_id),
        "the merge kept the file it took before the checkpoint: it was not planned again"
    );
    assert_eq!(temporaries(&st), 0);
    st.stop();
    assert_folded(&st, &p);
}

#[test]
fn a_stop_inside_a_merge_abandons_it_within_close_work_and_the_next_start_merges() {
    let mut st = with_merge_in_hand("paced-merge-stop", Duration::from_millis(10));
    let p = st.params();
    let j = job(&st);
    assert!(!day_merged(&st));
    let before = j.units_spent();
    st.w.shutdown().unwrap();
    assert!(j.units_spent() - before <= CLOSE_WORK);
    assert!(!j.merging());
    assert_eq!(temporaries(&st), 0, "the stop removed the merge's part");
    assert!(!day_merged(&st));
    st.reopen();
    job(&st).unit_cost(Some(Duration::ZERO));
    st.w.reader().unwrap();
    let j = job(&st);
    let mut now = later(2 * INTERVAL);
    for i in 0.. {
        assert!(i < 10_000, "the merge never published after the start");
        j.step(st.synced(), now, false);
        if day_merged(&st) && j.in_hand().is_none() {
            break;
        }
        now = later(Duration::from_secs(1));
    }
    st.stop();
    assert_folded(&st, &p);
}

#[test]
fn a_kill_inside_a_merge_leaves_a_store_that_starts_removes_the_temporary_and_merges() {
    let mut st = with_merge_in_hand("paced-merge-kill", Duration::from_millis(10));
    let p = st.params();
    assert!(temporaries(&st) > 0);
    let copy = st.fs.snapshot();
    st.w.shutdown().unwrap();
    st.fs = copy;
    assert!(
        temporaries(&st) > 0,
        "the killed store keeps the merge's temporary part"
    );
    st.reopen();
    job(&st).unit_cost(Some(Duration::ZERO));
    st.w.reader().unwrap();
    let j = job(&st);
    let mut now = later(2 * INTERVAL);
    for i in 0.. {
        assert!(i < 10_000, "the merge never published after the kill");
        j.step(st.synced(), now, false);
        if day_merged(&st) && j.in_hand().is_none() {
            break;
        }
        now = later(Duration::from_secs(1));
    }
    assert_eq!(temporaries(&st), 0);
    st.stop();
    assert_folded(&st, &p);
}

#[test]
fn an_interval_checkpoint_runs_in_steps_of_step_work_and_brings_every_pair_up() {
    let (st, first) = with_backlog("paced-interval", 200);
    let unit = Duration::from_millis(10);
    job(&st).unit_cost(Some(unit));
    let held = run_paced(&st, unit);
    assert!(held > 1, "{held} steps held a task");
    assert_eq!(st.w.dirty.len(), 0);
    assert_eq!(job(&st).behind(), None);
    assert!(tree_state(&st.fs, &st.dir).0.checkpoint > first.checkpoint);
    st.w.shutdown().unwrap();
}

#[test]
fn a_step_after_one_that_used_its_budget_rests_for_the_duty() {
    let (st, _) = with_backlog("paced-rest", 200);
    let j = job(&st);
    j.unit_cost(Some(Duration::from_millis(10)));
    st.w.reader().unwrap();
    let now = later(Duration::ZERO);
    j.step(st.synced(), now, false);
    let now = later(2 * INTERVAL);
    let (rest, spent) = step_spent(&j, &st, now);
    assert!(j.in_hand().is_some());
    assert_eq!(spent, Duration::from_millis(30));
    assert_eq!(rest, Some(rest_at(spent, DUTY)));
    assert_eq!(rest, Some(Duration::from_millis(600)));
    let spent = j.units_spent();
    let early = j.step(Default::default(), now + Duration::from_millis(100), false);
    assert_eq!(early, Some(Duration::from_millis(500)));
    assert_eq!(j.units_spent(), spent, "no work inside the rest");
    st.w.shutdown().unwrap();
}

#[test]
fn a_stop_abandons_a_checkpoint_whose_next_unit_passes_close_work_and_the_next_start_catches_up() {
    let (mut st, first) = with_backlog("paced-stop", 200);
    let p = st.params();
    let j = job(&st);
    j.unit_cost(Some(Duration::from_millis(100)));
    st.read_now();
    st.w.shutdown().unwrap();
    assert!(j.units_spent() <= CLOSE_WORK, "{:?}", j.units_spent());
    assert!(
        j.units_spent() > Duration::ZERO,
        "the stop began a checkpoint"
    );
    let (left, _) = tree_state(&st.fs, &st.dir);
    assert_eq!(
        left.checkpoint, first.checkpoint,
        "the stop left the backlog"
    );
    st.reopen();
    run_paced(&st, Duration::ZERO);
    assert!(tree_state(&st.fs, &st.dir).0.checkpoint > left.checkpoint);
    assert_folded(&st, &p);
    st.w.shutdown().unwrap();
}

#[test]
fn a_stop_finishes_a_checkpoint_whose_units_fit_close_work() {
    let (st, first) = with_backlog("paced-stop-fits", 200);
    let j = job(&st);
    j.unit_cost(Some(Duration::from_millis(80)));
    st.read_now();
    st.w.shutdown().unwrap();
    assert_eq!(j.units_spent(), Duration::from_millis(240));
    assert!(tree_state(&st.fs, &st.dir).0.checkpoint > first.checkpoint);
}

#[test]
fn a_view_is_near_the_mark_up_to_stop_read_items_of_one_generation() {
    let at = |generation, sequence| kvik_log::writer::Position {
        generation,
        sequence,
    };
    assert!(near(at(0, 10), at(0, 10)));
    assert!(near(at(0, 10), at(0, 10 + STOP_READ)));
    assert!(!near(at(0, 10), at(0, 11 + STOP_READ)));
    assert!(!near(at(0, 10), at(1, 10)));
    assert!(
        near(at(0, 10), at(0, 3)),
        "a view past the mark reads nothing"
    );
}

#[test]
fn a_stop_whose_reader_is_more_than_stop_read_items_short_of_the_mark_begins_no_checkpoint() {
    let (mut st, first) = with_backlog("paced-stop-far", 0);
    let p = st.params();
    st.read_now();
    let before = st.synced().sequence;
    for chunk in 0..11u64 {
        let rs: Vec<(u64, Option<f64>)> = (0..10_000u64)
            .map(|k| (chunk * 10_000 + k + 1, Some(k as f64)))
            .collect();
        st.emit(Intent::Normal, &rs);
    }
    assert!(st.synced().sequence - before > STOP_READ);
    let j = job(&st);
    let spent = j.units_spent();
    st.w.shutdown().unwrap();
    assert_eq!(
        j.units_spent(),
        spent,
        "the stop read the log for a checkpoint"
    );
    assert_eq!(tree_state(&st.fs, &st.dir).0.checkpoint, first.checkpoint);
    st.reopen();
    run_paced(&st, Duration::ZERO);
    assert!(tree_state(&st.fs, &st.dir).0.checkpoint > first.checkpoint);
    assert_folded(&st, &p);
    st.w.shutdown().unwrap();
}

#[test]
fn a_stop_during_the_starts_scan_abandons_it_and_runs_no_unit() {
    let (mut st, _) = with_backlog("paced-scan-stop", 800);
    job(&st).unit_cost(Some(Duration::from_secs(1)));
    st.w.reader().unwrap();
    st.w.shutdown().unwrap();
    super::job::UNITS_AT_OPEN.set(Some(Duration::from_millis(10)));
    st.reopen();
    super::job::UNITS_AT_OPEN.set(None);
    let j = job(&st);
    // A view at the mark: the stop could begin a checkpoint, and must not after a scan (T1).
    st.read_now();
    j.step_unstarted(st.synced(), later(Duration::ZERO));
    assert_eq!(j.in_hand(), Some("scan"));
    let spent = j.units_spent();
    let before = tree_state(&st.fs, &st.dir).0.checkpoint;
    st.w.shutdown().unwrap();
    // The shutdown's last interval step and a racing one may each run a budget; the scan left is about 120 ms.
    let ran = j.units_spent() - spent;
    assert!(
        ran <= 2 * (STEP_WORK + Duration::from_millis(10)),
        "{ran:?}"
    );
    assert_eq!(tree_state(&st.fs, &st.dir).0.checkpoint, before);
}

#[test]
fn a_stop_with_a_reader_that_never_read_begins_no_checkpoint() {
    let (st, first) = with_backlog("paced-stop-unread", 0);
    let j = job(&st);
    j.unit_cost(Some(Duration::from_millis(1)));
    st.w.reader().unwrap();
    j.step_unstarted(st.synced(), later(Duration::ZERO));
    assert_eq!(j.in_hand(), None);
    let mut st = st;
    st.emit(Intent::Normal, &[(7, Some(1.0)), (907, Some(2.0))]);
    assert!(st.w.dirty.len() > 0);
    let spent = j.units_spent();
    st.w.shutdown().unwrap();
    assert_eq!(
        j.units_spent(),
        spent,
        "a first read at a stop reads the log"
    );
    assert_eq!(tree_state(&st.fs, &st.dir).0.checkpoint, first.checkpoint);
}

#[test]
fn units_longer_than_the_step_budget_still_take_only_the_duty_of_the_time() {
    let (st, _) = with_backlog("paced-long-units", 200);
    let j = job(&st);
    j.unit_cost(Some(20 * STEP_WORK));
    st.read_now();
    j.step(st.synced(), later(Duration::ZERO), false);
    let (mut work, mut elapsed) = (Duration::ZERO, Duration::ZERO);
    let mut now = later(Duration::from_secs(1));
    let mut steps = 0;
    while j.in_hand().is_some() && steps < 40 {
        let before = j.units_spent();
        let wait = j.step(st.synced(), now, false).unwrap();
        work += j.units_spent() - before;
        elapsed += wait;
        steps += 1;
        now = later(wait);
    }
    assert!(steps >= 3, "{steps} steps");
    assert!(
        elapsed < INTERVAL,
        "the test stays within the first interval"
    );
    assert!(
        work * 100 <= elapsed * DUTY,
        "{work:?} of work in {elapsed:?}"
    );
    st.w.shutdown().unwrap();
}

#[test]
fn tree_work_begun_in_any_cap_window_stays_within_the_cap() {
    let mut st = Store::new_hand("paced-cap");
    history(&mut st);
    let j = job(&st);
    j.unit_cost(Some(2 * STEP_WORK));
    st.w.reader().unwrap();
    j.step(st.synced(), later(Duration::ZERO), false);
    advance(&st, Duration::from_secs(2 * 86_400 + 3_600));
    let mut now = later(2 * INTERVAL);
    let mut steps: Vec<(Duration, Duration)> = Vec::new();
    for _ in 0..5_000 {
        let (wait, spent) = step_spent(&j, &st, now);
        if !spent.is_zero() {
            steps.push((now, spent));
        }
        now = later(wait.unwrap_or(INTERVAL).min(INTERVAL));
    }
    let total: Duration = steps.iter().map(|s| s.1).sum();
    assert!(total > 3 * CAP_WORK, "{total:?} of work");
    for (i, &(at, _)) in steps.iter().enumerate() {
        let window: Duration = steps[i..]
            .iter()
            .take_while(|s| s.0 < at + CAP_WINDOW)
            .map(|s| s.1)
            .sum();
        assert!(window <= CAP_WORK, "{window:?} begun from {at:?}");
    }
    st.w.shutdown().unwrap();
}

#[test]
fn a_step_longer_than_the_cap_runs_alone_once_the_window_is_empty() {
    let mut recent = VecDeque::from([(Duration::from_secs(10), Duration::from_millis(100))]);
    let long = CAP_WORK + STEP_WORK;
    assert_eq!(
        capped(&mut recent, Duration::from_secs(20), long),
        Some(Duration::from_secs(50))
    );
    assert_eq!(capped(&mut recent, Duration::from_secs(70), long), None);
    assert!(recent.is_empty());
    recent.extend([
        (Duration::from_secs(1), Duration::from_millis(300)),
        (Duration::from_secs(2), Duration::from_millis(200)),
    ]);
    assert_eq!(capped(&mut recent, Duration::from_secs(3), STEP_WORK), None);
    let to_the_cap = CAP_WORK - Duration::from_millis(500);
    assert_eq!(
        capped(&mut recent, Duration::from_secs(3), to_the_cap),
        None
    );
    assert_eq!(
        capped(&mut recent, Duration::from_secs(3), 5 * STEP_WORK),
        Some(Duration::from_secs(58))
    );
}

#[test]
fn a_checkpoint_in_hand_for_longer_than_an_interval_rests_for_the_behind_duty() {
    let (st, _) = with_backlog("paced-behind", 200);
    let j = job(&st);
    // One unit a step: the checkpoint's preparation, its series, its publication.
    j.unit_cost(Some(Duration::from_millis(30)));
    st.read_now();
    // The start's scan ends and the first checkpoint follows it in the same step (Q-2554).
    j.step(st.synced(), later(Duration::ZERO), false);
    assert_eq!(j.in_hand(), Some("checkpoint"));
    let (rest, spent) = step_spent(&j, &st, later(INTERVAL + Duration::from_secs(1)));
    assert_eq!(j.in_hand(), Some("checkpoint"));
    assert_eq!(rest, Some(rest_at(spent, DUTY_BEHIND)));
    st.w.shutdown().unwrap();
}

#[test]
fn a_checkpoint_that_fails_after_holding_its_cut_across_steps_is_retried_at_the_retry_duty() {
    let (st, _) = with_backlog("paced-hot", 200);
    let j = job(&st);
    j.unit_cost(Some(Duration::from_millis(30)));
    st.read_now();
    j.step(st.synced(), later(Duration::ZERO), false);
    j.step(st.synced(), later(Duration::from_secs(1)), false);
    assert_eq!(
        j.in_hand(),
        Some("checkpoint"),
        "its series written, its publication next"
    );
    for _ in 0..8 {
        st.fs
            .fail_nth(FaultOp::Create, "/tree/", 0, std::io::ErrorKind::Other);
    }
    j.step(st.synced(), later(Duration::from_secs(1)), false);
    assert_eq!(j.in_hand(), None, "the publication failed");
    assert!(j.behind().is_some());
    st.fs.restart();
    let (rest, spent) = step_spent(&j, &st, later(RETRY));
    assert_eq!(j.in_hand(), Some("checkpoint"));
    assert_eq!(rest, Some(rest_at(spent, DUTY_RETRY)));
    st.w.shutdown().unwrap();
}

#[test]
fn a_stop_before_the_first_step_starts_no_tree_and_opens_no_reader() {
    let fs = MemFs::new();
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = Env::test(clock);
    env.fs = Arc::new(fs.clone());
    let job = Job::new(super::job::Parts {
        dir: "tree-unit/no-start-reader".into(),
        env,
        latch: Arc::default(),
        recorded: Vec::new(),
        id: kvik_tree::write::Identity {
            generation: 1,
            reset: Default::default(),
            store_id: [0; 16],
        },
        reset_after: None,
        fresh: true,
        dirty: Arc::default(),
        disk_critical: 0,
    });
    let asked = Arc::new(AtomicBool::new(false));
    let a = asked.clone();
    job.readers(Box::new(move |_| {
        a.store(true, Ordering::SeqCst);
        Ok(None)
    }));
    assert_eq!(job.step(Default::default(), Duration::ZERO, true), None);
    assert!(!job.started());
    assert!(!asked.load(Ordering::SeqCst));
}

#[test]
fn short_runs_over_a_backlog_each_end_with_k_at_the_mark() {
    let (mut st, _) = with_backlog("paced-short-runs", 40);
    for run in 0..3u64 {
        let mark = st.w.log().as_ref().unwrap().sync_mark().unwrap();
        let j = job(&st);
        j.unit_cost(Some(Duration::from_secs(1)));
        st.w.reader().unwrap();
        st.w.shutdown().unwrap();
        assert!(
            tree_state(&st.fs, &st.dir).0.checkpoint < mark,
            "run {run}: the stop left its pairs"
        );
        st.reopen();
        st.w.reader().unwrap();
        let j = job(&st);
        j.step_unstarted(st.synced(), later(Duration::ZERO));
        assert_eq!(j.in_hand(), None);
        assert_eq!(
            tree_state(&st.fs, &st.dir).0.checkpoint,
            mark,
            "run {run}: the first checkpoint follows the scan, not the next interval"
        );
        let more: Vec<(u64, Option<f64>)> = (0..20u64)
            .map(|k| (k * 900 + 11 + run, Some(-(k as f64))))
            .collect();
        st.emit(Intent::Normal, &more);
    }
    st.w.shutdown().unwrap();
}

#[test]
fn a_node_changing_entry_committed_above_a_paced_checkpoints_k_keeps_its_series_marked() {
    let (st, _) = with_backlog("paced-rebuild-mark", 100);
    let j = job(&st);
    j.unit_cost(Some(Duration::from_millis(30)));
    let stale_after = |s: i64| {
        let change = ParameterChange {
            id: st.id.0,
            effective: Some(st.clock.wall().0),
            staleness: Some((Some(s * 1_000_000_000), true)),
            ..ParameterChange::default()
        };
        st.w.commit_entry_held(&mut lock(&st.w.decider), Entry::ParameterChange(change))
            .unwrap();
    };
    stale_after(60);
    st.read_now();
    j.step(st.synced(), later(Duration::ZERO), false);
    assert_eq!(j.in_hand(), Some("checkpoint"));
    stale_after(120);
    for i in 0.. {
        assert!(
            i < INTERVAL.as_secs(),
            "the checkpoint must end within an interval, or the next one takes the mark"
        );
        j.step(st.synced(), later(Duration::from_secs(1)), false);
        if j.in_hand().is_none() {
            break;
        }
    }
    assert!(
        st.w.dirty.take().2.contains(&st.id.0),
        "Q-2590: the mark above K went with the one below it"
    );
    run_paced(&st, Duration::from_millis(30));
    assert!(st.w.dirty.take().2.is_empty());
    st.w.shutdown().unwrap();
}

#[test]
fn a_start_whose_scan_fails_scans_again_and_the_tree_ends_equal_to_the_facts() {
    let (mut st, first) = with_backlog("paced-scan-fails", 200);
    let p = st.params();
    job(&st).unit_cost(Some(Duration::from_secs(1)));
    st.w.reader().unwrap();
    st.w.shutdown().unwrap();
    assert_eq!(tree_state(&st.fs, &st.dir).0.checkpoint, first.checkpoint);
    super::job::FAIL_SCANS_AT_OPEN.set(1);
    st.reopen();
    super::job::FAIL_SCANS_AT_OPEN.set(0);
    st.w.reader().unwrap();
    run_paced(&st, Duration::ZERO);
    run_paced(&st, Duration::ZERO);
    assert_folded(&st, &p);
    st.w.shutdown().unwrap();
}

#[test]
fn a_stop_finishes_the_checkpoint_in_hand_and_prepares_no_other() {
    let (st, first) = with_backlog("paced-stop-in-hand", 200);
    let j = job(&st);
    j.unit_cost(Some(Duration::from_millis(30)));
    st.read_now();
    j.step(st.synced(), later(Duration::ZERO), false);
    j.step(st.synced(), later(Duration::from_secs(1)), false);
    assert_eq!(j.in_hand(), Some("checkpoint"));
    let spent = j.units_spent();
    st.w.shutdown().unwrap();
    assert_eq!(
        j.units_spent() - spent,
        Duration::from_millis(30),
        "its publication only"
    );
    assert!(tree_state(&st.fs, &st.dir).0.checkpoint > first.checkpoint);
}

#[test]
fn a_stop_counts_its_checkpoints_preparation_as_the_longest_unit_before_the_first_series() {
    let (st, first) = with_backlog("paced-stop-preparation", 200);
    let j = job(&st);
    j.unit_cost(Some(Duration::from_millis(200)));
    st.read_now();
    let spent = j.units_spent();
    st.w.shutdown().unwrap();
    assert_eq!(
        j.units_spent() - spent,
        Duration::from_millis(200),
        "Q-2552: 200 ms spent and a unit of 200 ms pass CLOSE_WORK"
    );
    assert_eq!(tree_state(&st.fs, &st.dir).0.checkpoint, first.checkpoint);
}

/// A checkpoint in hand after one step, its next unit failing; returns the job.
fn fail_after_steps(st: &Store, steps: usize) -> Arc<Job> {
    let j = job(st);
    j.unit_cost(Some(Duration::from_millis(30)));
    st.read_now();
    j.step(st.synced(), later(Duration::ZERO), false);
    for _ in 1..steps {
        j.step(st.synced(), later(Duration::from_secs(1)), false);
    }
    assert_eq!(j.in_hand(), Some("checkpoint"));
    for op in [FaultOp::Create, FaultOp::Write] {
        for _ in 0..8 {
            st.fs.fail_nth(op, "/tree/", 0, std::io::ErrorKind::Other);
        }
    }
    j.step(st.synced(), later(Duration::from_secs(1)), false);
    assert_eq!(j.in_hand(), None, "the unit failed");
    st.fs.restart();
    j
}

#[test]
fn a_checkpoint_that_fails_in_the_step_after_its_first_is_retried_at_the_usual_duty() {
    let (st, _) = with_backlog("paced-cold", 200);
    let j = fail_after_steps(&st, 1);
    let (rest, spent) = step_spent(&j, &st, later(RETRY));
    assert_eq!(j.in_hand(), Some("checkpoint"));
    assert_eq!(rest, Some(rest_at(spent, DUTY)));
    st.w.shutdown().unwrap();
}

#[test]
fn the_retry_duty_ends_when_a_checkpoint_succeeds() {
    let (mut st, _) = with_backlog("paced-hot-ends", 200);
    let j = fail_after_steps(&st, 2);
    let (rest, spent) = step_spent(&j, &st, later(RETRY));
    assert_eq!(rest, Some(rest_at(spent, DUTY_RETRY)));
    for i in 0.. {
        assert!(i < 10_000);
        j.step(st.synced(), later(Duration::from_secs(1)), false);
        if j.in_hand() != Some("checkpoint") {
            break;
        }
    }
    assert_eq!(j.behind(), None, "the retried checkpoint succeeded");
    st.emit(Intent::Normal, &[(7, Some(1.0))]);
    let (rest, spent) = step_spent(&j, &st, later(INTERVAL + Duration::from_secs(1)));
    assert_eq!(j.in_hand(), Some("checkpoint"));
    assert_eq!(rest, Some(rest_at(spent, DUTY)));
    st.w.shutdown().unwrap();
}

/// Cases of the paced property: a hundredth of `PROPTEST_CASES`, 8 to 96 (Q-2990).
fn paced_cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(8, |n: u32| (n / 100).clamp(8, 96))
}

#[test]
fn paced_steps_with_commits_between_and_a_stop_or_a_kill_anywhere_end_equal_to_the_facts_after_the_next_start()
 {
    use proptest::test_runner::TestRunner;
    // The macro's `PROPTEST_CASES` would override the cap.
    let mut runner = TestRunner::new(ProptestConfig {
        cases: paced_cases(),
        ..ProptestConfig::default()
    });
    let input = (
        prop::sample::select(vec![0u64, 3, 10, 30, 90, 260]),
        0usize..6,
        1u64..60,
        prop::collection::vec(any::<bool>(), 6),
        any::<bool>(),
        prop::sample::select(vec![usize::MAX, 1, 5]),
    );
    runner
        .run(&input, |(unit_ms, steps, pairs, commits, kill, piece)| {
            let (mut st, _) = with_backlog("paced-any", pairs);
            let p = st.params();
            let j = job(&st);
            j.unit_cost((unit_ms > 0).then(|| Duration::from_millis(unit_ms)));
            j.set_series_piece(piece);
            st.read_now();
            let mut now = later(Duration::ZERO);
            for (i, &commit) in commits.iter().enumerate().take(steps) {
                j.step(st.synced(), now, false);
                if commit {
                    let i = i as u64;
                    st.emit(
                        Intent::Normal,
                        &[
                            (i * 900 + 13, Some(i as f64)),
                            ((60 + i) * 900 + 5, Some(1.0)),
                        ],
                    );
                }
                now = later(if i == 0 {
                    2 * INTERVAL
                } else {
                    Duration::from_millis(500)
                });
            }
            if kill {
                let copy = st.fs.snapshot();
                st.w.shutdown().unwrap();
                st.fs = copy;
            } else {
                st.w.shutdown().unwrap();
            }
            st.reopen();
            run_paced(&st, Duration::ZERO);
            assert_folded(&st, &p);
            st.w.shutdown().unwrap();
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_checkpoint_due_before_the_store_gives_its_reader_waits_and_reports_no_failure() {
    let fs = MemFs::new();
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = Env::test(clock);
    env.fs = Arc::new(fs.clone());
    let job = Job::new(super::job::Parts {
        dir: "tree-unit/unwired".into(),
        env,
        latch: Arc::default(),
        recorded: Vec::new(),
        id: kvik_tree::write::Identity {
            generation: 1,
            reset: Default::default(),
            store_id: [0; 16],
        },
        reset_after: None,
        fresh: true,
        dirty: Arc::default(),
        disk_critical: 0,
    });
    let due = INTERVAL + Duration::from_secs(60);
    job.step(Default::default(), Duration::ZERO, false);
    assert!(
        job.started(),
        "a step before the reader still starts the files"
    );
    assert_eq!(job.step(Default::default(), due, false), Some(RETRY));
    assert_eq!(job.behind(), None);
    job.readers(Box::new(|_| Ok(None)));
    job.step(Default::default(), due + RETRY, false);
    assert_eq!(job.behind().as_deref(), Some("tree reader: none"));
}
