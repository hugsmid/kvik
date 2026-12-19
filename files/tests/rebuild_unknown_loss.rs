//! Q-9811: the loss of unknown positions a rebuild records over a released gap segment.

mod support;

use std::collections::BTreeSet;

use kvik_files::catalogue::Catalogue;
use kvik_files::rebuild::unknown_losses;
use kvik_files::record::{
    AckedLoss, Acknowledgement, Body, LeftOut, OUTCOME_RESTORED, Publish, Record,
};
use kvik_files::residence::{RELEASED_NO_COPY, Residence};
use kvik_log::manifest::{LossCause, LostRange};
use support::release::*;
use support::*;

/// Segments 1 to 3, 1 and 2 compacted with `left_out` positions of segment 1 left out, then `released` released.
fn catalogue(left_out: u64, released: &[u64], ack: Option<(u64, u64)>) -> Catalogue {
    with_losses(left_out, released, ack, &[])
}

/// A valid log-scoped `0x23` in segment 1, identity its first position.
fn loss(first: u64, last: u64) -> LostRange {
    LostRange {
        positions: None,
        identity: (0, first),
        first: (0, first),
        last: (0, last),
        file_id: 1,
        offset: 0,
        length: 0,
        cause: LossCause::Unknown,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    }
}

/// `catalogue` with the valid `0x23`s of `losses` recorded before the publish.
fn with_losses(
    left_out: u64,
    released: &[u64],
    ack: Option<(u64, u64)>,
    losses: &[(u64, u64)],
) -> Catalogue {
    Catalogue::replay(&records(left_out, released, ack, None, losses)).unwrap()
}

/// The records of [`with_losses`], the acknowledgement of `outcome`.
fn records(
    left_out: u64,
    released: &[u64],
    ack: Option<(u64, u64)>,
    outcome: Option<u8>,
    losses: &[(u64, u64)],
) -> Vec<Record> {
    let segs = vec![segment(1, 1, 10), segment(2, 11, 20), segment(3, 21, 30)];
    let h = holder();
    let mut l = layout_of(&h);
    l.positions[0].1 -= left_out;
    l.fact_count -= left_out;
    let publish = Publish {
        published: vec![h],
        retired: vec![],
        layouts: vec![l],
        left_out: (left_out > 0)
            .then_some(LeftOut {
                generation: 0,
                file_id: 1,
                positions: left_out,
            })
            .into_iter()
            .collect(),
    };
    let mut records = vec![Record::new(1, 0, DAY, Body::Sealed(segs.clone()))];
    for &(a, b) in losses {
        let e = records.last().unwrap().epoch + 1;
        records.push(Record::new(e, 0, DAY, Body::LostRange(loss(a, b))));
    }
    let e = records.last().unwrap().epoch + 1;
    records.push(Record::new(e, 0, PUBLISHED_AT, Body::Publish(publish)));
    if let Some((a, b)) = ack {
        let ack = Acknowledgement {
            losses: vec![AckedLoss {
                identity: (0, a),
                first: (0, a),
                last: (0, b),
            }],
            outcome,
            restored: (outcome == Some(OUTCOME_RESTORED)).then_some(1),
            ..Default::default()
        };
        let e = records.last().unwrap().epoch + 1;
        records.push(Record::new(e, 0, PUBLISHED_AT, Body::Acknowledgement(ack)));
    }
    for &id in released {
        let v = Residence {
            segments: vec![segs[id as usize - 1].clone()],
            residence: RELEASED_NO_COPY,
        };
        let e = records.last().unwrap().epoch + 1;
        records.push(Record::new(e, 0, PUBLISHED_AT, v.to_body()));
    }
    records
}

type Span = ((u32, u64), (u32, u64), (u32, u64), u64, LossCause);

fn spans(v: &[LostRange]) -> Vec<Span> {
    v.iter()
        .map(|l| (l.identity, l.first, l.last, l.file_id, l.cause))
        .collect()
}

#[test]
fn a_released_segment_with_positions_left_out_gets_one_loss_over_its_whole_range() {
    let c = catalogue(2, &[1], None);
    let got = unknown_losses(&c, &BTreeSet::new(), &[]);
    assert_eq!(
        spans(&got),
        vec![((0, 1), (0, 1), (0, 10), 1, LossCause::Unknown)]
    );
    assert!(got[0].positions.is_none() && !got[0].extends && got[0].length == 0);
}

#[test]
fn an_unreleased_segment_with_positions_left_out_gets_no_unknown_loss() {
    let c = catalogue(2, &[], None);
    assert!(unknown_losses(&c, &BTreeSet::new(), &[]).is_empty());
}

#[test]
fn a_released_segment_found_locally_is_left_to_the_scan() {
    let c = catalogue(2, &[1], None);
    let found = BTreeSet::from([seg_ref(1)]);
    assert!(unknown_losses(&c, &found, &[]).is_empty());
}

#[test]
fn a_released_segment_with_no_positions_left_out_gets_no_loss() {
    let c = catalogue(0, &[1], None);
    assert!(unknown_losses(&c, &BTreeSet::new(), &[]).is_empty());
}

#[test]
fn a_released_segment_an_acknowledged_range_meets_gets_no_unknown_loss() {
    let c = catalogue(2, &[1], Some((3, 4)));
    assert!(unknown_losses(&c, &BTreeSet::new(), &[]).is_empty());
}

#[test]
fn a_released_segment_whose_restated_losses_cover_the_left_out_count_gets_no_second_loss() {
    let c = catalogue(2, &[1], None);
    let mut r = unknown_losses(&c, &BTreeSet::new(), &[]);
    r[0].first = (0, 9);
    r[0].last = (0, 10);
    assert!(unknown_losses(&c, &BTreeSet::new(), &r).is_empty());
}

#[test]
fn a_restated_loss_covering_fewer_positions_than_were_left_out_leaves_the_rest_unknown() {
    let c = catalogue(2, &[1], None);
    let mut r = unknown_losses(&c, &BTreeSet::new(), &[]);
    r[0].first = (0, 10);
    r[0].last = (0, 10);
    assert_eq!(
        spans(&unknown_losses(&c, &BTreeSet::new(), &r)),
        vec![((0, 1), (0, 1), (0, 9), 1, LossCause::Unknown)]
    );
}

/// Two losses of two positions each in segment 1 (`0x8001` sums them to 4), the second's records corrupt.
#[test]
fn a_valid_loss_in_the_segment_does_not_hide_a_second_loss_whose_records_are_corrupt() {
    let c = with_losses(4, &[1], None, &[(3, 4)]);
    assert_eq!(
        spans(&unknown_losses(&c, &BTreeSet::new(), &[])),
        vec![
            ((0, 1), (0, 1), (0, 2), 1, LossCause::Unknown),
            ((0, 5), (0, 5), (0, 10), 1, LossCause::Unknown),
        ]
    );
}

/// The first `0x23` named 5..6; its widening `0x23` to 3..6 and the `0x24` are corrupt, `0x8001` says 4.
#[test]
fn a_valid_first_loss_record_does_not_hide_its_corrupt_widening() {
    let c = with_losses(4, &[1], None, &[(5, 6)]);
    let got = unknown_losses(&c, &BTreeSet::new(), &[]);
    assert_eq!(
        spans(&got),
        vec![
            ((0, 1), (0, 1), (0, 4), 1, LossCause::Unknown),
            ((0, 7), (0, 7), (0, 10), 1, LossCause::Unknown),
        ]
    );
    assert!(got.iter().all(|l| !l.extends && l.positions.is_none()));
}

#[test]
fn losses_and_acknowledged_ranges_that_overlap_count_each_position_once() {
    let c = with_losses(5, &[1], Some((3, 5)), &[(4, 6)]);
    assert_eq!(
        spans(&unknown_losses(&c, &BTreeSet::new(), &[])),
        vec![
            ((0, 1), (0, 1), (0, 2), 1, LossCause::Unknown),
            ((0, 7), (0, 7), (0, 10), 1, LossCause::Unknown),
        ]
    );
}

#[test]
fn losses_covering_exactly_the_left_out_count_leave_no_unknown_loss() {
    let c = with_losses(4, &[1], Some((1, 2)), &[(9, 10)]);
    assert!(unknown_losses(&c, &BTreeSet::new(), &[]).is_empty());
}

#[test]
fn a_range_beyond_the_segment_neither_covers_nor_splits_it() {
    let c = catalogue(2, &[1], None);
    let r = [loss(12, 13)];
    assert_eq!(
        spans(&unknown_losses(&c, &BTreeSet::new(), &r)),
        vec![((0, 1), (0, 1), (0, 10), 1, LossCause::Unknown)]
    );
}

#[test]
fn a_range_ending_on_the_segments_first_position_covers_it() {
    let c = catalogue(1, &[1], None);
    let mut r = loss(0, 1);
    r.identity = (0, 0);
    assert!(unknown_losses(&c, &BTreeSet::new(), &[r]).is_empty());
}

#[test]
fn adjacent_ranges_leave_no_empty_run_between_them() {
    let c = with_losses(5, &[1], None, &[(3, 4), (5, 6)]);
    assert_eq!(
        spans(&unknown_losses(&c, &BTreeSet::new(), &[])),
        vec![
            ((0, 1), (0, 1), (0, 2), 1, LossCause::Unknown),
            ((0, 7), (0, 7), (0, 10), 1, LossCause::Unknown),
        ]
    );
}

#[test]
fn an_uncovered_last_position_alone_is_reported() {
    let c = with_losses(9, &[1], None, &[(1, 1), (3, 9)]);
    assert_eq!(
        spans(&unknown_losses(&c, &BTreeSet::new(), &[])),
        vec![
            ((0, 2), (0, 2), (0, 2), 1, LossCause::Unknown),
            ((0, 10), (0, 10), (0, 10), 1, LossCause::Unknown),
        ]
    );
}

#[test]
fn a_released_segment_only_a_restored_closing_meets_still_gets_its_unknown_loss() {
    let c =
        Catalogue::replay(&records(2, &[1], Some((3, 4)), Some(OUTCOME_RESTORED), &[])).unwrap();
    assert!(!unknown_losses(&c, &BTreeSet::new(), &[]).is_empty());
}

#[test]
fn a_rebuild_restates_no_lost_range_from_a_restored_closing() {
    let h = support::rebuild::closed(History {
        records: records(0, &[1], Some((3, 4)), Some(OUTCOME_RESTORED), &[(3, 4)]),
        files: Vec::new(),
        losses: Vec::new(),
        mark_file_id: 0,
    });
    let i = support::rebuild::index_of(&h, |b| matches!(b, Body::LostRange(_)));
    let (_, img) = support::rebuild::image_with_corrupt(&h, &[i]);
    let p = kvik_files::rebuild::plan(&support::rebuild::input(&img, &h), &FakeVerifier::default())
        .unwrap();
    assert!(p.catalogue.loss((0, 3)).is_none());
}
