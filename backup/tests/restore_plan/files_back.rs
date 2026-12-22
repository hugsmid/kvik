//! A restore from a store where a file recorded lost was listed again (Q-12876, Q-12878).

use super::*;

/// A file listed again after its loss (Q-12876) is no loss in the restored store, which would withhold its rows, and
/// its closing record goes with it, as it would close a later loss of that identity (Q-12878).
#[test]
fn a_restore_carries_no_file_loss_for_a_file_that_is_back() {
    let mut h = with_file_losses();
    let c7 = catalogue(&h.records())
        .file(FileRef {
            kind: kind::COMPACTED,
            file_id: 7,
        })
        .unwrap()
        .description
        .clone();
    let publish = |published: &[&FileDescription], retired: &[&FileDescription]| {
        Body::Publish(kvik_files::record::Publish {
            published: published.iter().map(|d| (*d).clone()).collect(),
            retired: retired.iter().map(|d| (*d).clone()).collect(),
            ..Default::default()
        })
    };
    h.push(publish(&[], &[&c7]));
    let files = |h: &History| {
        let p = plan_of(h);
        let ids: Vec<u64> = p.record.file_losses.iter().map(|l| l.file_id).collect();
        (ids, p.record.acknowledgements.len())
    };
    assert_eq!(files(&h), (vec![7, 8], 1));
    h.push(publish(&[&c7], &[]))
        .push(Body::Acknowledgement(Acknowledgement {
            outcome: Some(1),
            restored: Some(4),
            losses: vec![AckedLoss {
                identity: (0, 3),
                first: (0, 3),
                last: (0, 6),
            }],
            ..Default::default()
        }));
    assert!(catalogue(&h.records()).loss((0, 3)).unwrap().acknowledged);
    assert_eq!(files(&h), (vec![8], 1), "the operator's entry alone");
    let dst = restored(&plan_of(&h));
    assert!(dst.loss((0, 3)).is_none());
    assert!(dst.acknowledged_ranges().all(|(id, ..)| id == (0, 12)));
}

/// Under a file listed again no loss says why the copied log has a gap, so the restored log ends before it.
#[test]
fn a_loss_whose_file_is_back_covers_no_gap_in_the_copied_log() {
    let d = FileDescription {
        kind: kind::COMPACTED,
        class: FileClass::Current,
        ..seg(0, 7, 11, 20)
    };
    let publish = |published: Vec<FileDescription>, retired: Vec<FileDescription>| {
        Body::Publish(kvik_files::record::Publish {
            published,
            retired,
            ..Default::default()
        })
    };
    let mut h = History::new(0);
    h.seal(seg(0, 1, 1, 10))
        .copy(1)
        .push(publish(vec![d.clone()], Vec::new()))
        .seal(seg(0, 3, 21, 30))
        .copy(3)
        .push(Body::LostRange(file_loss((0, 11), (0, 20), 7)))
        .push(publish(Vec::new(), vec![d.clone()]));
    assert_eq!(plan_of(&h).record.restored_end, (0, 30));
    h.push(publish(vec![d], Vec::new()));
    let p = plan_of(&h);
    assert_eq!(p.record.restored_end, (0, 10));
    assert!(p.record.file_losses.is_empty());
}
