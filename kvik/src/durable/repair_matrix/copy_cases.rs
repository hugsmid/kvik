//! Histories with a backup named for what they show: the counterexamples of [`copy_histories`](super::copy_histories),
//! and the faults its histories keep clear of.

use super::base::{LOWER, ONE, TWO, UPPER};
use super::copy_histories::{Op, restored, run};
use super::histories::{Cover, Op as Fault, World};
use super::seen::{Finding, Name};
use super::*;
use crate::durable::repair::copy::CopyAnswer;
use crate::durable::repair_copy::COPY_WAIT;

/// The third file with a range of its own.
const THREE: usize = 2;

fn agrees(ops: &[Op]) -> Cover {
    let mut cover = Cover::default();
    run(ops, &mut cover);
    cover
}

fn after(ops: &[Op]) -> World {
    let mut w = World::new(Base::Copied);
    for op in ops {
        w.step(*op, &mut Cover::default());
    }
    w
}

#[test]
fn a_file_lost_and_restored_twice_is_one_loss_closed_each_time() {
    let mut w = World::new(Base::Copied);
    let mut cover = Cover::default();
    for held in [Op::SwapHeldOpen, Op::CopySteps] {
        w.step(Op::GiveUp(ONE, true), &mut cover);
        assert_eq!(restored(&w.p), 0);
        w.step(held, &mut cover);
        let one = w.p.w.losses();
        assert_eq!((one.len(), restored(&w.p)), (1, 1), "{one:?}");
    }
    assert_eq!((cover.files_lost, cover.closed_by_turn), (2, 1));
}

#[test]
fn a_restart_forgets_the_judgement_of_a_lost_files_copy_and_asks_again() {
    let mut w = World::new(Base::Copied);
    let mut cover = Cover::default();
    w.step(Op::GiveUp(ONE, true), &mut cover);
    w.step(Op::JudgedLost(ONE, false), &mut cover);
    assert_eq!(cover.judged_lost, 1);
    // The wait runs from the judgement (Q-10377).
    let until = Timestamp(w.p.clock.wall().0 + DAY.as_nanos() as i64);
    assert_eq!(w.p.state(), LossState::AwaitingResend { until });
    w.step(Op::FindObject(ONE), &mut cover);
    w.step(Op::CopySteps, &mut cover);
    assert_eq!(cover.swapped, 0, "out for the run");
    w.step(Op::Fault(Fault::Restart), &mut cover);
    w.step(Op::CopySteps, &mut cover);
    assert_eq!((cover.swapped, restored(&w.p)), (1, 1));
}

#[test]
fn two_files_of_one_run_lost_close_as_restored_only_when_both_are_back() {
    for order in [[UPPER, LOWER], [LOWER, UPPER]] {
        let mut w = World::new(Base::Copied);
        let mut cover = Cover::default();
        for role in order {
            w.step(Op::GiveUp(role, false), &mut cover);
        }
        assert_eq!(cover.files_lost, 2);
        w.step(Op::Away(false), &mut cover);
        w.step(Op::CopyStep, &mut cover);
        w.step(Op::CopyStep, &mut cover);
        assert_eq!((cover.swapped, restored(&w.p)), (1, 0), "{order:?}");
        w.step(Op::SwapHeldOpen, &mut cover);
        assert_eq!((cover.swapped, restored(&w.p)), (2, 1), "{order:?}");
        assert_eq!(cover.closed_by_turn, 1);
    }
}

#[test]
fn a_start_counts_a_damaged_file_once_for_each_recorded_loss_it_meets() {
    agrees(&[
        Op::GiveUp(UPPER, true),
        Op::CopySteps,
        Op::GiveUp(LOWER, false),
        Op::Fault(Fault::Damage(UPPER, false)),
    ]);
}

#[test]
fn a_copy_fetched_before_its_object_was_lost_is_swapped_in() {
    let fetched = [Op::Fault(Fault::Damage(THREE, false)), Op::CopyStep];
    let cover = agrees(&[fetched[0], fetched[1], Op::JudgedLost(THREE, false)]);
    assert_eq!(cover.swapped, 1);
}

#[test]
fn an_object_lost_before_its_copy_was_swapped_in_is_the_checks_to_judge() {
    let mut w = after(&[Op::Fault(Fault::Damage(THREE, false)), Op::CopyStep]);
    let p = &mut w.p;
    p.lose_object(THREE);
    assert!(matches!(p.copy_step(), CopyStep::Swapped { .. }));
    for wait in [Duration::ZERO, MIN * 5] {
        p.advance(wait);
        assert!(p.bucket_check().is_empty());
    }
    p.advance(MIN * 5);
    assert_eq!(p.bucket_check(), [THREE]);
    assert_eq!(p.uploads(), [THREE]);
}

#[test]
fn a_copy_fetched_before_the_check_judged_it_lost_is_not_swapped_in() {
    let cover = agrees(&[
        Op::Fault(Fault::Damage(THREE, false)),
        Op::CopyStep,
        Op::JudgedLost(THREE, true),
        Op::Fault(Fault::FileLost(THREE)),
        Op::SwapHeldOpen,
    ]);
    let got = (cover.judged_lost, cover.files_lost, cover.swapped);
    assert_eq!(got, (1, 1, 0));
}

#[test]
fn an_upload_that_sees_the_object_of_a_damaged_file_ends_its_judgement() {
    let damaged = Op::Fault(Fault::Damage(THREE, false));
    for [a, b] in [
        [damaged, Op::FindObject(THREE)],
        [Op::FindObject(THREE), damaged],
    ] {
        let cover = agrees(&[Op::JudgedLost(THREE, true), a, b, Op::Uploads]);
        assert_eq!((cover.judged_lost, cover.reuploaded), (1, 1));
    }
}

/// The record of a copy waits for its object (Q-10414), until the check has judged it.
#[test]
fn an_object_lost_again_before_its_copys_record_was_uploaded_is_uploaded_once_judged_again() {
    let ops = [
        Op::AnswersAgain(ONE),
        Op::LoseObject(ONE),
        Op::Uploads,
        Op::Fault(Fault::Minutes(3)),
        Op::BucketCheck,
        Op::Fault(Fault::Minutes(3)),
        Op::BucketCheck,
        Op::Uploads,
        Op::Fault(Fault::Minutes(720)),
    ];
    let cover = agrees(&ops);
    let got = |c: &Cover| (c.judged_lost, c.answered_again, c.reuploaded);
    assert_eq!(got(&cover), (1, 1, 0));
    let cover = agrees(&[&ops[..], &[Op::BucketCheck, Op::Uploads]].concat());
    assert_eq!(got(&cover), (2, 1, 1));
}

#[test]
fn a_reader_opened_after_a_restart_does_not_know_a_file_damaged_again() {
    agrees(&[
        Op::GiveUp(UPPER, false),
        Op::GiveUp(LOWER, true),
        Op::CopyStep,
        Op::GiveUp(ONE, false),
        Op::Fault(Fault::Restart),
        Op::GiveUp(LOWER, false),
    ]);
}

#[test]
fn a_repair_done_under_a_silent_bucket_ends_the_wait_once_the_copy_is_judged_lost() {
    let cover = agrees(&[
        Op::GiveUp(ONE, false),
        Op::Fault(Fault::RepairDone),
        Op::JudgedLost(ONE, false),
        Op::Fault(Fault::Turn),
    ]);
    assert_eq!(cover.judged_lost, 1);
    assert!(cover.resend_ended > 0, "{cover:?}");
}

#[test]
fn a_repair_done_ends_with_the_operators_close_of_its_loss() {
    agrees(&[
        Op::GiveUp(LOWER, false),
        Op::Fault(Fault::RepairDone),
        Op::Fault(Fault::AckLosses),
        Op::Fault(Fault::AckCorruptions),
        Op::GiveUp(UPPER, false),
    ]);
}

/// Damages the file of `role` and records it lost on the store alone, after the copy wait of a silent bucket.
fn lost_on_the_store(p: &mut Pair, role: usize) {
    p.away(true);
    p.damage(role);
    p.check(role);
    while p.copy_step() != CopyStep::Idle {}
    p.advance(COPY_WAIT);
    // Under a loss that starts lower the call fails and the file is lost (Q-13109).
    let _ = p.w.record_file_lost(p.call(role));
    let f = p.file(role);
    let live = base::live_files(&p.fs, &p.w.store_id);
    assert!(live.iter().all(|d| d.file_id != f.file_id));
    p.copies.as_ref().unwrap().refresh(&p.w);
}

/// Q-13131 (a), on the store alone.
#[test]
fn a_damaged_file_whose_object_is_gone_stays_owed_and_holds_up_no_upload_behind_it() {
    let mut p = Pair::new(Base::Copied, RepairConfig::default());
    let mut copies = p.copies.take().unwrap();
    let files = [ONE, TWO].map(|r| p.file_ref(r));
    for f in files {
        copies.bucket.lose(&copies.key(f));
    }
    let mut judged = Vec::new();
    for _ in 0..3 {
        p.clock.advance(MIN * 5);
        judged.extend(copies.check(&p.w).0);
    }
    assert_eq!(judged, files);
    p.poke(ONE);
    for _ in 0..3 {
        p.clock.advance(MIN);
        assert_eq!(copies.upload(&p.w), Some(files[0]));
        assert!(copies.bucket.holds(&copies.key(files[1])));
        assert!(!copies.bucket.holds(&copies.key(files[0])));
    }
}

/// Q-13131 (b): the check looks up no file recorded lost, so nothing ends the wait of its copy's record.
#[test]
fn the_record_of_a_copy_whose_file_was_lost_and_object_went_holds_up_every_upload() {
    let mut w = after(&[Op::AnswersAgain(ONE), Op::Absent(ONE)]);
    let p = &mut w.p;
    let file = p.file_ref(ONE);
    for restarted in [false, true] {
        if restarted {
            p.restart_after(RepairConfig::default(), |_| ());
        }
        while !matches!(p.copy_step(), CopyStep::NoCopy { .. }) {
            p.advance(MIN * 5);
        }
        for _ in 0..3 {
            p.advance(DAY);
            assert!(p.bucket_check().is_empty());
            assert_eq!(p.copies.as_mut().unwrap().upload(&p.w), Some(file));
        }
    }
}

/// Q-13133: the store asks after the copy of one file of a loss alone.
#[test]
fn a_loss_closes_while_the_copy_of_its_second_file_may_still_come() {
    let mut w = after(&[
        Op::JudgedLost(LOWER, true),
        Op::Fault(Fault::FileLost(LOWER)),
    ]);
    let p = &mut w.p;
    lost_on_the_store(p, UPPER);
    let LossState::AwaitingResend { until } = p.state() else {
        panic!("{:?}", p.state());
    };
    p.clock.advance(DAY);
    assert!(until <= p.clock.wall());
    p.tasks.repair_turn();
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
    p.copies.as_ref().unwrap().bucket.set_away(false);
    assert!(p.held(UPPER));
    assert_eq!(p.copy_step_on_the_store(), CopyStep::Idle);
}

/// Q-13134: a file lost, back while another of its loss is not, and lost again.
#[test]
fn a_file_lost_again_under_an_open_loss_leaves_its_first_finding_with_none() {
    let w = after(&[
        Op::GiveUp(UPPER, false),
        Op::GiveUp(LOWER, true),
        Op::CopyStep,
        Op::CopyStep,
        Op::GiveUp(LOWER, false),
    ]);
    assert_eq!(w.lost, BTreeSet::from([LOWER, UPPER]));
    let of = |c: &Finding| matches!(c.name, Name::File(LOWER, _));
    let found = w.p.seen().corruptions;
    let found: Vec<_> = found.iter().map(|(c, _)| c).filter(|c| of(c)).collect();
    let [first, last] = found[..] else {
        panic!("{found:?}");
    };
    assert!(first.loss.is_none() && first.repaired);
    assert!(last.loss.is_some() && !last.repaired);
}

/// Q-13134.
#[test]
fn a_file_lost_again_opens_a_loss_the_operator_closed_in_the_store_and_in_the_model() {
    let mut w = after(&[
        Op::GiveUp(UPPER, false),
        Op::GiveUp(LOWER, true),
        Op::CopyStep,
        Op::CopyStep,
        Op::Away(true),
        Op::Fault(Fault::Minutes(3)),
        Op::CopySteps,
        Op::Fault(Fault::AckLosses),
    ]);
    let p = &mut w.p;
    assert_eq!(p.state(), LossState::Closed(Closed::Operator));
    lost_on_the_store(p, LOWER);
    assert!(matches!(p.state(), LossState::AwaitingResend { .. }));
    let file = p.file(LOWER).twin;
    p.twin.model.corrupt_hot(file);
    p.twin.record_file_lost(ModelCall {
        file,
        abandon_sources: false,
    });
    let [l] = &p.twin.model.losses()[..] else {
        panic!("one loss");
    };
    assert_eq!(l.state, Some(ModelState::Copying));
}

/// Q-13135.
#[test]
fn a_loss_whose_finding_was_seen_first_is_gone_once_the_copy_is_back() {
    let mut w = after(&[
        Op::Fault(Fault::Damage(ONE, false)),
        Op::Fault(Fault::AckCorruptions),
    ]);
    let p = &mut w.p;
    p.away(true);
    assert!(matches!(p.copy_step(), CopyStep::Waiting { .. }));
    p.advance(COPY_WAIT);
    p.w.record_file_lost(p.call(ONE)).unwrap();
    assert!(matches!(p.state(), LossState::AwaitingResend { .. }));
    p.copies.as_ref().unwrap().bucket.set_away(false);
    assert!(matches!(
        p.copy_step_on_the_store(),
        CopyStep::Fetched { .. }
    ));
    assert!(matches!(
        p.copy_step_on_the_store(),
        CopyStep::Swapped { .. }
    ));
    p.tasks.repair_turn();
    p.w.tick();
    assert_eq!(p.w.losses(), []);
}

/// Q-13121: no backup is attached to the start, which has the manifest alone to know of one.
#[test]
fn a_store_with_a_backup_that_starts_read_only_still_expects_a_copy() {
    let mut p = World::new(Base::Copied).p;
    p.bucket = None;
    p.start_read_only();
    let answer = p.w.driver.copy_answer(p.file_ref(THREE));
    assert_eq!(answer, CopyAnswer::MayCome);
}
