use super::*;
use crate::desc::FileClass;
use crate::record::{AckedLoss, Acknowledgement, Publish};
use kvik_log::manifest::LostRange;

fn segment(file_id: u64) -> FileDescription {
    FileDescription {
        kind: kind::LOG_SEGMENT,
        class: FileClass::None,
        generation: 0,
        file_id,
        range: Some(((0, 1), (0, 9))),
        hash: [3; 32],
        inputs: Vec::new(),
    }
}

#[test]
fn record_copy_sets_the_deep_copy_and_marks_the_tier_verified() {
    let mut c = Catalogue::new();
    c.apply(&Record::new(2, 0, 0, Body::Sealed(vec![segment(1)])))
        .unwrap();
    let f = segment(1).file_ref();
    assert_eq!(c.file(f).unwrap().deep, None);
    let copy = DeepCopy {
        size: 100,
        sha256: [4; 32],
        restatement: 0,
    };
    c.record_copy(f, Tier::Deep, copy.clone(), 3);
    c.record_copy(f, Tier::Deep, copy.clone(), 4);
    let e = c.file(f).unwrap();
    assert_eq!(e.deep, Some(copy.clone()));
    assert!(e.verified.contains(&Tier::Deep));
    assert_eq!(e.deep_verified_at, Some(3));
    let absent = segment(2).file_ref();
    c.record_copy(absent, Tier::Deep, copy, 5);
    assert!(c.file(absent).is_none());
}

fn copy(file_id: u64, carried: bool, epoch: u64) -> Record {
    let c = CopyVerified {
        file: segment(file_id),
        tier: Tier::Deep,
        copy: DeepCopy {
            size: 10 + file_id,
            sha256: [file_id as u8; 32],
            restatement: 0,
        },
    };
    let mut r = Record::new(epoch, 0, 0, c.to_body());
    r.old_epoch = carried.then_some(epoch - 1);
    r
}

#[test]
fn a_copy_verified_record_sets_the_copy_and_marks_deep_verified() {
    let c = Catalogue::replay(&[
        Record::new(2, 0, 0, Body::Sealed(vec![segment(1)])),
        copy(1, false, 3),
    ])
    .unwrap();
    let e = c.file(segment(1).file_ref()).unwrap();
    assert_eq!(e.deep.as_ref().map(|d| d.size), Some(11));
    assert!(e.verified.contains(&Tier::Deep));
    assert_eq!(e.deep_verified_at, Some(3));
}

#[test]
fn q280_a_carried_copy_verified_record_sets_the_copy_but_no_verified_mark() {
    let rebuild = Record::new(10, 0, 0, Body::Rebuild(Rebuild::default()));
    let mut sealed = Record::new(11, 0, 0, Body::Sealed(vec![segment(1)]));
    sealed.old_epoch = Some(2);
    let c = Catalogue::replay(&[rebuild, sealed, copy(1, true, 12)]).unwrap();
    let e = c.file(segment(1).file_ref()).unwrap();
    assert_eq!(e.deep.as_ref().map(|d| d.size), Some(11));
    assert!(e.verified.is_empty());
    assert_eq!(e.deep_verified_at, None);
    let mut c = c;
    c.apply(&copy(1, false, 13)).unwrap();
    let e = c.file(segment(1).file_ref()).unwrap();
    assert!(e.verified.contains(&Tier::Deep));
    assert_eq!(e.deep_verified_at, Some(13));
}

#[test]
fn a_rebuild_record_clears_verified_but_keeps_the_copy() {
    let mut c = Catalogue::replay(&[
        Record::new(2, 0, 0, Body::Sealed(vec![segment(1)])),
        copy(1, false, 3),
    ])
    .unwrap();
    c.apply(&Record::new(4, 0, 0, Body::Rebuild(Rebuild::default())))
        .unwrap();
    let e = c.file(segment(1).file_ref()).unwrap();
    assert!(e.verified.is_empty());
    assert!(e.deep.is_some());
    assert_eq!(e.deep_verified_at, None);
    c.apply(&copy(1, false, 5)).unwrap();
    assert_eq!(
        c.file(segment(1).file_ref()).unwrap().deep_verified_at,
        Some(5)
    );
}

#[test]
fn a_restatement_ends_the_copys_epoch_and_the_next_copy_sets_its_own() {
    let mut c = Catalogue::replay(&[
        Record::new(2, 0, 0, Body::Sealed(vec![segment(1)])),
        copy(1, false, 3),
    ])
    .unwrap();
    let mut description = segment(1);
    description.hash = [9; 32];
    let f = description.file_ref();
    let six = Acknowledgement {
        outcome: Some(crate::record::OUTCOME_REBUILT_IN_PLACE),
        restated: Some(crate::record::Restated {
            restatement: 1,
            description: description.clone(),
        }),
        ..Acknowledgement::default()
    };
    c.apply(&Record::new(4, 0, 0, Body::Acknowledgement(six)))
        .unwrap();
    assert_eq!(c.file(f).unwrap().deep_verified_at, None);
    let again = CopyVerified {
        file: description,
        tier: Tier::Deep,
        copy: DeepCopy {
            size: 11,
            sha256: [5; 32],
            restatement: 1,
        },
    };
    c.apply(&Record::new(5, 0, 0, again.to_body())).unwrap();
    assert_eq!(c.file(f).unwrap().deep_verified_at, Some(5));
}

#[test]
fn q281_a_copy_verified_record_describing_a_file_otherwise_is_refused() {
    let mut c = Catalogue::replay(&[Record::new(2, 0, 0, Body::Sealed(vec![segment(1)]))]).unwrap();
    let mut other = segment(1);
    other.hash = [9; 32];
    let r = Record::new(
        3,
        0,
        0,
        CopyVerified {
            file: other,
            tier: Tier::Deep,
            copy: DeepCopy {
                size: 1,
                sha256: [0; 32],
                restatement: 0,
            },
        }
        .to_body(),
    );
    assert_eq!(
        c.apply(&r),
        Err(CatalogueError::Conflict(segment(1).file_ref()))
    );
    assert!(c.file(segment(1).file_ref()).unwrap().deep.is_none());
}

fn lost(identity: RecordPosition, last: RecordPosition) -> LostRange {
    LostRange {
        positions: None,
        identity,
        first: identity,
        last,
        file_id: 1,
        offset: 0,
        length: 10,
        cause: LossCause::Corruption,
        boot_id: [1; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    }
}

fn restore_record() -> RestoreRecord {
    use crate::restore::RestoredFile;
    use kvik_log::mark::ResetStamp;
    RestoreRecord {
        file_losses: Vec::new(),
        file_loss_acks: Vec::new(),
        log_loss_acks: Vec::new(),
        generation: 1,
        stamp: ResetStamp {
            sequence: 1,
            nonce: 7,
        },
        source_generation: 0,
        restored_end: (0, 9),
        carried_ends: Vec::new(),
        losses: vec![lost((0, 4), (0, 5))],
        acknowledgements: vec![AckedLoss {
            identity: (0, 4),
            first: (0, 4),
            last: (0, 5),
        }],
        entry_losses: Vec::new(),
        files: vec![RestoredFile {
            description: segment(1),
            tier: Tier::Hot,
            copy: DeepCopy {
                size: 50,
                sha256: [6; 32],
                restatement: 0,
            },
        }],
        drill: false,
    }
}

#[test]
fn a_restore_record_with_no_files_alone_is_a_backup() {
    assert!(!Catalogue::default().has_backup());
    let mut rr = restore_record();
    rr.files.clear();
    let c = Catalogue::replay(&[Record::new(1, 1, 0, rr.to_body())]).unwrap();
    assert!(c.files().all(|e| e.deep.is_none()));
    assert!(c.has_backup());
}

#[test]
fn a_restore_record_enters_its_files_copies_losses_and_acknowledgements() {
    let rr = restore_record();
    let c = Catalogue::replay(&[Record::new(1, 1, 0, rr.to_body())]).unwrap();
    assert_eq!(c.restores(), std::slice::from_ref(&rr));
    let e = c.file(segment(1).file_ref()).unwrap();
    assert_eq!(e.published, Some(1));
    assert_eq!(e.tier, Tier::Hot);
    assert_eq!(e.deep, Some(rr.files[0].copy.clone()));
    assert!(e.verified.contains(&Tier::Deep));
    assert_eq!(e.deep_verified_at, Some(1));
    let l = c.loss((0, 4)).unwrap();
    assert_eq!(l.log.as_ref(), Some(&rr.losses[0]));
    assert!(l.acknowledged);
    assert_eq!(c.generation(), 1);
}

#[test]
fn a_carried_restore_record_gives_copies_but_no_verified_mark() {
    let rr = restore_record();
    let carried = Record {
        old_epoch: Some(1),
        ..Record::new(2, 1, 0, rr.to_body())
    };
    let c = Catalogue::replay(&[
        Record::new(1, 1, 0, Body::Rebuild(Rebuild::default())),
        carried,
    ])
    .unwrap();
    let e = c.file(segment(1).file_ref()).unwrap();
    assert_eq!(e.deep, Some(rr.files[0].copy.clone()));
    assert!(e.verified.is_empty());
    assert_eq!(e.deep_verified_at, None);
    assert_eq!(c.restores().len(), 1);
}

#[test]
fn a_restore_record_of_another_generation_or_a_second_one_is_refused() {
    let rr = restore_record();
    let mut c = Catalogue::new();
    assert!(matches!(
        c.apply(&Record::new(1, 2, 0, rr.to_body())),
        Err(CatalogueError::Restore(RecordError::Invalid(_)))
    ));
    c.apply(&Record::new(1, 1, 0, rr.to_body())).unwrap();
    assert!(matches!(
        c.apply(&Record::new(2, 1, 0, rr.to_body())),
        Err(CatalogueError::Restore(RecordError::Invalid(_)))
    ));
    let carried = Record {
        old_epoch: Some(1),
        ..Record::new(2, 1, 0, rr.to_body())
    };
    c.apply(&carried).unwrap();
}

#[test]
fn a_restore_record_that_does_not_decode_or_contradicts_is_refused_and_changes_nothing() {
    let mut c = Catalogue::new();
    let bad = Body::Other {
        record_type: record_type::RESTORE,
        skippable: false,
        fields: vec![(1, vec![0; 12])],
    };
    assert!(matches!(
        c.apply(&Record::new(1, 1, 0, bad)),
        Err(CatalogueError::Restore(RecordError::Invalid(_)))
    ));
    let mut other = segment(1);
    other.hash = [9; 32];
    c.apply(&Record::new(1, 1, 0, Body::Sealed(vec![other])))
        .unwrap();
    let before = c.clone();
    assert_eq!(
        c.apply(&Record::new(2, 1, 0, restore_record().to_body())),
        Err(CatalogueError::Conflict(segment(1).file_ref()))
    );
    assert_eq!(c, before);
}

/// Compacted file `id` made from the compacted files of `inputs`.
fn merged(id: u64, inputs: &[u64]) -> FileDescription {
    FileDescription {
        kind: kind::COMPACTED,
        file_id: id,
        inputs: inputs
            .iter()
            .map(|i| FileRef {
                kind: kind::COMPACTED,
                file_id: *i,
            })
            .collect(),
        ..segment(id)
    }
}

/// The first live file, not retired by the record, that names a file the record publishes: a scan of every file.
fn scanned(
    c: &Catalogue,
    published: &[FileDescription],
    retired: &[FileDescription],
) -> Option<(FileRef, FileRef)> {
    published.iter().find_map(|d| {
        c.files()
            .filter(|e| e.is_live() && !retired.contains(&e.description))
            .find(|e| e.description.inputs.contains(&d.file_ref()))
            .map(|e| (e.description.file_ref(), d.file_ref()))
    })
}

proptest::proptest! {
    /// Spec §10 invariant 14, a file published after one that names it: the index finds what a scan of every file does.
    #[test]
    fn a_file_named_by_a_live_one_is_found_as_a_scan_finds_it(
        inputs in proptest::collection::vec(proptest::collection::btree_set(0u64..8, 0..3), 8),
        steps in proptest::collection::vec(
            (proptest::collection::btree_set(0u64..8, 1..3), proptest::collection::btree_set(0u64..8, 0..3)),
            1..12,
        ),
    ) {
        let of = |ids: &std::collections::BTreeSet<u64>| -> Vec<FileDescription> {
            ids.iter()
                .map(|i| {
                    let named: Vec<u64> = inputs[*i as usize].iter().copied().filter(|n| n != i).collect();
                    merged(*i, &named)
                })
                .collect()
        };
        let mut c = Catalogue::new();
        for (n, (published, retired)) in steps.iter().enumerate() {
            let (published, retired) = (of(published), of(retired));
            let got = c.check_publish(&published, &retired, retired.is_empty().then_some(false));
            let want = scanned(&c, &published, &retired);
            match &got {
                Ok(()) => proptest::prop_assert_eq!(want, None),
                Err(CatalogueError::InputStillLive { output, input })
                    if !published.iter().any(|d| d.file_ref() == *output) =>
                {
                    proptest::prop_assert_eq!(want, Some((*output, *input)));
                }
                Err(_) => {}
            }
            let body = Body::Publish(crate::record::Publish {
                left_out: Vec::new(),
                layouts: Vec::new(),
                published,
                retired,
            });
            let _ = c.apply(&Record::new(n as u64 + 1, 0, 0, body));
        }
    }
}

/// Every way a record enters a file: published, retired unlisted, sealed, restored.
#[test]
fn the_input_index_and_the_id_floors_equal_a_scan_however_a_file_was_entered() {
    let seg = |file_id| FileRef {
        kind: kind::LOG_SEGMENT,
        file_id,
    };
    let mut over = merged(90, &[]);
    over.inputs = vec![seg(3), seg(400)];
    let mut gone = merged(91, &[95]);
    gone.inputs.insert(0, seg(3));
    let mut rr = restore_record();
    rr.files[0].description = {
        let mut d = merged(92, &[300]);
        d.inputs.insert(0, seg(7));
        d.class = FileClass::Current;
        d
    };
    let bodies = [
        rr.to_body(),
        Body::Sealed(vec![segment(3)]),
        Body::Publish(Publish {
            published: vec![over],
            retired: vec![gone],
            layouts: Vec::new(),
            left_out: Vec::new(),
        }),
    ];
    let mut c = Catalogue::new();
    for (epoch, body) in (1..).zip(bodies) {
        c.apply(&Record::new(epoch, rr.generation, 0, body))
            .unwrap();
    }
    for k in [kind::LOG_SEGMENT, kind::COMPACTED] {
        for file_id in 0..=401 {
            let f = FileRef { kind: k, file_id };
            let scan: Vec<_> = c
                .files()
                .filter(|e| e.description.inputs.contains(&f))
                .map(|e| e.description.file_ref())
                .collect();
            assert_eq!(c.naming(f).collect::<Vec<_>>(), scan, "{f:?}");
        }
    }
    assert_eq!(c.id_floor(kind::LOG_SEGMENT), 400);
    assert_eq!(c.id_floor(kind::COMPACTED), 300);
}
