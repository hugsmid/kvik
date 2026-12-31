//! The repair driver through a live store (repair-85c 2.4, I-7, I-8, I-10, I-11, I-18; invariant 26).

use std::sync::Barrier;

use super::*;
use crate::config::RepairAcknowledge;
use crate::durable::repair::driver;
use crate::health::{Closed, LossState};

const DAY: Duration = Duration::from_secs(24 * 3600);

fn rig_clock(name: &str, repair: RepairConfig) -> (Rig, ManualClock) {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let dir = PathBuf::from(format!("durable-unit/driver/{name}"));
    let fs = MemFs::new();
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(fs.clone());
    let config = StoreConfig::new(&dir, "Etc/UTC")
        .create_if_missing(true)
        .env(env)
        .log(LogConfig::default())
        .repair(repair);
    (Rig { fs, dir, config }, clock)
}

fn state(w: &Writer) -> Option<LossState> {
    data_lost(w)[0].state
}

fn closings(w: &Writer) -> usize {
    let m = w.manifest.as_ref().unwrap().slot.clone().unwrap();
    let d = m.wait().unwrap();
    d.appender().catalogue().closings().count()
}

fn has_data_lost(w: &Writer) -> bool {
    match w.health() {
        crate::health::Health::Degraded { reasons } => reasons
            .iter()
            .any(|r| matches!(r, crate::health::Reason::DataLost(_))),
        _ => false,
    }
}

fn fault(w: &Writer) {
    *crate::durable::lock(&w.own_fault) = Some(kvik_log::writer::Fault {
        op: kvik_log::writer::FaultOp::Sync,
        path: "x".into(),
        kind: std::io::ErrorKind::Other,
        message: "x".into(),
    });
}

fn guarded(w: &Writer) -> Arc<crate::durable::backup::Gauge> {
    let flag = w.backup.gauge.clone();
    flag.attached
        .store(true, std::sync::atomic::Ordering::SeqCst);
    flag
}

#[test]
fn no_closing_record_before_the_wait() {
    let (r, clock) = rig_clock("before", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    clock.advance(DAY - Duration::from_secs(1));
    assert_eq!(w.drive_repair(), 0);
    assert!(matches!(state(&w), Some(LossState::AwaitingResend { .. })));
    assert_eq!(closings(&w), 0);
    w.shutdown().unwrap();
}

#[test]
fn health_returns_to_ok_when_the_wait_passes() {
    let (r, clock) = rig_clock("passes", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    assert!(has_data_lost(&w));
    clock.advance(DAY);
    w.tick();
    assert_eq!(state(&w), Some(LossState::Closed(Closed::ResendEnded)));
    assert!(!has_data_lost(&w));
    assert!(data_lost(&w)[0].acknowledged);
    w.shutdown().unwrap();
}

#[test]
fn a_closed_loss_is_not_closed_twice() {
    let (r, clock) = rig_clock("twice", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    clock.advance(DAY);
    assert_eq!(w.drive_repair(), 1);
    assert_eq!(w.drive_repair(), 0);
    let w = reopen(&r, w);
    assert_eq!(w.drive_repair(), 0);
    assert_eq!(closings(&w), 1);
    w.shutdown().unwrap();
}

#[test]
fn a_start_after_the_wait_closes_the_loss() {
    let (r, clock) = rig_clock("start", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    w.shutdown().unwrap();
    drop(w);
    clock.advance(2 * DAY);
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(state(&w), Some(LossState::Closed(Closed::ResendEnded)));
    w.shutdown().unwrap();
}

#[test]
fn manual_writes_no_closing_record() {
    let repair = RepairConfig::default().acknowledge(RepairAcknowledge::Manual);
    let (r, clock) = rig_clock("manual", repair);
    let (w, id) = recorded_loss(&r);
    clock.advance(2 * DAY);
    assert_eq!(w.drive_repair(), 0);
    w.repair_done(id).unwrap();
    assert_eq!(state(&w), Some(LossState::AwaitingOperator));
    assert_eq!(closings(&w), 0);
    w.acknowledge_losses(&[id]).unwrap();
    assert_eq!(state(&w), Some(LossState::Closed(Closed::Operator)));
    w.shutdown().unwrap();
}

#[test]
fn the_alert_outlives_the_closing_record() {
    let (r, clock) = rig_clock("alert", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    let before = w.attention();
    assert!(!before.is_empty());
    clock.advance(DAY);
    assert_eq!(w.drive_repair(), 1);
    assert_eq!(w.attention(), before);
    let m = w.manifest.as_ref().unwrap().slot.clone().unwrap();
    let d = m.wait().unwrap();
    let c: Vec<_> = d.appender().catalogue().closings().collect();
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].1.outcome, kvik_files::record::OUTCOME_RESEND_ENDED);
}

#[test]
fn repair_done_closes_the_loss_before_it_returns() {
    let (r, _) = rig_clock("done", RepairConfig::default());
    let (w, id) = recorded_loss(&r);
    w.repair_done(Position::new(9, 9)).unwrap();
    assert!(matches!(state(&w), Some(LossState::AwaitingResend { .. })));
    w.repair_done(id).unwrap();
    assert_eq!(state(&w), Some(LossState::Closed(Closed::ResendEnded)));
    w.repair_done(id).unwrap();
    assert_eq!(closings(&w), 1);
    assert!(!w.driver.noted(id), "a closed loss takes no note");
    w.shutdown().unwrap();
}

/// As a store wrote them before a file took the identity of the loss it meets (Q-13109).
#[test]
fn a_loss_under_two_identities_gets_a_closing_record_for_each() {
    let (r, clock) = rig_clock("absorbed", RepairConfig::default());
    let (w, id) = recorded_loss(&r);
    let below = id.sequence - 1;
    super::alerts::append(&w, log_lost(below, below, id.sequence));
    let losses = data_lost(&w);
    assert_eq!((losses.len(), &losses[0].absorbed[..]), (1, &[id][..]));
    clock.advance(DAY);
    assert_eq!(w.drive_repair(), 2);
    let m = w.manifest.as_ref().unwrap().slot.clone().unwrap();
    let d = m.wait().unwrap();
    let closed: Vec<_> = d.appender().catalogue().closings().map(|c| c.0).collect();
    assert_eq!(closed, [(id.generation, below), record_position(id)]);
    drop(d);
    w.shutdown().unwrap();
}

#[test]
fn a_stream_opened_after_a_restart_gets_the_open_request() {
    let (r, clock) = rig_clock("stream", RepairConfig::default());
    let (w, id) = recorded_loss(&r);
    let first = driver::requests(&w.losses(), w.env.clock.wall().0, &w.driver);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].identity, id);
    let w = reopen(&r, w);
    let again = w.resend_requests();
    assert_eq!(again, first);
    clock.advance(DAY);
    assert!(w.resend_requests().is_empty());
    w.shutdown().unwrap();
}

#[test]
fn the_wait_does_not_close_a_loss_whose_copy_may_still_answer() {
    let (r, clock) = rig_clock("guard-wait", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    guarded(&w);
    assert_eq!(w.resend_requests().len(), 1);
    clock.advance(DAY);
    assert_eq!(w.drive_repair(), 0);
    assert_eq!(state(&w), Some(LossState::AwaitingOperator));
    assert!(has_data_lost(&w));
    w.shutdown().unwrap();
}

#[test]
fn repair_done_does_not_close_a_loss_whose_copy_may_still_answer() {
    let (r, _) = rig_clock("guard-done", RepairConfig::default());
    let (w, id) = recorded_loss(&r);
    guarded(&w);
    w.repair_done(id).unwrap();
    assert_eq!(state(&w), Some(LossState::AwaitingOperator));
    assert_eq!(closings(&w), 0);
    w.shutdown().unwrap();
}

#[test]
fn a_guarded_loss_closes_once_its_copy_is_judged_lost() {
    let (r, clock) = rig_clock("guard-lost", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    let flag = guarded(&w);
    clock.advance(DAY);
    assert_eq!(w.drive_repair(), 0);
    flag.attached
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(w.drive_repair(), 1);
    assert_eq!(state(&w), Some(LossState::Closed(Closed::ResendEnded)));
    w.shutdown().unwrap();
}

#[test]
fn the_operator_closes_a_guarded_loss() {
    let (r, clock) = rig_clock("guard-operator", RepairConfig::default());
    let (w, id) = recorded_loss(&r);
    guarded(&w);
    clock.advance(DAY);
    w.acknowledge_losses(&[id]).unwrap();
    assert_eq!(state(&w), Some(LossState::Closed(Closed::Operator)));
    w.shutdown().unwrap();
}

#[test]
fn a_closing_record_above_the_synced_mark_is_refused() {
    let (r, _) = rig_clock("mark", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    let l = data_lost(&w).remove(0);
    let m = w.manifest.as_ref().unwrap().slot.clone().unwrap();
    let mut d = m.wait().unwrap();
    d.set_synced(Box::new(|| (0, 0)));
    let r = driver::close(&mut d, &l, driver::RESEND_ENDED, 0, |_| false);
    assert!(
        matches!(
            r,
            Err(crate::durable::manifest::DriveError::AboveMark { .. })
        ),
        "{r:?}"
    );
    assert_eq!(d.appender().catalogue().closings().count(), 0);
}

#[test]
fn a_read_only_store_writes_no_closing_record_at_the_step() {
    let (r, clock) = rig_clock("ro-step", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    fault(&w);
    clock.advance(DAY);
    assert_eq!(w.drive_repair(), 0);
    assert_eq!(closings(&w), 0);
}

#[test]
fn repair_done_is_refused_while_read_only() {
    let (r, _) = rig_clock("ro-done", RepairConfig::default());
    let (w, id) = recorded_loss(&r);
    fault(&w);
    assert!(w.repair_done(id).is_err());
    assert_eq!(closings(&w), 0);
}

#[test]
fn repair_done_closes_a_loss_whose_wait_passed_before_any_step() {
    let (r, clock) = rig_clock("done-late", RepairConfig::default());
    let (w, id) = recorded_loss(&r);
    clock.advance(DAY);
    w.repair_done(id).unwrap();
    assert_eq!(state(&w), Some(LossState::Closed(Closed::ResendEnded)));
    w.shutdown().unwrap();
}

#[test]
fn repair_done_returns_the_error_when_its_closing_record_is_refused() {
    let (r, _) = rig_clock("done-refused", RepairConfig::default());
    let (w, id) = recorded_loss(&r);
    {
        let m = w.manifest.as_ref().unwrap().slot.clone().unwrap();
        m.wait().unwrap().set_synced(Box::new(|| (0, 0)));
    }
    assert!(w.repair_done(id).is_err());
    assert_eq!(closings(&w), 0);
    assert!(w.resend_requests().is_empty());
}

#[test]
fn a_request_is_withdrawn_once_repair_done_ends_a_guarded_stage() {
    let (r, _) = rig_clock("guard-withdrawn", RepairConfig::default());
    let (w, id) = recorded_loss(&r);
    guarded(&w);
    assert_eq!(w.resend_requests().len(), 1);
    w.repair_done(id).unwrap();
    assert!(w.resend_requests().is_empty());
    w.shutdown().unwrap();
}

#[test]
fn a_zero_resend_wait_closes_at_the_first_step() {
    let (mut r, _) = rig_clock("zero", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    w.shutdown().unwrap();
    drop(w);
    r.config = r
        .config
        .repair(RepairConfig::default().resend_wait(Duration::ZERO));
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(state(&w), Some(LossState::Closed(Closed::ResendEnded)));
    assert_eq!(closings(&w), 1);
    w.shutdown().unwrap();
}

#[test]
fn acknowledging_after_the_driver_closed_writes_no_second_closing() {
    let (r, clock) = rig_clock("ack-after", RepairConfig::default());
    let (w, id) = recorded_loss(&r);
    clock.advance(DAY);
    assert_eq!(w.drive_repair(), 1);
    w.acknowledge_losses(&[id]).unwrap();
    assert_eq!(closings(&w), 1);
    w.shutdown().unwrap();
}

/// The operator's call beside the maintenance steps, each of which reads the losses before it takes the manifest.
#[test]
fn closers_that_race_write_one_closing_record() {
    for round in 0..40 {
        let (r, clock) = rig_clock(&format!("race-{round}"), RepairConfig::default());
        let (w, id) = recorded_loss(&r);
        let start = Barrier::new(6);
        std::thread::scope(|s| {
            for k in 0..5 {
                let (w, start) = (&w, &start);
                s.spawn(move || {
                    start.wait();
                    for _ in 0..4 {
                        if k == 0 {
                            let _ = w.repair_done(id);
                        } else {
                            w.drive_repair();
                        }
                    }
                });
            }
            start.wait();
            clock.advance(DAY);
        });
        w.drive_repair();
        assert_eq!(closings(&w), 1, "round {round}");
        assert!(!has_data_lost(&w));
        w.shutdown().unwrap();
    }
}

#[test]
fn a_restart_under_manual_after_repair_done_awaits_resend_again() {
    let repair = RepairConfig::default().acknowledge(RepairAcknowledge::Manual);
    let (r, _) = rig_clock("manual-restart", repair);
    let (w, id) = recorded_loss(&r);
    w.repair_done(id).unwrap();
    assert_eq!(state(&w), Some(LossState::AwaitingOperator));
    let w = reopen(&r, w);
    assert!(matches!(state(&w), Some(LossState::AwaitingResend { .. })));
    w.shutdown().unwrap();
}

#[test]
fn repair_done_s_note_ends_with_the_closing_record() {
    let (r, _) = rig_clock("note", RepairConfig::default());
    let (w, id) = recorded_loss(&r);
    let l = data_lost(&w).remove(0);
    w.repair_done(id).unwrap();
    assert!(!w.driver.held(&l).1);
    w.shutdown().unwrap();
}

#[test]
fn repair_done_that_meets_another_closing_leaves_no_note() {
    let (r, clock) = rig_clock("note-closed", RepairConfig::default());
    let (w, id) = recorded_loss(&r);
    let other = w.clone();
    when_losses_read(move || {
        clock.advance(DAY);
        assert_eq!(other.drive_repair(), 1);
    });
    w.repair_done(id).unwrap();
    assert!(!w.driver.noted(id));
    assert_eq!(closings(&w), 1);
    w.shutdown().unwrap();
}

#[test]
fn a_loss_with_no_file_is_never_guarded() {
    let (r, _) = rig_clock("no-file", RepairConfig::default());
    let (w, _) = recorded_loss(&r);
    guarded(&w);
    let mut l = data_lost(&w).remove(0);
    assert!(w.driver.held(&l).0);
    l.file_id = None;
    assert!(!w.driver.held(&l).0);
    w.shutdown().unwrap();
}

/// Appends `body` through the store's manifest slot.
fn append(w: &Writer, body: Body) {
    let m = w.manifest.as_ref().unwrap().slot.clone().unwrap();
    let at = w.env.clock.wall().0;
    m.wait().unwrap().append(body, at).unwrap();
}

/// Runs `f` in the next step, between its read of the losses and its append.
fn when_losses_read(f: impl FnOnce() + 'static) {
    crate::durable::loss::reports::LOSSES_READ.set(Some(Box::new(f)));
}

/// How many closing records name each identity.
fn closed(w: &Writer) -> Vec<(u64, usize)> {
    let m = w.manifest.as_ref().unwrap().slot.clone().unwrap();
    let d = m.wait().unwrap();
    driver::closed(d.appender().catalogue())
        .into_iter()
        .map(|(p, n)| (p.sequence, n))
        .collect()
}

#[test]
fn the_step_writes_nothing_for_a_loss_acknowledged_after_it_read_the_losses() {
    let (r, clock) = rig_clock("ack-between", RepairConfig::default());
    let (w, id) = recorded_loss(&r);
    clock.advance(DAY);
    let other = w.clone();
    when_losses_read(move || other.acknowledge_losses(&[id]).unwrap());
    assert_eq!(w.drive_repair(), 0);
    assert_eq!(closings(&w), 1);
    assert_eq!(state(&w), Some(LossState::Closed(Closed::Operator)));
    w.shutdown().unwrap();
}

/// A recorded loss under the identity below `id`, which it absorbs.
fn absorbing(w: &Writer, id: Position) -> (u64, u64) {
    let (a, b) = (id.sequence - 1, id.sequence);
    append(w, log_lost(a, a, b));
    let l = data_lost(w).remove(0);
    assert_eq!((l.identity.sequence, &l.absorbed[..]), (a, &[id][..]));
    (a, b)
}

#[test]
fn the_step_finishes_a_part_written_absorbing_loss_without_a_second_record() {
    for between in [false, true] {
        let (r, clock) = rig_clock(&format!("part-{between}"), RepairConfig::default());
        let (w, id) = recorded_loss(&r);
        let (a, b) = absorbing(&w, id);
        clock.advance(DAY);
        let other = w.clone();
        let part = move || append(&other, acked(a, b));
        if between {
            when_losses_read(part);
        } else {
            part();
            assert!(matches!(state(&w), Some(LossState::AwaitingResend { .. })));
        }
        assert_eq!(w.drive_repair(), 1, "between {between}");
        assert_eq!(closed(&w), [(a, 1), (b, 1)], "between {between}");
        assert!(data_lost(&w)[0].acknowledged);
        w.shutdown().unwrap();
    }
}

/// A later lost range can void outcome 1, so the step does not leave its identity out.
#[test]
fn a_closing_record_stands_for_its_identity_unless_it_says_restored() {
    use kvik_files::record::{OUTCOME_RESEND_ENDED, OUTCOME_RESTORED};
    for (outcome, stands) in [(OUTCOME_RESEND_ENDED, true), (OUTCOME_RESTORED, false)] {
        let (r, _) = rig_clock(&format!("standing-{outcome}"), RepairConfig::default());
        let (w, id) = recorded_loss(&r);
        let l = data_lost(&w).remove(0);
        let at = |p: Position| (p.generation, p.sequence);
        append(
            &w,
            Body::Acknowledgement(Acknowledgement {
                losses: vec![AckedLoss {
                    identity: at(id),
                    first: at(l.first.unwrap()),
                    last: at(l.last.unwrap()),
                }],
                outcome: Some(outcome),
                restored: (outcome == OUTCOME_RESTORED).then_some(1),
                ..Default::default()
            }),
        );
        assert!(acknowledged(&w));
        let m = w.manifest.as_ref().unwrap().slot.clone().unwrap();
        let got = driver::standing(m.wait().unwrap().appender().catalogue(), &l);
        assert_eq!(got.contains(&id), stands, "outcome {outcome}");
        w.shutdown().unwrap();
    }
}

fn manual(name: &str) -> (Rig, ManualClock) {
    let repair = RepairConfig::default().acknowledge(RepairAcknowledge::Manual);
    rig_clock(name, repair)
}

#[test]
fn an_operators_close_ends_repair_dones_note() {
    let (r, _) = manual("ack-note");
    let (w, id) = recorded_loss(&r);
    w.repair_done(id).unwrap();
    assert!(w.resend_requests().is_empty());
    w.acknowledge_losses(&[id]).unwrap();
    assert_eq!(state(&w), Some(LossState::Closed(Closed::Operator)));
    append(&w, log_lost(id.sequence, id.sequence - 1, id.sequence));
    let again = w.resend_requests();
    assert_eq!(again.len(), 1, "lost again under the same identity");
    assert_eq!(again[0].identity, id);
    w.shutdown().unwrap();
}

#[test]
fn an_operators_close_ends_the_note_of_absorbed_identities() {
    let (r, _) = manual("ack-note-absorbed");
    let (w, id) = recorded_loss(&r);
    let l = data_lost(&w).remove(0);
    w.repair_done(id).unwrap();
    let (a, _) = absorbing(&w, id);
    w.acknowledge_losses(&[Position::new(0, a)]).unwrap();
    assert!(!w.driver.held(&l).1);
    w.shutdown().unwrap();
}

#[test]
fn a_refused_acknowledgement_keeps_the_note() {
    let (r, _) = manual("ack-refused");
    let (w, id) = recorded_loss(&r);
    w.repair_done(id).unwrap();
    r.fs.fail_syncs(true);
    assert!(w.acknowledge_losses(&[id]).is_err());
    assert_eq!(state(&w), Some(LossState::AwaitingOperator));
    assert!(w.resend_requests().is_empty());
}
