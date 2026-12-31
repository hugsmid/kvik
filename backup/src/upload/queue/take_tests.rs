use std::collections::{BTreeMap, VecDeque};

use kvik_files::desc::FileClass;
use kvik_files::quarantine::CopyTried;
use kvik_files::residence::{RELEASED_DEEP, Residence};
use kvik_files::restore::{RestoreRecord, RestoredFile};
use kvik_files::tier::DeepCopy;
use kvik_log::mark::ResetStamp;

use super::super::reference::backed_up_through;
use super::*;
use crate::marker::Summary;

fn segment() -> FileDescription {
    FileDescription {
        kind: kind::LOG_SEGMENT,
        class: FileClass::None,
        generation: 0,
        file_id: 1,
        range: Some(((0, 1), (0, 9))),
        hash: [3; 32],
        inputs: Vec::new(),
    }
}

fn restore_body() -> Body {
    restore_record().to_body()
}

fn restore_record() -> RestoreRecord {
    RestoreRecord {
        generation: 1,
        stamp: ResetStamp {
            sequence: 1,
            nonce: 7,
        },
        source_generation: 0,
        restored_end: (0, 9),
        carried_ends: Vec::new(),
        losses: Vec::new(),
        acknowledgements: Vec::new(),
        entry_losses: Vec::new(),
        files: vec![RestoredFile {
            description: segment(),
            tier: Tier::Deep,
            copy: DeepCopy {
                restatement: 0,
                size: 100,
                sha256: [4; 32],
            },
        }],
        file_losses: Vec::new(),
        file_loss_acks: Vec::new(),
        log_loss_acks: Vec::new(),
        drill: false,
    }
}

fn record(epoch: u64, old_epoch: Option<u64>, body: Body) -> Record {
    Record {
        epoch,
        generation: 1,
        written_at: 1,
        old_epoch,
        body,
        ignorable: Vec::new(),
    }
}

fn cursor() -> Cursor {
    Cursor {
        uploaded: 0,
        scanned: 0,
        pending: VecDeque::new(),
        copied_at: BTreeMap::new(),
        summary: Summary::default(),
        marked: Summary::default(),
        next_marker: 1,
    }
}

fn snapshot(records: &[Record], verified: bool) -> Catalogue {
    let mut snap = Catalogue::new();
    for r in records {
        snap.apply(r).unwrap();
    }
    let f = segment().file_ref();
    assert_eq!(snap.file(f).is_some_and(copied), verified);
    snap
}

#[test]
fn q342_a_fresh_restore_record_counts_its_files_verified_in_deep_as_copied_at_its_epoch() {
    let records = [record(1, None, restore_body())];
    let snap = snapshot(&records, true);
    let mut c = cursor();
    take(&mut c, records.to_vec(), &snap);
    assert_eq!(c.copied_at.get(&segment().file_ref()), Some(&1));
}

#[test]
fn q342_a_fresh_restore_record_does_not_count_a_file_the_snapshot_shows_unverified() {
    let snap = snapshot(&[record(1, None, Body::Sealed(vec![segment()]))], false);
    let mut c = cursor();
    take(&mut c, vec![record(1, None, restore_body())], &snap);
    assert!(c.copied_at.is_empty());
}

#[test]
fn q342_a_carried_restore_record_does_not_count_its_files_as_copied() {
    let records = [
        record(1, None, restore_body()),
        record(2, None, Body::Empty),
    ];
    let snap = snapshot(&records, true);
    let mut c = cursor();
    take(&mut c, vec![record(2, Some(1), restore_body())], &snap);
    assert!(c.copied_at.is_empty());
}

#[test]
fn each_part_of_a_fresh_restore_record_counts_its_own_files_as_copied_at_its_epoch() {
    let mut r = restore_record();
    let mut second = r.files[0].clone();
    second.description.file_id = 2;
    second.description.range = Some(((0, 10), (0, 19)));
    r.files.push(second);
    let records: Vec<Record> = (1..)
        .zip(r.to_bodies(200))
        .map(|(e, b)| record(e, None, b))
        .collect();
    assert_eq!(records.len(), 2);
    let snap = snapshot(&records, true);
    let mut c = cursor();
    take(&mut c, records, &snap);
    let at: Vec<_> = c.copied_at.iter().map(|(f, e)| (f.file_id, *e)).collect();
    assert_eq!(at, [(1, 1), (2, 2)]);
    assert_eq!(c.pending.len(), 2);
}

#[test]
fn a_judged_copy_counts_as_neither_copied_nor_seen_until_a_later_copy_record() {
    let copy = CopyVerified {
        file: segment(),
        tier: Tier::Deep,
        copy: DeepCopy {
            restatement: 0,
            size: 100,
            sha256: [4; 32],
        },
    };
    let finding = Quarantine {
        file: segment(),
        reason: Reason::LostInBucket,
        copy_tried: kvik_files::quarantine::CopyTried::Deep,
    };
    let records = [
        record(1, None, Body::Sealed(vec![segment()])),
        record(2, None, copy.to_body()),
        record(3, None, finding.to_body()),
        record(4, None, copy.to_body()),
    ];
    let f = segment().file_ref();
    let snap = snapshot(&records, true);
    let mut c = cursor();
    let judged = take(&mut c, records[..3].to_vec(), &snap);
    assert_eq!((judged, c.copied_at.get(&f)), (BTreeSet::from([f]), None));
    let judged = take(&mut c, records[3..].to_vec(), &snap);
    assert_eq!((judged, c.copied_at.get(&f)), (BTreeSet::new(), Some(&4)));
    let mut c = cursor();
    let judged = take(&mut c, records.to_vec(), &snap);
    assert_eq!((judged, c.copied_at.get(&f)), (BTreeSet::new(), Some(&4)));
}

#[test]
fn a_released_segment_judged_lost_waits_for_its_own_record_though_its_holder_is_uploaded() {
    let holder = FileDescription {
        kind: kind::COMPACTED,
        class: FileClass::Current,
        file_id: 2,
        inputs: vec![segment().file_ref()],
        ..segment()
    };
    let publish = kvik_files::record::Publish {
        left_out: Vec::new(),
        layouts: Vec::new(),
        published: vec![holder.clone()],
        retired: Vec::new(),
    };
    let copy = CopyVerified {
        file: holder,
        tier: Tier::Deep,
        copy: DeepCopy {
            restatement: 0,
            size: 100,
            sha256: [4; 32],
        },
    };
    let released = Residence {
        segments: vec![segment()],
        residence: RELEASED_DEEP,
    };
    let finding = Quarantine {
        file: segment(),
        reason: Reason::LostInBucket,
        copy_tried: CopyTried::Deep,
    };
    let records = [
        record(1, None, Body::Publish(publish)),
        record(2, None, copy.to_body()),
        record(3, None, Body::Sealed(vec![segment()])),
        record(4, None, released.to_body()),
        record(5, None, finding.to_body()),
    ];
    let snap = snapshot(&records, false);
    let mut c = cursor();
    take(&mut c, records.to_vec(), &snap);
    for (uploaded, through) in [(1, None), (2, None), (3, Some((0, 9))), (5, Some((0, 9)))] {
        c.uploaded = uploaded;
        assert_eq!(
            backed_up_through(&c, &snap, |_| false),
            through,
            "{uploaded}"
        );
    }
}
