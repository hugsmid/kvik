//! A manifest rebuild over a withdrawn segment (`format.md` A.14 `0x2B`; Q-13009, Q-13087, Q-13089, Q-13092).

mod support;

use std::collections::{BTreeMap, BTreeSet};

use kvik_files::appender::RebuildState;
use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::compaction::{Judgement, compacted_through, judge};
use kvik_files::corruption::Corruption;
use kvik_files::desc::{FileClass, FileDescription};
use kvik_files::image::read;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::rebuild::{
    Answer, Finality, FoundLoss, Location, Place, RebuildPlan, plan, rebuild_manifest, resolve,
};
use kvik_files::record::{
    AckedLoss, Acknowledgement, Body, OUTCOME_REBUILT_IN_PLACE, OUTCOME_RESTORED, Publish, Record,
    Restated,
};
use kvik_files::release::expected_positions;
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_files::withdrawn::SegmentWithdrawn;
use kvik_log::manifest::{LossCause, listed_segments, read_manifest};
use support::rebuild::{NOW, gap, image_with_corrupt, input, live, state};
use support::*;

const SEALED: usize = 0;
const QUARANTINED: usize = 1;
const COPIED: usize = 2;
const LOST_HEAD: usize = 3;
const LOST_TAIL: usize = 4;
const WITHDRAWN: usize = 5;

fn two() -> FileDescription {
    segment(2, 11, 20)
}

fn loss(first: u64, last: u64) -> Body {
    let mut l = lost(first, first, last, LossCause::Corruption, false);
    l.file_id = 2;
    Body::LostRange(l)
}

fn acknowledge(first: u64, last: u64) -> Body {
    Body::Acknowledgement(Acknowledgement {
        losses: vec![AckedLoss {
            identity: (0, first),
            first: (0, first),
            last: (0, last),
        }],
        ..Acknowledgement::default()
    })
}

/// Segments 1 to 3 sealed; segment 2 quarantined, copied to deep, recorded lost in two losses (11 to 14, 15 to 20) and
/// withdrawn, its file gone; then `more` and an empty record. The scan sees one gap over segment 2.
fn history(more: Vec<Body>) -> History {
    let quarantine = Quarantine {
        file: two(),
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    let copy = CopyVerified {
        file: two(),
        tier: Tier::Deep,
        copy: DeepCopy {
            size: 4096,
            sha256: two().hash,
            restatement: 0,
        },
    };
    let withdrawal = SegmentWithdrawn {
        file: two(),
        finding: Some(Corruption::File {
            file: seg_ref(2),
            epoch: QUARANTINED as u64 + 1,
        }),
    };
    let mut bodies = vec![
        Body::Sealed(vec![segment(1, 1, 10), two(), segment(3, 21, 30)]),
        quarantine.to_body(),
        copy.to_body(),
        loss(11, 14),
        loss(15, 20),
        withdrawal.to_body(),
    ];
    bodies.extend(more);
    bodies.push(Body::Empty);
    History {
        records: bodies
            .into_iter()
            .zip(1u64..)
            .map(|(b, e)| Record::new(e, 0, T0 + e as i64, b))
            .collect(),
        files: vec![
            local(&segment(1, 1, 10), Place::Hot),
            local(&segment(3, 21, 30), Place::Hot),
        ],
        losses: vec![gap_over_two()],
        mark_file_id: 4,
    }
}

fn gap_over_two() -> FoundLoss {
    FoundLoss {
        first: (0, 11),
        last: (0, 20),
        file_id: 3,
        offset: 64,
        length: 0,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        cause: Some(LossCause::Corruption),
    }
}

fn rebuilt(h: &History, corrupt: &[usize]) -> RebuildPlan {
    let (_, img) = image_with_corrupt(h, corrupt);
    plan(&input(&img, h), &FakeVerifier::default()).unwrap()
}

/// Each loss as `(identity, first, last)`, in sequence numbers.
fn losses(c: &Catalogue) -> Vec<(u64, u64, u64)> {
    c.losses()
        .map(|l| {
            let r = l.log.as_ref().unwrap();
            (l.identity().1, r.first.1, r.last.1)
        })
        .collect()
}

fn assert_withdrawn(c: &Catalogue, what: &str) {
    let e = c.file(seg_ref(2)).unwrap();
    assert!(e.withdrawn.is_some() && !e.is_live(), "{what}");
    assert!(
        e.deep.is_none() && e.deep_verified_at.is_none() && e.verified.is_empty(),
        "{what}"
    );
    assert!(c.quarantined().is_empty(), "{what}");
    assert!(c.losses_hold(&two()), "{what}");
    assert_eq!(live(c), [seg_ref(1), seg_ref(3)].into(), "{what}");
}

#[test]
fn a_rebuild_carries_the_withdrawal() {
    let h = history(vec![Body::Empty]);
    let p = rebuilt(&h, &[WITHDRAWN + 1]);
    assert_withdrawn(&p.catalogue, "an empty record corrupt");
    let carried = p
        .records
        .iter()
        .find(|r| r.old_epoch == Some(WITHDRAWN as u64 + 1))
        .unwrap();
    assert_eq!(carried.body, h.records[WITHDRAWN].body);
    assert!(!p.locations.contains_key(&seg_ref(2)));
    assert_eq!(
        losses(&p.catalogue),
        [(11, 11, 14), (15, 15, 20)],
        "the scan's gap is held by both losses and widens neither"
    );
    let bytes = manifest_bytes(&p.records);
    let log = read_manifest(&bytes, &STORE_ID).unwrap();
    assert_eq!(listed_segments(&bytes, &log), [(0, 1), (0, 3)].into());
}

#[test]
fn a_rebuild_with_the_withdrawal_corrupt_lists_the_segment_again() {
    let h = history(vec![]);
    let p = rebuilt(&h, &[WITHDRAWN]);
    let c = &p.catalogue;
    assert_eq!(live(c), [seg_ref(1), seg_ref(2), seg_ref(3)].into());
    assert_eq!(p.locations[&seg_ref(2)], Location::Unlocated);
    assert_eq!(losses(c), [(11, 11, 14), (15, 15, 20)]);

    let e = c.last_epoch() + 1;
    let mut again = c.clone();
    again
        .apply(&Record::new(e, 0, NOW, h.records[WITHDRAWN].body.clone()))
        .unwrap();
    assert_eq!(live(&again), [seg_ref(1), seg_ref(3)].into());
}

fn merged(id: u64, range: (u64, u64), input: u64) -> (FileDescription, Body) {
    let d = compacted(id, FileClass::Current, range, &[seg_ref(input)]);
    let b = Body::Publish(Publish {
        layouts: vec![layout_of(&d)],
        published: vec![d.clone()],
        ..Publish::default()
    });
    (d, b)
}

/// Q-13092: segments 1 and 3 compacted around the withdrawn one.
#[test]
fn a_rebuild_that_lost_the_withdrawal_below_a_compacted_segment_keeps_c_g_and_holds_the_release() {
    let (a, first) = merged(100, (1, 10), 1);
    let (b, third) = merged(101, (21, 30), 3);
    let mut h = history(vec![first, third]);
    for d in [&a, &b] {
        let mut f = local(d, Place::Hot);
        f.layout = Some(layout_of(d));
        h.files.push(f);
    }
    let want = BTreeMap::from([(0, 30)]);
    let p = rebuilt(&h, &[WITHDRAWN]);
    assert!(p.catalogue.file(seg_ref(2)).unwrap().is_live());
    assert_eq!(judge(&p.catalogue), Judgement::Holds);
    assert_eq!(compacted_through(&p.catalogue), want);
    assert_eq!(
        expected_positions(&p.catalogue, 0),
        30,
        "above the 20 the files hold, so nothing is released"
    );

    // With a position of the segment recorded nowhere the rule stays broken.
    let p = rebuilt(&h, &[LOST_TAIL, WITHDRAWN]);
    assert!(matches!(judge(&p.catalogue), Judgement::Broken(b) if b.rule == 2));
    assert_eq!(compacted_through(&p.catalogue), BTreeMap::from([(0, 10)]));
}

#[test]
fn a_rebuild_that_lost_the_listing_keeps_the_withdrawal() {
    let h = history(vec![]);
    let p = rebuilt(&h, &[SEALED]);
    assert_withdrawn(&p.catalogue, "listing corrupt");
    assert_eq!(p.catalogue.file(seg_ref(2)).unwrap().description, two());
    assert!(p.catalogue.id_floor(1) >= 2);
}

#[test]
fn a_rebuild_that_lost_a_covering_loss_states_it_again_over_the_whole_range() {
    let mut h = history(vec![]);
    for corrupt in [
        vec![LOST_HEAD],
        vec![LOST_TAIL],
        vec![LOST_HEAD, LOST_TAIL],
        vec![SEALED, LOST_TAIL],
    ] {
        for scanned in [vec![gap_over_two()], vec![]] {
            let what = format!("{corrupt:?}, scanned: {}", !scanned.is_empty());
            h.losses = scanned;
            assert_withdrawn(&rebuilt(&h, &corrupt).catalogue, &what);
        }
    }
    let p = rebuilt(&h, &[LOST_TAIL]);
    assert_eq!(losses(&p.catalogue), [(11, 11, 14), (15, 15, 20)]);
    let l = p.catalogue.loss((0, 15)).unwrap().log.as_ref().unwrap();
    assert_eq!((l.cause, l.file_id), (LossCause::Unknown, 2));
    assert_eq!(p.rebuild_record().unwrap().losses_restated, 1);
    assert_eq!(p.rebuild_record().unwrap().identities_rebuilt, 0);
    let p = rebuilt(&h, &[LOST_HEAD, LOST_TAIL]);
    assert_eq!(losses(&p.catalogue), [(11, 11, 20)]);
    assert_eq!(p.rebuild_record().unwrap().identities_rebuilt, 1);
}

#[test]
fn an_acknowledged_loss_of_a_withdrawn_segment_is_stated_again_under_its_identity() {
    let mut h = history(vec![acknowledge(15, 20)]);
    for scanned in [vec![gap_over_two()], vec![]] {
        h.losses = scanned;
        let p = rebuilt(&h, &[LOST_TAIL]);
        assert_withdrawn(&p.catalogue, "acknowledged");
        assert_eq!(losses(&p.catalogue), [(11, 11, 14), (15, 15, 20)]);
        assert!(p.catalogue.loss((0, 15)).unwrap().acknowledged);
        assert!(!p.catalogue.loss((0, 11)).unwrap().acknowledged);
    }
}

/// The record that widened a loss is corrupt: it is widened again from the acknowledgement, with the cause of the
/// valid record and no byte span (`spec.md` §7 Manifest step 3, Q-9870).
#[test]
fn a_restated_loss_extends_the_valid_record_of_its_identity_and_repeats_its_cause() {
    let mut wider = lost(15, 15, 20, LossCause::Corruption, true);
    wider.file_id = 2;
    let mut h = history(vec![Body::LostRange(wider), acknowledge(15, 20)]);
    h.records[LOST_TAIL].body = loss(15, 17);
    let withdrawal = h.records[WITHDRAWN].body.clone();
    h.records[WITHDRAWN].body = std::mem::replace(&mut h.records[WITHDRAWN + 1].body, withdrawal);
    h.losses = vec![];
    let p = rebuilt(&h, &[WITHDRAWN]);
    assert_withdrawn(&p.catalogue, "widened");
    assert_eq!(losses(&p.catalogue), [(11, 11, 14), (15, 15, 20)]);
    let l = p.catalogue.loss((0, 15)).unwrap();
    assert!(l.acknowledged);
    let l = l.latest();
    assert_eq!(
        (l.extends, l.cause, l.offset, l.length),
        (true, LossCause::Corruption, 0, 0)
    );
}

#[test]
fn a_scanned_gap_wider_than_the_withdrawn_segment_widens_no_loss_where_each_part_is_recorded() {
    let mut h = history(vec![loss(21, 25), Body::Empty]);
    h.losses[0].last = (0, 25);
    let p = rebuilt(&h, &[WITHDRAWN + 2]);
    assert_withdrawn(&p.catalogue, "a wider gap");
    assert_eq!(
        losses(&p.catalogue),
        [(11, 11, 14), (15, 15, 20), (21, 21, 25)]
    );
    assert_eq!(p.rebuild_record().unwrap().losses_restated, 0);
}

#[test]
fn a_scanned_gap_of_two_generations_over_a_withdrawn_segment_is_recorded() {
    let mut above = lost(0, 0, 9, LossCause::Corruption, false);
    (above.identity.0, above.first.0, above.last.0) = (1, 1, 1);
    let mut h = history(vec![Body::LostRange(above), Body::Empty]);
    h.losses[0].last = (1, 3);
    let p = rebuilt(&h, &[WITHDRAWN + 2]);
    assert_withdrawn(&p.catalogue, "two generations");
    assert_eq!(p.rebuild_record().unwrap().losses_restated, 1);
}

/// Q-13093: the segment is never listed again, so its loss is not opened again.
#[test]
fn a_rebuild_states_no_loss_again_over_a_withdrawn_segment_whose_loss_is_closed_as_restored() {
    let closing = Acknowledgement {
        losses: vec![AckedLoss {
            identity: (0, 15),
            first: (0, 15),
            last: (0, 20),
        }],
        outcome: Some(OUTCOME_RESTORED),
        restored: Some(6),
        ..Acknowledgement::default()
    };
    let mut h = history(vec![Body::Acknowledgement(closing), Body::Empty]);
    for scanned in [vec![gap_over_two()], vec![]] {
        h.losses = scanned;
        let p = rebuilt(&h, &[WITHDRAWN + 2]);
        assert!(p.catalogue.is_withdrawn(seg_ref(2)));
        assert_eq!(losses(&p.catalogue), [(11, 11, 14), (15, 15, 20)]);
        assert_eq!(p.rebuild_record().unwrap().losses_restated, 0);
        assert!(p.catalogue.loss((0, 15)).unwrap().acknowledged);
    }
}

#[test]
fn a_loss_ending_on_the_first_position_of_a_withdrawn_segment_is_not_stated_again() {
    let mut h = history(vec![loss(5, 11)]);
    h.losses = vec![];
    let p = rebuilt(&h, &[LOST_HEAD, LOST_TAIL]);
    assert_withdrawn(&p.catalogue, "a loss from below");
    assert_eq!(losses(&p.catalogue), [(5, 5, 11), (12, 12, 20)]);
}

/// A segment rebuilt in place, then lost whole: the losses beyond its new range are found by its older description.
#[test]
fn an_acknowledged_loss_cut_off_by_a_rebuild_in_place_is_stated_again() {
    let short = segment(2, 11, 14);
    let bodies = vec![
        Body::Sealed(vec![segment(1, 1, 10), two(), segment(3, 21, 30)]),
        loss(15, 20),
        Body::Acknowledgement(Acknowledgement {
            outcome: Some(OUTCOME_REBUILT_IN_PLACE),
            restated: Some(Restated {
                restatement: 1,
                description: short.clone(),
            }),
            ..Acknowledgement::default()
        }),
        loss(11, 14),
        acknowledge(15, 20),
        withdraw(short),
        Body::Empty,
    ];
    let mut h = history(vec![]);
    h.losses = vec![];
    h.records = bodies
        .into_iter()
        .zip(1u64..)
        .map(|(b, e)| Record::new(e, 0, T0 + e as i64, b))
        .collect();
    let p = rebuilt(&h, &[1]);
    assert!(p.catalogue.is_withdrawn(seg_ref(2)));
    assert_eq!(losses(&p.catalogue), [(11, 11, 14), (15, 15, 20)]);
}

/// Outputs of a run stopped before its publish record, over segments 1 and 2, and a merge of one of them.
#[test]
fn an_unnamed_output_naming_a_withdrawn_segment_is_held_not_published() {
    let inputs = [seg_ref(1), seg_ref(2)];
    let a = compacted(100, FileClass::Current, (1, 10), &inputs);
    let b = compacted(101, FileClass::Revision, (1, 10), &inputs);
    let m = compacted(102, FileClass::Current, (1, 10), &[a.file_ref()]);
    let clean = compacted(103, FileClass::Current, (21, 30), &[seg_ref(3)]);
    let mut h = history(vec![Body::Empty]);
    h.files
        .extend([&a, &b, &m, &clean].map(|d| local(d, Place::Hot)));
    for bad in [BTreeSet::new(), [a.file_ref()].into()] {
        let (_, img) = image_with_corrupt(&h, &[WITHDRAWN + 1]);
        let p = plan(&input(&img, &h), &FakeVerifier { bad }).unwrap();
        assert_eq!(p.held, [a.file_ref(), b.file_ref(), m.file_ref()]);
        assert!(p.discard.is_empty());
        assert_withdrawn_beside(&p.catalogue, &clean);
    }
}

fn assert_withdrawn_beside(c: &Catalogue, published: &FileDescription) {
    assert!(c.is_withdrawn(seg_ref(2)));
    assert_eq!(
        live(c),
        [seg_ref(1), seg_ref(3), published.file_ref()].into()
    );
}

#[test]
fn a_late_copy_of_the_withdrawal_or_of_a_record_about_the_segment_leaves_it_withdrawn() {
    let h = history(vec![]);
    for i in [SEALED, QUARANTINED, COPIED, LOST_HEAD, LOST_TAIL, WITHDRAWN] {
        let (bytes, img) = image_with_corrupt(&h, &[i]);
        let fs = fs_with(&bytes);
        let (mut app, _) = rebuild_manifest(
            &fs,
            &dir(),
            STORE_ID,
            state(&h),
            &FakeVerifier::default(),
            Finality::Provisional,
            NOW,
        )
        .unwrap();
        assert_eq!(app.catalogue().is_withdrawn(seg_ref(2)), i != WITHDRAWN);
        let copy = Answer::Holds(h.records[i].encode().unwrap());
        let after = resolve(&mut app, gap(&img.corrupt[0]), &copy, &Answer::Unreachable).unwrap();
        assert!(matches!(after, RebuildState::Final { .. }), "record {i}");
        assert_withdrawn(app.catalogue(), &format!("record {i}"));
        let bytes = read_all(&fs, &manifest_path());
        let back = read(&bytes, &STORE_ID).unwrap();
        assert_withdrawn(
            &Catalogue::replay(back.records()).unwrap(),
            &format!("record {i} read back"),
        );
    }
}

/// Q-13091: with the outcome 6 between them corrupt, the listing and the withdrawal describe two files.
#[test]
fn a_rebuild_that_lost_the_rebuild_in_place_of_a_withdrawn_segment_is_refused() {
    let short = segment(2, 11, 14);
    let bodies = vec![
        Body::Sealed(vec![segment(1, 1, 10), two(), segment(3, 21, 30)]),
        loss(15, 20),
        Body::Acknowledgement(Acknowledgement {
            outcome: Some(OUTCOME_REBUILT_IN_PLACE),
            restated: Some(Restated {
                restatement: 1,
                description: short.clone(),
            }),
            ..Acknowledgement::default()
        }),
        loss(11, 14),
        withdraw(short),
        Body::Empty,
    ];
    let mut h = history(vec![]);
    h.records = bodies
        .into_iter()
        .zip(1u64..)
        .map(|(b, e)| Record::new(e, 0, T0 + e as i64, b))
        .collect();
    assert!(rebuilt(&h, &[1]).catalogue.is_withdrawn(seg_ref(2)));
    let (_, img) = image_with_corrupt(&h, &[2]);
    let refused = plan(&input(&img, &h), &FakeVerifier::default());
    assert!(refused.is_err());
}
