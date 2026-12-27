//! Loss states from the manifest's records (repair-85c 2.3, A-8, I-6, I-12; Q-10425).

use std::time::Duration;

use kvik_files::record::{OUTCOME_RESEND_ENDED, OUTCOME_RESTORED};

use super::*;
use crate::config::RepairAcknowledge;
use crate::health::{Closed, LossState};

const HOUR: i64 = 3_600_000_000_000;

fn closing(identity: u64, first: u64, last: u64, outcome: u8, restored: Option<u64>) -> Body {
    Body::Acknowledgement(Acknowledgement {
        losses: vec![AckedLoss {
            identity: (0, identity),
            first: (0, first),
            last: (0, last),
        }],
        outcome: Some(outcome),
        restored,
        ..Default::default()
    })
}

fn ranged(identity: u64, first: u64, last: u64) -> LossReport {
    LossReport {
        first: Some(Position::new(0, first)),
        last: Some(Position::new(0, last)),
        ..report(Position::new(0, identity))
    }
}

fn state(bodies: &[Body], l: LossReport, repair: RepairConfig, now: i64) -> LossReport {
    let mut l = [l];
    acks_of(bodies).mark(&mut l, &repair, now);
    let [l] = l;
    assert_eq!(
        l.acknowledged,
        matches!(l.state, Some(LossState::Closed(_)))
    );
    l
}

fn hour() -> RepairConfig {
    RepairConfig::default().resend_wait(Duration::from_nanos(HOUR as u64))
}

#[test]
fn a_recorded_open_loss_awaits_re_send_for_the_wait_after_its_record() {
    let l = state(&[log_lost(4, 4, 6)], ranged(4, 4, 6), hour(), 1_000);
    assert_eq!(
        l.state,
        Some(LossState::AwaitingResend {
            until: Timestamp(1_000 + HOUR)
        })
    );
    let after = state(&[log_lost(4, 4, 6)], ranged(4, 4, 6), hour(), 2 * HOUR);
    assert!(
        matches!(after.state, Some(LossState::AwaitingResend { .. })),
        "automatic: the driver closes it"
    );
}

#[test]
fn manual_awaits_an_operator_once_the_wait_has_passed() {
    let manual = hour().acknowledge(RepairAcknowledge::Manual);
    let at = |now| state(&[log_lost(4, 4, 6)], ranged(4, 4, 6), manual, now).state;
    assert!(matches!(
        at(1_000 + HOUR - 1),
        Some(LossState::AwaitingResend { .. })
    ));
    assert_eq!(at(1_000 + HOUR), Some(LossState::AwaitingOperator));
    let zero = manual.resend_wait(Duration::ZERO);
    let l = state(&[log_lost(4, 4, 6)], ranged(4, 4, 6), zero, 0);
    assert_eq!(
        l.state,
        Some(LossState::AwaitingOperator),
        "Q-242: a zero wait ends at once"
    );
}

#[test]
fn an_unrecorded_loss_is_found_and_a_possible_loss_has_no_state() {
    let found = LossReport {
        recorded: false,
        ..ranged(4, 4, 6)
    };
    assert_eq!(state(&[], found, hour(), 0).state, Some(LossState::Found));
    let possible = LossReport {
        kind: LossKind::PossibleLoss,
        first: None,
        last: None,
        ..report(Position::new(0, 4))
    };
    assert_eq!(state(&[], possible, hour(), 0).state, None);
}

#[test]
fn each_outcome_closes_as_its_record_says() {
    let lost = log_lost(4, 4, 6);
    let cases = [
        (
            closing(4, 4, 6, OUTCOME_RESEND_ENDED, None),
            Closed::ResendEnded,
        ),
        (
            closing(4, 4, 6, OUTCOME_RESTORED, Some(3)),
            Closed::Restored { positions: 3 },
        ),
        (closing(4, 4, 6, OUTCOME_OPERATOR, None), Closed::Operator),
    ];
    for (c, want) in cases {
        let l = state(&[lost.clone(), c], ranged(4, 4, 6), hour(), 0);
        assert_eq!(l.state, Some(LossState::Closed(want)));
    }
    let old = Body::Acknowledgement(Acknowledgement {
        losses: vec![AckedLoss {
            identity: (0, 4),
            first: (0, 4),
            last: (0, 6),
        }],
        ..Default::default()
    });
    let l = state(&[lost, old], ranged(4, 4, 6), hour(), 0);
    assert_eq!(
        l.state,
        Some(LossState::Closed(Closed::Operator)),
        "no field 3"
    );
}

#[test]
fn a_loss_restored_and_lost_again_is_open_again() {
    let records = [
        log_lost(4, 4, 6),
        closing(4, 4, 6, OUTCOME_RESTORED, Some(3)),
        log_lost(4, 5, 5),
    ];
    let l = state(&records, ranged(4, 4, 6), hour(), 0);
    assert_eq!(
        l.state,
        Some(LossState::AwaitingResend {
            until: Timestamp(1_002 + HOUR)
        })
    );
    let found_again = LossReport {
        recorded: false,
        ..ranged(4, 4, 7)
    };
    let l = state(&records[..2], found_again, hour(), 0);
    assert_eq!(
        l.state,
        Some(LossState::Found),
        "a find past the record voids a restore"
    );
}

#[test]
fn a_find_inside_a_restored_range_is_found_not_restored() {
    let inside = || LossReport {
        recorded: false,
        ..ranged(4, 5, 5)
    };
    let restored = [
        log_lost(4, 4, 6),
        closing(4, 4, 6, OUTCOME_RESTORED, Some(3)),
    ];
    assert_eq!(
        state(&restored, inside(), hour(), 0).state,
        Some(LossState::Found)
    );
    let operator = [log_lost(4, 4, 6), closing(4, 4, 6, OUTCOME_OPERATOR, None)];
    assert_eq!(
        state(&operator, inside(), hour(), 0).state,
        Some(LossState::Closed(Closed::Operator)),
        "only a restore is voided by a find, as in the model"
    );
}

#[test]
fn a_closing_record_closes_a_file_scoped_loss_and_leaves_its_alert() {
    let a = file(100);
    let records = [
        published(std::slice::from_ref(&a)),
        quarantined(&a),
        file_lost(&a),
        closing(1, 1, 10, OUTCOME_RESEND_ENDED, None),
    ];
    let l = state(&records, report(Position::new(0, 1)), hour(), 0);
    assert_eq!(l.state, Some(LossState::Closed(Closed::ResendEnded)));
    assert!(
        matches!(&acks_of(&records).alerts()[..], [Alert::Corruption(c)] if c.loss == Some(Position::new(0, 1))),
        "P-5: the engine's record names nothing seen"
    );
}

#[test]
fn an_old_acknowledgement_above_a_file_record_closes_nothing_by_position() {
    let a = file(100);
    let records = [
        published(std::slice::from_ref(&a)),
        quarantined(&a),
        file_lost(&a),
        closing(1, 1, 10, OUTCOME_OPERATOR, None),
    ];
    let l = state(&records, report(Position::new(0, 1)), hour(), 0);
    assert!(
        matches!(l.state, Some(LossState::AwaitingResend { .. })),
        "{l:?}"
    );
}

#[test]
fn a_second_file_lost_under_a_closed_identity_opens_it_again() {
    let (a, b) = (file(100), file(101));
    let mut records = vec![
        published(&[a.clone(), b.clone()]),
        quarantined(&a),
        file_lost(&a),
        closing(1, 1, 10, OUTCOME_RESEND_ENDED, None),
    ];
    assert!(state(&records, report(Position::new(0, 1)), hour(), 0).acknowledged);
    records.extend([quarantined(&b), file_lost(&b)]);
    let l = state(&records, report(Position::new(0, 1)), hour(), 0);
    assert_eq!(
        l.state,
        Some(LossState::AwaitingResend {
            until: Timestamp(1_005 + HOUR)
        })
    );
}

/// Q-7030, Q-10425: the closed range covers the nested file, whose own part is open until its finding is seen.
#[test]
fn a_file_lost_inside_a_closed_range_opens_the_loss_until_its_finding_is_seen() {
    let a = file(100);
    let b = FileDescription {
        range: Some(((0, 3), (0, 6))),
        ..file(101)
    };
    let Body::LostRange(nested) = file_lost(&b) else {
        unreachable!()
    };
    let nested = LostRange {
        first: (0, 3),
        last: (0, 6),
        extends: true,
        ..nested
    };
    let mut records = vec![
        published(&[a.clone(), b.clone()]),
        quarantined(&a),
        file_lost(&a),
        closing(1, 1, 10, OUTCOME_RESEND_ENDED, None),
        quarantined(&b),
        Body::LostRange(nested),
    ];
    let whole = || report(Position::new(0, 1));
    let l = state(&records, whole(), hour(), 0);
    assert!(matches!(l.state, Some(LossState::AwaitingResend { .. })));
    let acks = acks_of(&records);
    assert!(acks.any_open());
    let due = |at| acks.due(&hour(), at, |_| false);
    assert!(due(1_005 + HOUR - 1).is_empty());
    assert_eq!(due(1_005 + HOUR), [Position::new(0, 1)].into());
    records.push(Body::Acknowledgement(Acknowledgement {
        seen: acks.acknowledging(&whole()).1,
        ..Default::default()
    }));
    let l = state(&records, whole(), hour(), 0);
    assert_eq!(l.state, Some(LossState::Closed(Closed::ResendEnded)));
    let acks = acks_of(&records);
    assert!(!acks.any_open() && acks.due(&hour(), i64::MAX, |_| true).is_empty());
}

fn due(bodies: &[Body], repair: &RepairConfig, now: i64) -> Vec<Position> {
    let due = acks_of(bodies).due(repair, now, |_| false);
    due.into_iter().collect()
}

#[test]
fn losses_that_share_one_position_are_due_as_one() {
    let records = [log_lost(4, 4, 6), log_lost(6, 6, 8)];
    assert_eq!(due(&records, &hour(), i64::MAX), [Position::new(0, 4)]);
    let apart = [log_lost(4, 4, 6), log_lost(7, 7, 8)];
    assert_eq!(due(&apart, &hour(), i64::MAX).len(), 2);
}

#[test]
fn a_loss_is_due_under_its_lowest_identity_wherever_its_first_position_is() {
    let records = [log_lost(5, 1, 6), log_lost(2, 2, 3)];
    assert_eq!(due(&records, &hour(), i64::MAX), [Position::new(0, 2)]);
}

#[test]
fn a_loss_of_two_records_is_due_a_wait_after_the_later() {
    let records = [log_lost(4, 4, 6), log_lost(6, 6, 8)];
    assert!(due(&records, &hour(), 1_001 + HOUR - 1).is_empty());
    assert_eq!(due(&records, &hour(), 1_001 + HOUR).len(), 1);
}

/// Two identities that an older store gave ranges that meet: the operator closed the first while it stood alone, which
/// is then never restored (Q-246), and the second is back from its copy (Q-249).
#[test]
fn a_loss_is_due_under_manual_when_only_the_part_left_open_is_restored() {
    let manual = hour().acknowledge(RepairAcknowledge::Manual);
    let lost = |d: &FileDescription, first, last| {
        let Body::LostRange(l) = file_lost(d) else {
            unreachable!()
        };
        Body::LostRange(LostRange {
            identity: (0, first),
            first: (0, first),
            last: (0, last),
            ..l
        })
    };
    let over = |id, first, last| FileDescription {
        range: Some(((0, first), (0, last))),
        ..file(id)
    };
    let publish = |published: &[&FileDescription], retired: &[&FileDescription]| {
        Body::Publish(Publish {
            published: published.iter().copied().cloned().collect(),
            retired: retired.iter().copied().cloned().collect(),
            ..Publish::default()
        })
    };
    let from_copy = |d: &FileDescription, epoch| {
        Body::Acknowledgement(Acknowledgement {
            outcome: Some(kvik_files::record::OUTCOME_FROM_COPY),
            seen: vec![Corruption::File {
                file: d.file_ref(),
                epoch,
            }],
            ..Default::default()
        })
    };
    let (a, b) = (over(100, 1, 5), over(101, 5, 10));
    let mut records = vec![
        published(&[a.clone(), b.clone()]),
        quarantined(&a),
        lost(&a, 1, 5),
        publish(&[], &[&a]),
        publish(&[&a], &[]),
        from_copy(&a, 2),
        closing(1, 1, 5, OUTCOME_OPERATOR, None),
        quarantined(&b),
        lost(&b, 5, 10),
        publish(&[], &[&b]),
    ];
    assert!(due(&records, &manual, i64::MAX).is_empty());
    records.extend([publish(&[&b], &[]), from_copy(&b, 8)]);
    assert_eq!(due(&records, &manual, 0), [Position::new(0, 1)]);
}

/// A start records no corruption for a truncated tail (Q-13108).
#[test]
fn closing_a_found_loss_names_its_range_seen_except_for_a_truncated_tail() {
    let seen = |cause| {
        let found = LossReport {
            recorded: false,
            cause,
            ..ranged(4, 4, 6)
        };
        let (losses, seen) = Acks::default().acknowledging(&found);
        assert_eq!(losses.len(), 1);
        seen
    };
    assert_eq!(
        seen(crate::LossCause::Corruption),
        [Corruption::Loss((0, 4))]
    );
    assert!(seen(crate::LossCause::TruncatedTail).is_empty());
}

/// Found at 4, then at 3: a start records it under 3 (Q-203), where the close names it too.
#[test]
fn closing_a_found_loss_that_grew_downward_names_the_identity_a_start_records_it_under() {
    let found = LossReport {
        recorded: false,
        ..ranged(4, 3, 6)
    };
    let (losses, seen) = Acks::default().acknowledging(&found);
    let named: Vec<_> = losses
        .iter()
        .map(|l| (l.identity.1, l.first.1, l.last.1))
        .collect();
    assert_eq!(named, [(4, 3, 6), (3, 3, 6)]);
    assert_eq!(seen, [4, 3].map(|i| Corruption::Loss((0, i))));
    // Recorded under 4, it keeps that identity at a start.
    let acks = acks_of(&[log_lost(4, 4, 6)]);
    let recorded = LossReport {
        recorded: true,
        ..found
    };
    assert_eq!(acks.acknowledging(&recorded).0.len(), 1);
}

#[test]
fn a_file_lost_over_two_losses_is_recorded_under_the_lower_identity() {
    use crate::durable::lost_file::identity_of;
    let a = file(100);
    let records: Vec<_> = [
        published(std::slice::from_ref(&a)),
        log_lost(2, 2, 3),
        log_lost(8, 8, 12),
    ]
    .into_iter()
    .zip(1..)
    .map(|(b, epoch)| Record::new(epoch, 0, 1_000, b))
    .collect();
    let c = Catalogue::replay(&records).unwrap();
    let of = |range| identity_of(&c, a.file_ref(), range);
    assert_eq!(of(((0, 1), (0, 10))), ((0, 2), true));
    assert_eq!(of(((0, 4), (0, 10))), ((0, 8), true));
    assert_eq!(of(((0, 4), (0, 7))), ((0, 4), false));
}

/// A-8: a record under an absorbed identity is never later than the record that absorbed it, since a new record
/// takes the lowest identity it meets; `until` counts from the latest of either.
#[test]
fn until_counts_from_the_absorbing_record() {
    let records = [log_lost(4, 4, 6), log_lost(8, 8, 9), log_lost(4, 6, 8)];
    let l = LossReport {
        absorbed: vec![Position::new(0, 8)],
        ..ranged(4, 4, 9)
    };
    let l = state(&records, l, hour(), 0);
    assert_eq!(
        l.state,
        Some(LossState::AwaitingResend {
            until: Timestamp(1_002 + HOUR)
        })
    );
    let alone = LossReport {
        absorbed: vec![Position::new(0, 8)],
        ..ranged(4, 4, 9)
    };
    let l = state(&records[..2], alone, hour(), 0);
    assert_eq!(
        l.state,
        Some(LossState::AwaitingResend {
            until: Timestamp(1_001 + HOUR)
        }),
        "the absorbed identity's own record when it is the latest"
    );
}

/// Q-10377: so a request is offered before the loss closes. A finding of the hot file, or of a file that is back,
/// moves nothing.
#[test]
fn until_counts_from_the_record_that_judged_the_copy_lost() {
    let (a, b) = (file(100), file(101));
    let until = |more: Vec<Body>| {
        let mut records = vec![
            published(&[a.clone(), b.clone()]),
            quarantined(&a),
            file_lost(&a),
        ];
        records.extend(more);
        match state(&records, report(Position::new(0, 1)), hour(), 0).state {
            Some(LossState::AwaitingResend { until }) => until.0 - HOUR,
            s => panic!("{s:?}"),
        }
    };
    assert_eq!(until(vec![]), 1_002);
    assert_eq!(until(vec![Body::Empty, lost_in_bucket(&a)]), 1_004);
    assert_eq!(until(vec![Body::Empty, quarantined(&a)]), 1_002);
    assert_eq!(until(vec![Body::Empty, lost_in_bucket(&b)]), 1_002);
    let again = vec![lost_in_bucket(&a), file_lost(&a)];
    assert_eq!(until(again), 1_004, "the later of the two");
    let publish = |published: Vec<_>, retired: Vec<_>| {
        Body::Publish(Publish {
            published,
            retired,
            ..Publish::default()
        })
    };
    let back = vec![
        publish(vec![], vec![a.clone()]),
        lost_in_bucket(&a),
        publish(vec![a.clone()], vec![]),
    ];
    assert_eq!(until(back), 1_002);
}

/// A-8: stage 1 ending after the wait has passed leaves a loss whose stage 2 has already ended, so no request is
/// ever offered for it and, under `Automatic`, the next step of the driver closes it.
#[test]
fn a_loss_leaving_copying_after_the_wait_closes_unoffered() {
    use crate::durable::loss::stage::{StageFacts, stage};
    let l = ranged(4, 4, 6);
    let repair = hour();
    let facts = |copy_pending| StageFacts {
        closing: None,
        copy_pending,
        recorded_at: Some(0),
        repair: &repair,
        now: 2 * HOUR,
        guarded: false,
        done: false,
    };
    assert_eq!(stage(&l, &facts(true)), Some(LossState::Copying));
    let Some(LossState::AwaitingResend { until }) = stage(&l, &facts(false)) else {
        panic!()
    };
    assert!(until.0 <= 2 * HOUR, "stage 2 ended before it was reached");
    let manual = repair.acknowledge(RepairAcknowledge::Manual);
    let f = StageFacts {
        repair: &manual,
        ..facts(false)
    };
    assert_eq!(stage(&l, &f), Some(LossState::AwaitingOperator));
    let guarded = StageFacts {
        guarded: true,
        ..facts(false)
    };
    assert_eq!(stage(&l, &guarded), Some(LossState::AwaitingOperator));
    let early = StageFacts {
        now: 0,
        ..facts(false)
    };
    assert!(matches!(
        stage(&l, &early),
        Some(LossState::AwaitingResend { .. })
    ));
    let guarded_early = StageFacts {
        guarded: true,
        ..early
    };
    assert!(matches!(
        stage(&l, &guarded_early),
        Some(LossState::AwaitingResend { .. })
    ));
    let done = StageFacts {
        guarded: true,
        done: true,
        ..early
    };
    assert_eq!(stage(&l, &done), Some(LossState::AwaitingOperator));
}

/// Q-249, Q-12877: a loss is copying when the process says the copy answers or when the records say every file is back
/// and none closes it; the wait runs from a judgement of this run (Q-10377).
#[test]
fn a_loss_is_copying_while_its_copy_answers_or_every_file_is_back_unclosed() {
    use crate::durable::loss::stage::Held;
    let (a, b) = (file(100), file(101));
    let publish = |published: Vec<_>, retired: Vec<_>| {
        Body::Publish(Publish {
            published,
            retired,
            ..Publish::default()
        })
    };
    let from_copy = |f: &FileDescription, epoch| {
        Body::Acknowledgement(Acknowledgement {
            outcome: Some(kvik_files::record::OUTCOME_FROM_COPY),
            seen: vec![Corruption::File {
                file: f.file_ref(),
                epoch,
            }],
            ..Default::default()
        })
    };
    let mark = |records: &[Body], held: Held| {
        let mut l = [report(Position::new(0, 1))];
        let files = std::cell::Cell::new(0);
        let acks = acks_of(records);
        acks.mark_with(&mut l, &hour(), 0, &|_, lost| {
            files.set(lost.len());
            held
        });
        (l[0].state.unwrap(), files.get(), acks.any_restored())
    };
    let waits = |at: i64| LossState::AwaitingResend {
        until: Timestamp(at + HOUR),
    };
    let none = Held::default();
    let mut records = vec![
        published(&[a.clone(), b.clone()]),
        quarantined(&a),
        file_lost(&a),
        quarantined(&b),
        file_lost(&b),
        publish(vec![], vec![a.clone(), b.clone()]),
    ];
    assert_eq!(mark(&records, none), (waits(1_004), 2, false));
    let copying = Held {
        copying: true,
        ..none
    };
    assert_eq!(mark(&records, copying).0, LossState::Copying);
    let judged = |at| Held {
        judged: Some(at),
        ..none
    };
    assert_eq!(mark(&records, judged(2_000)).0, waits(2_000));
    assert_eq!(mark(&records, judged(9)).0, waits(1_004), "never earlier");

    records.extend([publish(vec![a.clone()], vec![]), from_copy(&a, 2)]);
    assert_eq!(mark(&records, none), (waits(1_004), 1, false));
    records.push(publish(vec![b.clone()], vec![]));
    assert_eq!(
        mark(&records, none),
        (waits(1_004), 0, false),
        "listed, its finding not yet cleared"
    );
    records.push(from_copy(&b, 4));
    assert_eq!(mark(&records, none), (LossState::Copying, 0, true));
    records.push(closing(1, 1, 10, OUTCOME_RESTORED, Some(20)));
    let closed = LossState::Closed(Closed::Restored { positions: 20 });
    assert_eq!(mark(&records, copying), (closed, 0, false));
}

/// A file a publish retires reads as repaired whatever is uncleared, unless it is lost; a log segment, which a release
/// or its own loss retires, never does (Q-13113).
#[test]
fn an_open_finding_of_a_retired_file_reads_as_repaired_only_for_a_compacted_file_not_lost() {
    let repaired = |bodies: &[Body]| -> Vec<bool> {
        let every = acks_of(bodies).every_corruption();
        every.into_iter().map(|(c, _)| c.repaired).collect()
    };
    let retiring = |d: &FileDescription, by: &[FileDescription]| {
        let Body::Publish(p) = published(by) else {
            unreachable!()
        };
        Body::Publish(Publish {
            retired: vec![d.clone()],
            ..p
        })
    };
    let (old, new) = (file(10), file(11));
    let segment = FileDescription {
        kind: kind::LOG_SEGMENT,
        class: FileClass::None,
        inputs: vec![],
        ..file(1)
    };
    for finding in [quarantined, lost_in_bucket] {
        let found = |d: &FileDescription| vec![published(std::slice::from_ref(d)), finding(d)];
        let of = |d: &FileDescription, rest: Vec<Body>| repaired(&[found(d), rest].concat());
        assert_eq!(of(&old, vec![]), [false]);
        assert_eq!(
            of(&old, vec![retiring(&old, std::slice::from_ref(&new))]),
            [true]
        );
        let lost = vec![file_lost(&old), retiring(&old, &[])];
        assert_eq!(of(&old, lost), [false]);
        let released = [
            Body::Sealed(vec![segment.clone()]),
            finding(&segment),
            retiring(&segment, &[]),
        ];
        assert_eq!(repaired(&released), [false]);
    }
}

/// The lost range takes one finding of the file; its rows are gone whichever one is asked about (Q-7341, Q-13113).
#[test]
fn every_finding_of_a_lost_file_reads_as_not_repaired() {
    let old = file(10);
    let retired = Body::Publish(Publish {
        retired: vec![old.clone()],
        ..Publish::default()
    });
    let repaired = |bodies: &[Body]| -> Vec<bool> {
        let every = acks_of(bodies).every_corruption();
        every.into_iter().map(|(c, _)| c.repaired).collect()
    };
    for (a, b) in [
        (quarantined(&old), lost_in_bucket(&old)),
        (lost_in_bucket(&old), quarantined(&old)),
    ] {
        let mut bodies = vec![published(std::slice::from_ref(&old)), a, b, file_lost(&old)];
        assert_eq!(repaired(&bodies), [false, false]);
        bodies.push(retired.clone());
        assert_eq!(repaired(&bodies), [false, false]);
    }
}
