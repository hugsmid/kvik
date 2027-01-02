//! Design 7.1b A2.3 (e), (f), A1.9: due by positions and its wake, `SCAN_MAX`, the `Released` discard and the whole
//! job's disk estimate.

use std::time::Duration;

use kvik_log::writer::Position as LogPos;
use kvik_tree::root::Root;

use super::Dirty;
use super::job::INTERVAL;
use super::job::pace::{RELEASED_AT_PIECE, RELEASED_AT_SCAN};
use super::rebuild_tests::newest_root;
use super::tests::{Store, history, later, tree_state};
use crate::types::Intent;

fn p(s: u64) -> LogPos {
    LogPos {
        generation: 1,
        sequence: s,
    }
}

/// Steps the hand-stepped job a second at a time, at most `n` times, until the newest root satisfies `done`.
fn hand_until(st: &Store, n: u32, done: impl Fn(&Root) -> bool) -> bool {
    let j = st.w.tree.clone().unwrap();
    for _ in 0..n {
        j.step(st.synced(), later(Duration::from_secs(1)), false);
        if done(&newest_root(&st.fs, &st.dir)) {
            return true;
        }
    }
    false
}

/// A hand-stepped store with `stretch` as the job's `STRETCH_MAX`, its first checkpoint landed and its job at rest.
fn checkpointed(name: &str, stretch: u64) -> (Store, LogPos, Duration) {
    super::job::STRETCH_MAX_AT_OPEN.set(stretch);
    let mut st = Store::new_hand(name);
    super::job::STRETCH_MAX_AT_OPEN.set(super::read::STRETCH_MAX);
    st.emit(Intent::Normal, &[(30, Some(1.0))]);
    st.w.reader().unwrap();
    // Past the quarter-hour's 20 s, so the next interval checkpoint is almost a whole interval away.
    st.clock.advance(Duration::from_secs(30));
    let j = st.w.tree.clone().unwrap();
    let mut now = later(2 * INTERVAL);
    for _ in 0..10_000 {
        j.step(st.synced(), now, false);
        if j.in_hand().is_none() && !j.merging() {
            break;
        }
        now = later(Duration::from_secs(1));
    }
    let k = newest_root(&st.fs, &st.dir).checkpoint;
    assert!(k.sequence > 0, "a first checkpoint");
    (st, k, now)
}

#[test]
fn a_checkpoint_is_due_when_the_mark_passes_half_the_stretch_and_not_within_a_minute() {
    let (mut st, k, at) = checkpointed("due-by-positions", 8);
    let j = st.w.tree.clone().unwrap();
    let rs: Vec<(u64, Option<f64>)> = (0..6u64).map(|i| (20 + i, Some(i as f64))).collect();
    st.emit(Intent::Normal, &rs);
    st.read_now();
    let mut now = at;
    while now < at + Duration::from_secs(55) {
        now = later(Duration::from_secs(5));
        j.step(st.synced(), now, false);
        assert_eq!(
            newest_root(&st.fs, &st.dir).checkpoint,
            k,
            "no checkpoint within a minute of the last"
        );
    }
    let landed = hand_until(&st, 30, |r| r.checkpoint > k);
    assert!(
        landed,
        "a checkpoint once a minute has passed, well before the quarter-hour"
    );
    let woken = j.woken();
    let rs: Vec<(u64, Option<f64>)> = (0..6u64).map(|i| (40 + i, Some(i as f64))).collect();
    st.emit(Intent::Normal, &rs);
    assert_eq!(
        j.woken(),
        woken + 1,
        "the published checkpoint armed the wake again"
    );
}

#[test]
fn a_mark_within_half_the_stretch_leaves_the_checkpoint_on_the_quarter_hour() {
    let (mut st, k, _) = checkpointed("not-due-by-positions", 64);
    st.emit(Intent::Normal, &[(20, Some(2.0)), (21, Some(3.0))]);
    st.read_now();
    assert!(
        !hand_until(&st, 300, |r| r.checkpoint > k),
        "five minutes with the mark inside half the stretch take no checkpoint"
    );
}

#[test]
fn a_commit_past_the_threshold_wakes_the_job() {
    let d = Dirty::default();
    let key = (1, 0);
    d.wake_above(p(10), 4);
    for s in [11, 13, 14] {
        d.begin(&[key]);
        d.settle(&[key], Ok(Some(p(s))));
    }
    assert_eq!(d.woken(), 0, "no wake at or below K plus half the stretch");
    d.begin(&[key]);
    d.settle(&[key], Ok(None));
    d.begin(&[key]);
    d.settle(&[key], Err(()));
    assert_eq!(d.woken(), 0, "an uncommitted call wakes nothing");
    d.begin(&[key]);
    d.settle(&[key], Ok(Some(p(15))));
    assert_eq!(d.woken(), 1);
    d.begin(&[key]);
    d.settle(&[key], Ok(Some(p(40))));
    assert_eq!(d.woken(), 1, "once until the job arms it again");
    d.wake_above(p(40), 4);
    d.begin(&[key]);
    d.settle(&[key], Ok(Some(p(45))));
    assert_eq!(d.woken(), 2);
}

#[test]
fn a_start_inside_scan_max_keeps_the_tree() {
    let mut st = Store::new("inside-scan-max");
    history(&mut st);
    st.stop();
    let (first, _) = tree_state(&st.fs, &st.dir);
    st.reopen_with(false);
    let rs: Vec<(u64, Option<f64>)> = (0..12u64)
        .map(|k| (4_000 - k * 7, Some(k as f64)))
        .collect();
    st.emit(Intent::Normal, &rs);
    st.stop();
    super::job::STRETCH_MAX_AT_OPEN.set(3);
    st.hand = true;
    st.reopen();
    super::job::STRETCH_MAX_AT_OPEN.set(super::read::STRETCH_MAX);
    st.w.reader().unwrap();
    assert!(hand_until(&st, 10_000, |r| r.checkpoint > first.checkpoint));
    let root = newest_root(&st.fs, &st.dir);
    assert_eq!(root.floor, first.floor, "the tree was kept, not discarded");
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    super::tests::assert_t1(&st.params(), st.id.0, &st.current, &vis);
    assert_eq!(root.floor, first.floor);
}

#[test]
fn a_start_scan_that_meets_a_released_segment_discards_the_tree() {
    let mut st = Store::new("released-at-scan");
    history(&mut st);
    st.stop();
    let (first, _) = tree_state(&st.fs, &st.dir);
    st.reopen_with(false);
    st.emit(Intent::Normal, &[(4_000, Some(1.0))]);
    st.stop();
    st.hand = true;
    RELEASED_AT_SCAN.set(true);
    st.reopen();
    RELEASED_AT_SCAN.set(false);
    let j = st.w.tree.clone().unwrap();
    assert!(j.started(), "the start succeeded, not retried");
    assert_eq!(j.behind(), None);
    st.w.reader().unwrap();
    assert!(
        hand_until(&st, 10_000, |r| r.floor > first.floor),
        "the tree was discarded and a new one begun"
    );
}

#[test]
fn a_storm_job_that_does_not_fit_above_the_critical_mark_is_refused_whole() {
    let (mut st, k, _) = checkpointed("refused-whole", 1 << 20);
    let rs: Vec<(u64, Option<f64>)> = (1..=40u64)
        .map(|d| (d * 900 + 60, Some(d as f64)))
        .collect();
    st.emit(Intent::Normal, &rs);
    st.read_now();
    let critical = crate::config::Limits::default().disk_critical;
    // 40 quarter-hours at 88 B: 3,520 B, so 2 KiB above the mark refuses the job.
    let before = newest_root(&st.fs, &st.dir);
    st.fs.set_free_space(critical + 2048);
    let j = st.w.tree.clone().unwrap();
    assert!(!hand_until(&st, 2 * 960, |r| r.checkpoint > k));
    let behind = j.behind().expect("reported");
    assert!(behind.contains("critical mark"), "{behind}");
    let after = newest_root(&st.fs, &st.dir);
    assert_eq!(
        (before.checkpoint, before.parts),
        (after.checkpoint, after.parts),
        "refused before any write"
    );
    st.fs.set_free_space(critical + (1 << 30));
    assert!(
        hand_until(&st, 2 * 960, |r| r.checkpoint > k),
        "the set was kept and the job lands once it fits"
    );
    st.stop();
    let (_, vis) = tree_state(&st.fs, &st.dir);
    super::tests::assert_t1(&st.params(), st.id.0, &st.current, &vis);
}

#[test]
fn a_start_scan_piece_that_meets_a_released_segment_discards_the_tree() {
    let mut st = Store::new("released-at-piece");
    history(&mut st);
    st.stop();
    let (first, _) = tree_state(&st.fs, &st.dir);
    st.reopen_with(false);
    st.emit(Intent::Normal, &[(4_000, Some(1.0))]);
    st.stop();
    st.hand = true;
    RELEASED_AT_PIECE.set(true);
    st.reopen();
    RELEASED_AT_PIECE.set(false);
    let j = st.w.tree.clone().unwrap();
    assert!(j.started(), "discarded, not dropped for a retry");
    assert_eq!(j.behind(), None);
    st.w.reader().unwrap();
    assert!(
        hand_until(&st, 10_000, |r| r.floor > first.floor),
        "the tree was discarded and a new one begun"
    );
}

#[test]
fn a_refused_checkpoint_past_half_the_stretch_is_retried_no_sooner_than_a_minute() {
    let (mut st, k, _) = checkpointed("refused-retry", 8);
    let rs: Vec<(u64, Option<f64>)> = (1..=40u64)
        .map(|d| (d * 900 + 60, Some(d as f64)))
        .collect();
    st.emit(Intent::Normal, &rs);
    st.read_now();
    assert!(
        st.synced().sequence > k.sequence + 4,
        "past half the stretch"
    );
    let critical = crate::config::Limits::default().disk_critical;
    st.fs.set_free_space(critical + 2048);
    let j = st.w.tree.clone().unwrap();
    let mut steps = 0;
    while j.behind().is_none() {
        j.step(st.synced(), later(Duration::from_secs(1)), false);
        steps += 1;
        assert!(steps < 2 * 960, "refused");
    }
    st.fs.set_free_space(critical + (1 << 30));
    let mut waited = 0;
    while newest_root(&st.fs, &st.dir).checkpoint == k {
        j.step(st.synced(), later(Duration::from_secs(1)), false);
        waited += 1;
        assert!(waited < 2 * 960, "lands once it fits");
    }
    assert!(waited >= 59, "retried after {waited} s");
}

/// Tells the job of segments sealed at `ends` above `k`.
fn seal_at(st: &Store, k: LogPos, ends: impl IntoIterator<Item = u64>) {
    let j = st.w.tree.clone().unwrap();
    for i in ends {
        j.sealed(LogPos {
            sequence: k.sequence + i,
            ..k
        });
    }
}

fn some_readings(st: &mut Store, n: u64) {
    let rs: Vec<(u64, Option<f64>)> = (0..n).map(|i| (20 + i, Some(i as f64))).collect();
    st.emit(Intent::Normal, &rs);
    st.read_now();
}

#[test]
fn a_checkpoint_is_due_at_32_segments_sealed_above_k_and_not_at_31() {
    let (mut st, k, _) = checkpointed("due-by-segments", 1 << 20);
    some_readings(&mut st, 40);
    // One that ends at K holds nothing above it.
    seal_at(&st, k, 0..32);
    assert!(!hand_until(&st, 300, |r| r.checkpoint > k), "31 above K");
    seal_at(&st, k, [32]);
    assert!(hand_until(&st, 30, |r| r.checkpoint > k), "32 above K");
    let k = newest_root(&st.fs, &st.dir).checkpoint;
    some_readings(&mut st, 40);
    assert!(
        !hand_until(&st, 300, |r| r.checkpoint > k),
        "the seals below the new K do not count"
    );
    seal_at(&st, k, 1..=31);
    assert!(!hand_until(&st, 60, |r| r.checkpoint > k), "31 again");
}

#[test]
fn a_checkpoint_due_by_segments_comes_no_sooner_than_a_minute_after_the_last() {
    let (mut st, k, at) = checkpointed("due-by-segments-pace", 1 << 20);
    some_readings(&mut st, 40);
    // Handed over out of order, as a restarted seal is.
    seal_at(&st, k, (1..=32).rev());
    let j = st.w.tree.clone().unwrap();
    let mut now = at;
    while now < at + Duration::from_secs(55) {
        now = later(Duration::from_secs(5));
        j.step(st.synced(), now, false);
        assert_eq!(newest_root(&st.fs, &st.dir).checkpoint, k);
    }
    assert!(hand_until(&st, 30, |r| r.checkpoint > k));
}

#[test]
fn seals_of_another_generation_make_no_checkpoint_due() {
    let (mut st, k, _) = checkpointed("due-by-segments-generation", 1 << 20);
    some_readings(&mut st, 4);
    let next = LogPos {
        generation: k.generation + 1,
        ..k
    };
    seal_at(&st, next, 1..=32);
    assert!(!hand_until(&st, 300, |r| r.checkpoint > k));
}

#[test]
fn a_refused_checkpoint_with_32_segments_sealed_above_k_is_retried_no_sooner_than_a_minute() {
    let (mut st, k, _) = checkpointed("refused-retry-segments", 1 << 20);
    let rs: Vec<(u64, Option<f64>)> = (1..=40u64)
        .map(|d| (d * 900 + 60, Some(d as f64)))
        .collect();
    st.emit(Intent::Normal, &rs);
    st.read_now();
    seal_at(&st, k, 1..=32);
    let critical = crate::config::Limits::default().disk_critical;
    st.fs.set_free_space(critical + 2048);
    let j = st.w.tree.clone().unwrap();
    let mut steps = 0;
    while j.behind().is_none() {
        j.step(st.synced(), later(Duration::from_secs(1)), false);
        steps += 1;
        assert!(steps <= 120, "refused once a minute has passed");
    }
    st.fs.set_free_space(critical + (1 << 30));
    let mut waited = 0;
    while newest_root(&st.fs, &st.dir).checkpoint == k {
        j.step(st.synced(), later(Duration::from_secs(1)), false);
        waited += 1;
        assert!(waited < 120, "lands once it fits");
    }
    assert!(waited >= 59, "retried after {waited} s");
}
