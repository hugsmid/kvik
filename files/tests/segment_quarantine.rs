//! Premises of the segment repair steps over the catalogue: a quarantine record naming a log segment, and a
//! segment listed again by a sealed record (Q-10501, Q-10502).

mod support;

use kvik_files::catalogue::{Catalogue, CatalogueError};
use kvik_files::damage::Damaged;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{Body, Record};
use support::*;

fn quarantine(d: &kvik_files::desc::FileDescription) -> Body {
    Quarantine {
        file: d.clone(),
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    }
    .to_body()
}

#[test]
fn a_quarantine_record_naming_a_listed_segment_is_accepted_and_holds_it_as_damaged() {
    let s = segment(1, 1, 10);
    let c = Catalogue::replay(&[
        Record::new(1, 0, T0, Body::Sealed(vec![s.clone(), segment(2, 11, 20)])),
        Record::new(2, 0, T0, quarantine(&s)),
    ])
    .unwrap();
    assert_eq!(c.quarantined().get(&s.file_ref()), Some(&2));
    assert!(c.file(s.file_ref()).is_some_and(|e| e.is_live()));
    assert!(c.damaged_on_hot(s.file_ref()));
    let d = Damaged::of([], &c);
    assert!(d.contains(&s.file_ref()));
    assert!(!d.contains(&segment(2, 11, 20).file_ref()));
}

#[test]
fn a_quarantine_record_naming_an_unlisted_segment_is_accepted_as_a_finding_of_no_file() {
    let s = segment(1, 1, 10);
    let mut c = Catalogue::new();
    c.apply(&Record::new(1, 0, T0, quarantine(&s))).unwrap();
    assert!(c.file(s.file_ref()).is_none());
    assert_eq!(c.quarantined().get(&s.file_ref()), Some(&1));
    assert!(Damaged::of([], &c).contains(&s.file_ref()));
}

#[test]
fn a_segment_sealed_again_with_another_hash_is_refused_and_the_same_one_changes_nothing() {
    let s = segment(1, 1, 10);
    let mut c = Catalogue::replay(&[Record::new(1, 0, T0, Body::Sealed(vec![s.clone()]))]).unwrap();
    c.apply(&Record::new(2, 0, T0, Body::Sealed(vec![s.clone()])))
        .unwrap();
    assert_eq!(c.file(s.file_ref()).unwrap().description, s);
    let mut rebuilt = s.clone();
    rebuilt.hash = [7; 32];
    assert!(matches!(
        c.apply(&Record::new(3, 0, T0, Body::Sealed(vec![rebuilt]))),
        Err(CatalogueError::Conflict(_))
    ));
    assert_eq!(c.file(s.file_ref()).unwrap().description.hash, s.hash);
}

/// P-9 (self-repair design, Amendment 2): of the outcomes before the rebuild in place, 4 and 5 clear a reason-1
/// finding on a log segment in the fold and 3 sees it only; the writer refuses 4 for a segment.
#[test]
fn outcomes_4_and_5_clear_a_segment_finding_and_3_only_sees_it() {
    use kvik_files::corruption::Corruption;
    use kvik_files::record::{
        Acknowledgement, OUTCOME_FROM_COPY, OUTCOME_OPERATOR, OUTCOME_READS_CLEAN,
    };
    let s = segment(1, 1, 10);
    let finding = Corruption::File {
        file: s.file_ref(),
        epoch: 2,
    };
    let ack = |o: u8| {
        Record::new(
            3,
            0,
            T0,
            Body::Acknowledgement(Acknowledgement {
                outcome: Some(o),
                seen: vec![finding],
                ..Default::default()
            }),
        )
    };
    let cleared: Vec<(u8, bool)> = [OUTCOME_OPERATOR, OUTCOME_READS_CLEAN, OUTCOME_FROM_COPY]
        .into_iter()
        .map(|o| {
            let c = Catalogue::replay(&[
                Record::new(1, 0, T0, Body::Sealed(vec![s.clone()])),
                Record::new(2, 0, T0, quarantine(&s)),
                ack(o),
            ])
            .unwrap();
            (o, !c.damaged_on_hot(s.file_ref()))
        })
        .collect();
    assert_eq!(cleared, vec![(3, false), (4, true), (5, true)]);
    assert!(ack(OUTCOME_READS_CLEAN).encode().is_err());
    assert!(ack(OUTCOME_FROM_COPY).encode().is_ok());
}
