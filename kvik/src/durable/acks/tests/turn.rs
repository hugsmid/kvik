//! The repair turn of the maintenance thread (Q-12045): when it steps, and what it never does.

use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Instant;

use kvik_log::writer::share::{Background, Next};

use super::alerts::{DAY, append, fault, on_clock};
use super::*;
use crate::config::{CompactionConfig, RepairAcknowledge};
use crate::durable::lock;
use crate::durable::pause::{Gate, Point};
use crate::durable::repair::turn::{REPAIR_TURN, ReportsCell, Turn, WAIT, WAIT_MAX};
use crate::durable::scrub::SlotSource;
use crate::health::{Closed, LossState};

const DUE: Next = Next::Device(0);
const TICK: Duration = Duration::from_nanos(1);

/// Stores opened on this thread get the turn while it lives.
struct Live;

impl Live {
    fn on() -> Self {
        REPAIR_TURN.set(true);
        Live
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        REPAIR_TURN.set(false);
    }
}

/// A turn over `w` stepped by the test; the store's own thread has none.
fn turn(w: &Writer) -> Turn {
    let slot = SlotSource::default();
    let s = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    assert!(slot.0.set(s).is_ok());
    let cell: ReportsCell = Arc::new(OnceLock::from(w.reports.clone()));
    Turn::new(slot, cell)
}

/// Steps as the polls do, past the moments in which the store's own maintenance thread holds the manifest.
fn step_until_free(t: &mut Turn) {
    let start = Instant::now();
    loop {
        t.step();
        if !t.met_it_held() {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "never free");
        assert_eq!(t.next(), Next::Idle, "tried at the next poll, not at once");
        assert_eq!(t.next(), DUE);
    }
}

/// Read from the manifest alone, so that nothing but the turn moves the loss watch.
fn closings(w: &Writer) -> usize {
    let m = w.manifest.as_ref().unwrap().slot.clone().unwrap();
    let d = m.wait().unwrap();
    d.appender().catalogue().closings().count()
}

fn until_closed(w: &Writer) {
    let start = Instant::now();
    while closings(w) == 0 {
        assert!(start.elapsed() < Duration::from_secs(20), "never closed");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// `f` on another thread, failing when it takes 10 s.
fn bounded<T: Send>(what: &str, f: impl FnOnce() -> T + Send, release: impl FnOnce()) -> T {
    std::thread::scope(|s| {
        let (tx, rx) = mpsc::channel();
        s.spawn(move || tx.send(f()));
        let got = rx.recv_timeout(Duration::from_secs(10));
        release();
        got.unwrap_or_else(|_| panic!("{what}"))
    })
}

#[test]
fn the_turn_closes_a_loss_when_the_wait_passes_with_no_tick() {
    let _live = Live::on();
    let (r, clock) = on_clock("turn-live", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    clock.advance(DAY);
    until_closed(&w);
    assert_eq!(
        data_lost(&w)[0].state,
        Some(LossState::Closed(Closed::ResendEnded))
    );
    assert_eq!(w.drive_repair(), 0);
    assert_eq!(closings(&w), 1);
    w.shutdown().unwrap();
}

#[test]
fn the_turn_runs_with_compaction_and_the_check_off() {
    let _live = Live::on();
    let (mut r, clock) = on_clock("turn-alone", RepairConfig::default());
    r.config.compaction = CompactionConfig::default().enabled(false);
    r.config.scrub.period = None;
    let (w, _) = recorded_loss(&r);
    assert!(w.job.is_none() && w.scrub.is_none());
    clock.advance(DAY);
    until_closed(&w);
    w.shutdown().unwrap();
}

#[test]
fn the_turn_is_idle_before_the_wait_and_reads_no_log() {
    let (r, clock) = on_clock("turn-idle", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    let mut t = turn(&w);
    clock.advance(DAY - TICK);
    let watch = lock(&w.watch);
    let look = |t: &mut Turn| bounded("the look read the log", || t.next(), || ());
    assert_eq!(look(&mut t), Next::Idle);
    clock.advance(TICK);
    assert_eq!(look(&mut t), DUE);
    drop(watch);
    step_until_free(&mut t);
    assert_eq!(closings(&w), 1);
    assert_eq!(t.next(), Next::Idle, "nothing is due once closed");
    w.shutdown().unwrap();
}

#[test]
fn the_turn_closes_a_loss_whose_repair_done_was_refused_its_record() {
    let (r, _) = on_clock("turn-noted", RepairConfig::default());
    let (w, id) = recorded_loss(&r);
    let mut t = turn(&w);
    assert_eq!(t.next(), Next::Idle);
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    slot.wait().unwrap().set_synced(Box::new(|| (0, 0)));
    w.repair_done(id).unwrap_err();
    assert_eq!(closings(&w), 0);
    slot.wait().unwrap().set_synced(Box::new(|| (0, u64::MAX)));
    assert_eq!(t.next(), DUE, "before the wait");
    step_until_free(&mut t);
    assert_eq!(closings(&w), 1);
    assert_eq!(t.next(), Next::Idle);
    w.shutdown().unwrap();
}

#[test]
fn the_turn_writes_nothing_under_manual() {
    let manual = RepairConfig::default().acknowledge(RepairAcknowledge::Manual);
    let (r, clock) = on_clock("turn-manual", manual);
    let (w, id) = recorded_loss(&r);
    let mut t = turn(&w);
    w.repair_done(id).unwrap();
    assert_eq!(t.next(), Next::Idle);
    clock.advance(2 * DAY);
    assert_eq!(t.next(), Next::Idle);
    step_until_free(&mut t);
    assert_eq!(closings(&w), 0);
    w.shutdown().unwrap();
}

#[test]
fn the_turn_is_idle_once_the_store_is_faulted_closed_or_dropped() {
    let (r, clock) = on_clock("turn-stopped", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    let mut t = turn(&w);
    clock.advance(DAY);
    assert_eq!(t.next(), DUE);
    fault(&w);
    assert_eq!(t.next(), Next::Idle);
    *lock(&w.own_fault) = None;
    assert_eq!(t.next(), DUE);
    w.dropped.store(true, Ordering::SeqCst);
    assert_eq!(t.next(), Next::Idle);
    w.dropped.store(false, Ordering::SeqCst);
    w.shutdown().unwrap();
    assert_eq!(t.next(), Next::Idle);
    step_until_free(&mut t);
}

#[test]
fn the_turn_is_idle_once_the_log_itself_faults() {
    let (r, clock) = on_clock("turn-log-fault", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    let mut t = turn(&w);
    clock.advance(DAY);
    assert_eq!(t.next(), DUE);
    r.fs.fail_syncs(true);
    let reading = Reading::new(SeriesId(1), Timestamp(9), Value::Text("x".into()));
    let _ = w.emit(&[reading], Intent::Normal, true);
    let start = Instant::now();
    while w.reports.log.fault().is_none() {
        assert!(start.elapsed() < Duration::from_secs(10), "no fault");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(lock(&w.own_fault).is_none());
    assert_eq!(t.next(), Next::Idle);
    r.fs.fail_syncs(false);
    let _ = w.shutdown();
}

#[test]
fn a_guarded_loss_backs_the_turn_off() {
    let (r, clock) = on_clock("turn-guarded", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    let attached = &w.backup.gauge.attached;
    attached.store(true, Ordering::SeqCst);
    let mut t = turn(&w);
    clock.advance(DAY);
    let mut wait = WAIT;
    for _ in 0..8 {
        assert_eq!(t.next(), DUE);
        step_until_free(&mut t);
        clock.advance(wait - TICK);
        assert_eq!(t.next(), Next::Idle, "{wait:?}");
        clock.advance(TICK);
        wait = (wait * 2).min(WAIT_MAX);
    }
    assert_eq!(wait, WAIT_MAX);
    assert_eq!(closings(&w), 0);
    attached.store(false, Ordering::SeqCst);
    assert_eq!(t.next(), DUE);
    step_until_free(&mut t);
    assert_eq!(closings(&w), 1);
    w.shutdown().unwrap();
}

#[test]
fn another_due_loss_ends_the_back_off() {
    let (r, clock) = on_clock("turn-second", RepairConfig::default());
    let (w, id) = recorded_loss(&r);
    clock.advance(WAIT / 2);
    append(
        &w,
        log_lost(id.sequence - 1, id.sequence - 1, id.sequence - 1),
    );
    w.backup.gauge.attached.store(true, Ordering::SeqCst);
    let mut t = turn(&w);
    clock.advance(DAY - WAIT / 2);
    assert_eq!(t.next(), DUE);
    step_until_free(&mut t);
    clock.advance(WAIT / 2 - TICK);
    assert_eq!(t.next(), Next::Idle);
    clock.advance(TICK);
    assert_eq!(t.next(), DUE);
    w.shutdown().unwrap();
}

#[test]
fn the_turn_tries_again_while_the_manifest_is_driven() {
    let (r, clock) = on_clock("turn-driven", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    let mut t = turn(&w);
    clock.advance(DAY);
    assert_eq!(t.next(), DUE);
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let held = slot.wait().unwrap();
    bounded("the step waited", || t.step(), || drop(held));
    assert_eq!(closings(&w), 0);
    assert_eq!(t.next(), Next::Idle, "tried at the next poll, not at once");
    assert_eq!(t.next(), DUE);
    step_until_free(&mut t);
    assert_eq!(closings(&w), 1);
    w.shutdown().unwrap();
}

#[test]
fn dropping_the_store_during_a_turn_releases_its_lock() {
    let _live = Live::on();
    let (r, clock) = on_clock("turn-drop", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    let gate = Gate::new(&r.dir, Point::RepairTurn);
    clock.advance(DAY);
    gate.reached();
    let dropped = w.dropped.clone();
    std::thread::scope(|s| {
        s.spawn(move || {
            assert_eq!(Arc::strong_count(&w), 1);
            drop(w);
        });
        let start = Instant::now();
        while !dropped.load(Ordering::SeqCst) {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::yield_now();
        }
        gate.release();
    });
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(closings(&w), 1, "the start closed it");
    w.shutdown().unwrap();
}
