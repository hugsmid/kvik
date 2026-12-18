//! The repair driver through a live store (repair-85c 2.4, I-7, I-8, I-10, I-11, I-18; invariant 26).

use super::*;
use crate::config::RepairAcknowledge;
use crate::durable::repair::driver::{self, CopyAnswer, CopyOracle};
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
    format!("{:?}", w.health()).contains("DataLost")
}

#[derive(Debug)]
struct MayCome(Arc<std::sync::atomic::AtomicBool>);

impl CopyOracle for MayCome {
    fn answer(&self, _: &LossReport) -> CopyAnswer {
        if self.0.load(std::sync::atomic::Ordering::SeqCst) {
            CopyAnswer::MayCome
        } else {
            CopyAnswer::NoCopy
        }
    }
}

fn guarded(w: &Writer) -> Arc<std::sync::atomic::AtomicBool> {
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
    w.driver.set_oracle(Box::new(MayCome(flag.clone())));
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
    flag.store(false, std::sync::atomic::Ordering::SeqCst);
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
    let r = driver::close(&mut d, &l, driver::RESEND_ENDED, 0);
    assert!(
        matches!(
            r,
            Err(crate::durable::manifest::DriveError::AboveMark { .. })
        ),
        "{r:?}"
    );
    assert_eq!(d.appender().catalogue().closings().count(), 0);
}
