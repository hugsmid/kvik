//! A manifest rebuild around a rebuild in place (self-repair Amendment 2, A2.5; Q-10937): a carried finding follows
//! the file ref and takes the listed description, and an acknowledgement is restated by the loss's file.

mod support;

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileClass, FileDescription};
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::rebuild::{Place, plan};
use kvik_files::record::{
    AckedLoss, Acknowledgement, Body, OUTCOME_REBUILT_IN_PLACE, Publish, Record, Restated,
};
use kvik_files::residence::{RELEASED_NO_COPY, Residence};
use kvik_log::manifest::LossCause;
use support::rebuild::*;
use support::*;

/// Segment 1 rebuilt: its tail 9..10 cut, its bytes hashed anew.
fn cut() -> FileDescription {
    let mut d = segment(1, 1, 8);
    d.hash[30] = 1;
    d
}

fn in_order(bodies: Vec<Body>) -> Vec<Record> {
    bodies
        .into_iter()
        .zip(1u64..)
        .map(|(b, e)| Record::new(e, 0, T0 + e as i64, b))
        .collect()
}

fn quarantine(d: FileDescription) -> Body {
    Quarantine {
        file: d,
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    }
    .to_body()
}

fn tail_loss() -> Body {
    Body::LostRange(lost(9, 9, 10, LossCause::Corruption, false))
}

#[test]
fn a_rebuild_in_the_unrecorded_state_keeps_the_finding_on_the_file() {
    // C6: the rename is durable and outcome 6 is not; the manifest is rebuilt with `N` hashing to the new bytes.
    let s2 = segment(2, 11, 20);
    let h = History {
        records: in_order(vec![
            Body::Sealed(vec![segment(1, 1, 10), s2.clone()]),
            tail_loss(),
            quarantine(segment(1, 1, 10)),
            Body::Empty,
            Body::Empty,
        ]),
        files: vec![local(&cut(), Place::Hot), local(&s2, Place::Hot)],
        losses: vec![],
        mark_file_id: 3,
    };
    // The listing lost: listed as it hashes. The outcome-6 slot lost instead: listed as recorded, which is C6 again
    // and R6 appends it (A2.11). Either way the finding stays on the file.
    for (corrupt, listed) in [(0, cut()), (3, segment(1, 1, 10))] {
        let (_, img) = image_with_corrupt(&h, &[corrupt]);
        let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
        let e = p.catalogue.file(seg_ref(1)).unwrap();
        assert!(e.is_live());
        assert_eq!(e.description, listed, "corrupt {corrupt}");
        assert_eq!(
            p.catalogue.quarantined().get(&seg_ref(1)),
            Some(&3),
            "the finding stays on the file, corrupt {corrupt}"
        );
        assert_eq!(Catalogue::replay(&p.records).unwrap(), p.catalogue);
    }
}

#[test]
fn a_rebuild_keeps_the_acknowledgement_of_a_loss_in_a_cut_tail() {
    let comp = compacted(5, FileClass::Current, (1, 8), &[seg_ref(1)]);
    let s2 = segment(2, 11, 20);
    let h = History {
        records: in_order(vec![
            Body::Sealed(vec![segment(1, 1, 10), s2.clone()]),
            tail_loss(),
            Body::Acknowledgement(Acknowledgement {
                outcome: Some(OUTCOME_REBUILT_IN_PLACE),
                restated: Some(Restated {
                    restatement: 1,
                    description: cut(),
                }),
                ..Acknowledgement::default()
            }),
            Body::Acknowledgement(Acknowledgement {
                losses: vec![AckedLoss {
                    identity: (0, 9),
                    first: (0, 9),
                    last: (0, 10),
                }],
                ..Acknowledgement::default()
            }),
            Body::Publish(Publish {
                published: vec![comp.clone()],
                layouts: vec![layout_of(&comp)],
                ..Publish::default()
            }),
            Residence {
                segments: vec![cut()],
                residence: RELEASED_NO_COPY,
            }
            .to_body(),
            Body::Empty,
        ]),
        files: vec![local(&s2, Place::Hot), local(&comp, Place::Hot)],
        losses: vec![],
        mark_file_id: 3,
    };
    let before = Catalogue::replay(&h.records).unwrap();
    assert!(before.released().contains_key(&seg_ref(1)));
    assert!(before.loss((0, 9)).unwrap().acknowledged);
    // The loss's record is corrupt: the loss survives only in its acknowledgement.
    let (_, img) = image_with_corrupt(&h, &[1]);
    let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
    let l = p.catalogue.loss((0, 9)).expect("the loss is restated");
    assert!(l.acknowledged, "and stays acknowledged");
    assert_eq!(l.log.as_ref().unwrap().file_id, 1, "under the loss's file");
}
