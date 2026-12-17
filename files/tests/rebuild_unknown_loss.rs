//! Q-9811: the loss of unknown positions a rebuild records over a released gap segment.

mod support;

use std::collections::BTreeSet;

use kvik_files::catalogue::Catalogue;
use kvik_files::rebuild::unknown_losses;
use kvik_files::record::{AckedLoss, Acknowledgement, Body, LeftOut, Publish, Record};
use kvik_files::residence::{RELEASED_NO_COPY, Residence};
use kvik_log::manifest::{LossCause, LostRange};
use support::release::*;
use support::*;

/// Segments 1 to 3, 1 and 2 compacted with `left_out` positions of segment 1 left out, then `released` released.
fn catalogue(left_out: u64, released: &[u64], ack: Option<(u64, u64)>) -> Catalogue {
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
    let mut records = vec![
        Record::new(1, 0, DAY, Body::Sealed(segs.clone())),
        Record::new(2, 0, PUBLISHED_AT, Body::Publish(publish)),
    ];
    if let Some((a, b)) = ack {
        let ack = Acknowledgement {
            losses: vec![AckedLoss {
                identity: (0, a),
                first: (0, a),
                last: (0, b),
            }],
            ..Default::default()
        };
        records.push(Record::new(3, 0, PUBLISHED_AT, Body::Acknowledgement(ack)));
    }
    for &id in released {
        let v = Residence {
            segments: vec![segs[id as usize - 1].clone()],
            residence: RELEASED_NO_COPY,
        };
        let e = records.last().unwrap().epoch + 1;
        records.push(Record::new(e, 0, PUBLISHED_AT, v.to_body()));
    }
    Catalogue::replay(&records).unwrap()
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
fn a_released_segment_a_restated_loss_meets_gets_no_second_loss() {
    let c = catalogue(2, &[1], None);
    let mut r = unknown_losses(&c, &BTreeSet::new(), &[]);
    r[0].first = (0, 10);
    r[0].last = (0, 10);
    assert!(unknown_losses(&c, &BTreeSet::new(), &r).is_empty());
}
