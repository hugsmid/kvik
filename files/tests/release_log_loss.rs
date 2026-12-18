//! The release over a log-scoped loss (K-3 end-the-hold design §2.3 R-2..R-4): held as `LossOpen` until
//! acknowledged, then by the hold from the loss's first record.

mod support;

use kvik_files::record::{AckedLoss, Acknowledgement, Body, Record};
use kvik_files::release::{Held, open_log_loss};
use kvik_log::manifest::{LossCause, LostRange};
use support::release::*;
use support::*;

/// Before the holder's publish, so the hold from the holder governs unless R-3 moves it.
const EARLY: i64 = 5 * DAY;

fn log_loss(identity: u64, first: u64, last: u64, extends: bool) -> LostRange {
    lost(identity, first, last, LossCause::Corruption, extends)
}

fn record(k: &mut Case, epoch: u64, at: i64, body: Body) {
    k.c.apply(&Record::new(epoch, 0, at, body)).unwrap();
    k.written_at.insert(epoch, at);
}

fn ack(k: &mut Case, epoch: u64, identity: u64, first: u64, last: u64) {
    let a = Acknowledgement {
        losses: vec![AckedLoss {
            identity: (0, identity),
            first: (0, first),
            last: (0, last),
        }],
        ..Acknowledgement::default()
    };
    record(k, epoch, EARLY, Body::Acknowledgement(a));
}

/// `case()` with a log-scoped loss over positions 3..=5 of segment 1, recorded at epoch 3 at `at`.
fn loss_case(at: i64) -> Case {
    let mut k = case();
    record(&mut k, 3, at, Body::LostRange(log_loss(3, 3, 5, false)));
    k
}

#[test]
fn an_unacknowledged_log_scoped_loss_holds_a_segment_as_loss_open() {
    let k = loss_case(EARLY);
    assert_eq!(check(&k, 1), Err(Held::LossOpen((0, 3))));
}

#[test]
fn an_acknowledged_log_scoped_loss_no_longer_holds() {
    let mut k = loss_case(EARLY);
    ack(&mut k, 4, 3, 3, 5);
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn a_release_over_an_acknowledged_loss_says_so_and_one_without_does_not() {
    let mut k = loss_case(EARLY);
    ack(&mut k, 4, 3, 3, 5);
    let r = release_in(&k, 0, 1).unwrap();
    assert!(r.over_log_loss());
    assert!(!r.under_file_loss());
    let r = release_in(&case(), 0, 1).unwrap();
    assert!(!r.over_log_loss());
}

#[test]
fn a_loss_extended_past_its_acknowledgement_holds_again() {
    let mut k = loss_case(EARLY);
    ack(&mut k, 4, 3, 3, 5);
    record(&mut k, 5, EARLY, Body::LostRange(log_loss(3, 3, 7, true)));
    assert_eq!(check(&k, 1), Err(Held::LossOpen((0, 3))));
    ack(&mut k, 6, 3, 3, 7);
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn the_hold_counts_from_the_loss_record() {
    // Recorded after the holder's publish: the hold runs a week from the loss record, acknowledged or not.
    let at = PUBLISHED_AT + 2 * DAY;
    let mut k = loss_case(at);
    ack(&mut k, 4, 3, 3, 5);
    assert_eq!(check(&k, 1), Err(Held::Hold));
    k.clocks.now = at + 7 * DAY;
    device(&mut k).started_at = k.clocks.now;
    assert_eq!(check(&k, 1), Ok((0, 1)));
    k.clocks.now -= 1;
    device(&mut k).started_at = k.clocks.now;
    assert_eq!(check(&k, 1), Err(Held::Hold));
}

#[test]
fn the_hold_counts_from_the_first_record_not_the_extension() {
    let mut k = loss_case(EARLY);
    let later = PUBLISHED_AT + 2 * DAY;
    record(&mut k, 4, later, Body::LostRange(log_loss(3, 3, 7, true)));
    ack(&mut k, 5, 3, 3, 7);
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn a_log_loss_record_with_no_known_time_holds() {
    let mut k = loss_case(EARLY);
    ack(&mut k, 4, 3, 3, 5);
    k.written_at.remove(&3);
    assert_eq!(check(&k, 1), Err(Held::Hold));
}

#[test]
fn loss_open_names_the_lowest_open_loss() {
    let mut k = case();
    record(&mut k, 3, EARLY, Body::LostRange(log_loss(7, 7, 8, false)));
    record(&mut k, 4, EARLY, Body::LostRange(log_loss(2, 2, 2, false)));
    assert_eq!(check(&k, 1), Err(Held::LossOpen((0, 2))));
    ack(&mut k, 5, 2, 2, 2);
    assert_eq!(check(&k, 1), Err(Held::LossOpen((0, 7))));
}

#[test]
fn a_held_catalogue_still_answers_manifest() {
    let mut k = loss_case(EARLY);
    k.manifest_held = true;
    assert_eq!(check(&k, 1), Err(Held::Manifest));
}

#[test]
fn a_log_loss_meets_a_segment_at_each_end_and_not_one_past() {
    let mut k = case();
    record(
        &mut k,
        3,
        EARLY,
        Body::LostRange(log_loss(10, 10, 11, false)),
    );
    assert_eq!(open_log_loss(&k.c, 9, ((0, 1), (0, 10))), Some((0, 10)));
    assert_eq!(open_log_loss(&k.c, 9, ((0, 11), (0, 20))), Some((0, 10)));
    assert_eq!(open_log_loss(&k.c, 9, ((0, 12), (0, 20))), None);
    assert_eq!(open_log_loss(&k.c, 9, ((0, 1), (0, 9))), None);
}

#[test]
fn order_is_reported_before_an_open_loss() {
    let mut k = loss_case(EARLY);
    k.local.insert(0);
    assert_eq!(check(&k, 1), Err(Held::Order));
}

/// A file lost under identity 3, recorded early at epoch 3; the file part of the loss.
fn file_part(k: &mut Case) {
    let r = LostRange {
        positions: Some(0),
        file_id: 99,
        ..log_loss(3, 3, 5, false)
    };
    record(k, 3, EARLY, Body::LostRange(r));
}

#[test]
fn the_hold_counts_from_the_first_log_scoped_record_not_a_file_scoped_one() {
    let mut k = case();
    file_part(&mut k);
    record(
        &mut k,
        4,
        PUBLISHED_AT + 2 * DAY,
        Body::LostRange(log_loss(3, 3, 5, false)),
    );
    ack(&mut k, 5, 3, 3, 5);
    assert_eq!(check(&k, 1), Err(Held::Hold));
}

#[test]
fn an_unseen_finding_of_a_file_under_the_identity_does_not_hold_an_acknowledged_log_part() {
    let mut k = case();
    file_part(&mut k);
    record(&mut k, 4, EARLY, Body::LostRange(log_loss(3, 3, 5, false)));
    ack(&mut k, 5, 3, 3, 5);
    assert!(!k.c.loss((0, 3)).unwrap().acknowledged);
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn an_acknowledgement_of_another_identity_does_not_pass_the_loss() {
    let mut k = loss_case(EARLY);
    ack(&mut k, 4, 2, 2, 9);
    record(&mut k, 5, EARLY, Body::LostRange(log_loss(3, 3, 5, true)));
    assert_eq!(check(&k, 1), Err(Held::LossOpen((0, 3))));
}

#[test]
fn a_loss_grown_downward_past_its_acknowledgement_holds_again() {
    let mut k = case();
    record(&mut k, 3, EARLY, Body::LostRange(log_loss(4, 4, 5, false)));
    ack(&mut k, 4, 4, 4, 5);
    record(&mut k, 5, EARLY, Body::LostRange(log_loss(4, 3, 5, true)));
    assert_eq!(check(&k, 1), Err(Held::LossOpen((0, 4))));
}

#[test]
fn a_loss_at_a_cut_head_or_tail_still_holds_its_segment() {
    use kvik_files::catalogue::Catalogue;
    use kvik_files::record::{OUTCOME_REBUILT_IN_PLACE, Restated};
    // Segment 1 lost its head (1..2) and its tail (9..10); a rebuild in place cut both off its described range.
    let mut cut = segment(1, 3, 8);
    cut.hash[30] = 1;
    let c = Catalogue::replay(&[
        Record::new(1, 0, DAY, Body::Sealed(vec![segment(1, 1, 10)])),
        Record::new(2, 0, DAY, Body::LostRange(log_loss(1, 1, 2, false))),
        Record::new(3, 0, DAY, Body::LostRange(log_loss(9, 9, 10, false))),
        Record::new(
            4,
            0,
            DAY,
            Body::Acknowledgement(Acknowledgement {
                outcome: Some(OUTCOME_REBUILT_IN_PLACE),
                restated: Some(Restated {
                    restatement: 1,
                    description: cut.clone(),
                }),
                ..Acknowledgement::default()
            }),
        ),
    ])
    .unwrap();
    let range = cut.range.unwrap();
    assert_eq!(open_log_loss(&c, 1, range), Some((0, 1)));
    // By range alone neither loss meets it: the file is what holds.
    assert_eq!(open_log_loss(&c, 9, range), None);
}
