//! The rows of the matrix a store with no backup reaches with no damage to a sealed segment.

use super::base::{LOWER, ONE, TWO, UPPER};
use super::*;

#[test]
fn the_twin_and_the_store_agree_before_any_fault() {
    for base in [Base::Kept, Base::Released] {
        let mut p = Pair::new(base, quiet());
        let seen = p.seen();
        assert_eq!((seen.level, seen.reasons.len()), (Level::Ok, 0));
        assert!(seen.losses.is_empty() && seen.corruptions.is_empty());
        p.tail(&["TAIL-ONE", "TAIL-TWO"]);
        p.repair_turn();
        p.tick();
        p.advance(40 * DAY);
        p.restart_after(quiet(), |p| p.pass(DAY));
        for role in [ONE, TWO, LOWER, UPPER] {
            let f = p.file(role);
            p.tasks.check(f.file_id);
            p.tasks.job_turn();
            p.compare();
        }
    }
}

#[test]
#[should_panic(expected = "no rule for")]
fn the_projection_refuses_a_reason_it_does_not_know() {
    let p = Pair::new(Base::Released, quiet());
    let reasons = vec![Reason::SealBlocked { file_id: 6 }];
    projected(&Health::Degraded { reasons }, &p.twin);
}

#[test]
fn row_3_a_file_with_no_source_is_degraded_then_recorded_lost_and_closes_at_the_wait() {
    let mut p = Pair::new(Base::Released, quiet());
    p.damage(ONE);
    p.check(ONE);
    assert_eq!(p.seen().reasons, BTreeSet::from([Raised::Damaged(ONE)]));
    assert!(p.w.losses().is_empty());
    p.record_lost(ONE);
    let until = Timestamp(p.clock.wall().0 + DAY.as_nanos() as i64);
    assert_eq!(p.state(), LossState::AwaitingResend { until });
    p.advance(DAY - TICK);
    p.repair_turn();
    p.tick();
    assert_eq!(p.state(), LossState::AwaitingResend { until });
    p.advance(TICK);
    p.repair_turn();
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
    assert!(matches!(p.w.health(), Health::Ok));
    assert_eq!(p.alerting(), 1);
    p.acknowledge_corruptions(ONE);
    assert_eq!(p.alerting(), 0);
}

#[test]
fn row_4_repair_done_closes_the_loss_at_the_call() {
    let mut p = Pair::new(Base::Released, quiet());
    let lost = p.lose(TWO);
    p.advance(DAY / 2);
    p.repair_done(lost);
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
    assert!(p.w.resend_requests().is_empty());
    assert_eq!(p.alerting(), 1);
    p.repair_turn();
    p.restart_after(quiet(), |_| ());
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
}

#[test]
fn row_5_manual_awaits_the_operator_after_the_wait_and_closes_seen() {
    let manual = quiet().acknowledge(RepairAcknowledge::Manual);
    let mut p = Pair::new(Base::Released, manual);
    let lost = p.lose(ONE);
    p.advance(DAY - TICK);
    p.repair_turn();
    assert!(matches!(p.state(), LossState::AwaitingResend { .. }));
    p.advance(TICK);
    p.repair_turn();
    p.tick();
    assert_eq!(p.state(), LossState::AwaitingOperator);
    p.restart_after(manual, |p| p.pass(DAY));
    assert_eq!(p.state(), LossState::AwaitingOperator);
    p.acknowledge_losses(&[lost]);
    assert_eq!(p.state(), LossState::Closed(Closed::Operator));
    assert_eq!(p.alerting(), 0);
}

#[test]
fn row_6_with_no_wait_the_loss_closes_at_the_first_step() {
    let mut p = Pair::new(Base::Released, quiet().resend_wait(Duration::ZERO));
    p.lose(ONE);
    p.repair_turn();
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
    assert_eq!(p.alerting(), 1);
}
