//! A manifest rebuild around a `0x24` outcome-6 record whose listing or own record is corrupt (self-repair A2.11;
//! Q-11840).

mod support;

use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::desc::FileDescription;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::rebuild::{Place, RebuildPlan, plan};
use kvik_files::record::{Acknowledgement, Body, OUTCOME_REBUILT_IN_PLACE, Record, Restated};
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::manifest::LossCause;
use support::rebuild::*;
use support::*;

fn cut() -> FileDescription {
    let mut d = segment(1, 1, 8);
    d.hash[30] = 1;
    d
}

fn six() -> Body {
    Body::Acknowledgement(Acknowledgement {
        outcome: Some(OUTCOME_REBUILT_IN_PLACE),
        restated: Some(Restated {
            restatement: 1,
            description: cut(),
        }),
        ..Acknowledgement::default()
    })
}

fn deep_copy(restatement: u32) -> Body {
    CopyVerified {
        file: cut(),
        tier: Tier::Deep,
        copy: DeepCopy {
            size: 1,
            sha256: cut().hash,
            restatement,
        },
    }
    .to_body()
}

/// Records 0 and 1 list segments 1 and 2, 2 is the tail loss, 3 is outcome 6, then `extra`.
fn history(extra: Vec<Body>) -> History {
    let s2 = segment(2, 11, 20);
    let mut b = vec![
        Body::Sealed(vec![segment(1, 1, 10)]),
        Body::Sealed(vec![s2.clone()]),
        Body::LostRange(lost(9, 9, 10, LossCause::Corruption, false)),
        six(),
    ];
    b.extend(extra);
    b.push(Body::Empty);
    b.push(Body::Empty);
    History {
        records: b
            .into_iter()
            .zip(1u64..)
            .map(|(b, e)| Record::new(e, 0, T0 + e as i64, b))
            .collect(),
        files: vec![local(&cut(), Place::Hot), local(&s2, Place::Hot)],
        losses: vec![],
        mark_file_id: 3,
    }
}

fn rebuilt(h: &History, corrupt: &[usize]) -> RebuildPlan {
    Catalogue::replay(&h.records).expect("the history folds");
    let (_, img) = image_with_corrupt(h, corrupt);
    plan(&input(&img, h), &FakeVerifier::default()).expect("the rebuild plans")
}

fn assert_restated(p: &RebuildPlan, restatement: u32) {
    let e = p.catalogue.file(seg_ref(1)).unwrap();
    assert_eq!(e.description, cut());
    assert_eq!(e.restatement, restatement);
    assert!(e.is_live());
}

#[test]
fn a_rebuild_with_nothing_lost_keeps_the_restatement() {
    assert_restated(&rebuilt(&history(vec![]), &[]), 1);
}

#[test]
fn a_rebuild_with_the_listing_lost_keeps_the_restatement() {
    assert_restated(&rebuilt(&history(vec![]), &[0]), 1);
    assert_restated(&rebuilt(&history(vec![deep_copy(1)]), &[0]), 1);
}

#[test]
fn a_rebuild_with_the_restatement_lost_carries_the_later_copy_record() {
    let p = rebuilt(&history(vec![deep_copy(1)]), &[3]);
    assert_restated(&p, 1);
    assert!(p.catalogue.file(seg_ref(1)).unwrap().deep.is_some());
}

#[test]
fn a_restatement_lost_before_a_quarantine_record_takes_the_entrys_plus_one() {
    let q = Quarantine {
        file: cut(),
        reason: Reason::DamagedInDeep,
        copy_tried: CopyTried::None,
    }
    .to_body();
    assert_restated(&rebuilt(&history(vec![q]), &[3]), 1);
}

#[test]
fn a_restated_outcome_6_takes_the_carried_copy_records_restatement_and_no_old_epoch() {
    let mut h = history(vec![deep_copy(3)]);
    let Body::Acknowledgement(a) = &mut h.records[3].body else {
        panic!()
    };
    a.restated.as_mut().unwrap().restatement = 3;
    let p = rebuilt(&h, &[3]);
    assert_restated(&p, 3);
    let six = p
        .records
        .iter()
        .find(|r| matches!(&r.body, Body::Acknowledgement(a) if a.restated.is_some()))
        .unwrap();
    assert_eq!(six.old_epoch, None);
}

#[test]
fn a_restatement_lost_before_a_cold_copy_record_takes_the_entrys_plus_one() {
    let mut cold = CopyVerified::from_body(&deep_copy(1)).unwrap().unwrap();
    cold.tier = Tier::Cold;
    cold.copy.restatement = 0;
    assert_restated(&rebuilt(&history(vec![cold.to_body()]), &[3]), 1);
}

#[test]
fn a_carried_copy_record_at_the_entrys_restatement_restates_nothing() {
    let h = history(vec![deep_copy(0)]);
    let (_, img) = image_with_corrupt(&h, &[3]);
    assert!(plan(&input(&img, &h), &FakeVerifier::default()).is_err());
}
