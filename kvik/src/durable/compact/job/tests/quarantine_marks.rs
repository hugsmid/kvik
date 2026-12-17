//! Which quarantine records the job's latch takes as local damage of a compacted file (Q-10500).

use std::collections::BTreeSet;

use kvik_files::quarantine::{CopyTried, Quarantine, Reason as QReason};

use super::*;

fn quarantine(
    slot: &Arc<super::super::super::super::manifest::Slot>,
    file: &FileDescription,
    reason: QReason,
) {
    let q = Quarantine {
        file: file.clone(),
        reason,
        copy_tried: CopyTried::None,
    };
    drive_slot(slot).append(q.to_body(), 1).unwrap();
}

fn live_of(r: &Rig, w: &Writer, k: u8) -> FileDescription {
    r.catalogue(&w.store_id)
        .live()
        .find(|e| e.description.kind == k)
        .unwrap()
        .description
        .clone()
}

fn marked_after_quarantine(
    job: &Compactor,
    slot: &Arc<super::super::super::super::manifest::Slot>,
) -> Vec<(u32, u64)> {
    job.quarantine(&mut drive_slot(slot));
    job.latch.damaged().into_iter().map(|(k, _)| k).collect()
}

#[test]
fn a_quarantined_segment_marks_no_compacted_file() {
    let r = listed_store("marks-segment");
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    to_publish(&r, &mut job);
    job.step();
    let seg = live_of(&r, &w, kind::LOG_SEGMENT);
    quarantine(&slot, &seg, QReason::DamagedOnHot);
    assert!(
        r.catalogue(&w.store_id)
            .quarantined()
            .contains_key(&seg.file_ref())
    );
    assert_eq!(marked_after_quarantine(&job, &slot), vec![]);
    w.shutdown().unwrap();
}

#[test]
fn a_bucket_loss_finding_marks_no_local_damage() {
    let r = listed_store("marks-bucket");
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    to_publish(&r, &mut job);
    job.step();
    let f = live_of(&r, &w, kind::COMPACTED);
    quarantine(&slot, &f, QReason::LostInBucket);
    assert_eq!(marked_after_quarantine(&job, &slot), vec![]);
    w.shutdown().unwrap();
}

#[test]
fn a_compacted_file_damaged_on_hot_is_marked_under_its_generation_and_id() {
    let r = listed_store("marks-hot");
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    to_publish(&r, &mut job);
    job.step();
    let f = live_of(&r, &w, kind::COMPACTED);
    quarantine(&slot, &f, QReason::LostInBucket);
    quarantine(&slot, &f, QReason::DamagedOnHot);
    assert_eq!(
        marked_after_quarantine(&job, &slot),
        vec![(f.generation, f.file_id)]
    );
    w.shutdown().unwrap();
}

#[test]
fn a_live_segment_and_a_live_compacted_file_can_share_a_file_id() {
    let r = listed_store("marks-alias");
    let w = r.open(Job::ListOnly);
    let (mut job, _slot) = by_hand(&r, &w, system());
    to_publish(&r, &mut job);
    job.step();
    let c = r.catalogue(&w.store_id);
    let ids = |k| -> BTreeSet<u64> {
        c.live()
            .filter(|e| e.description.kind == k)
            .map(|e| e.description.file_id)
            .collect()
    };
    let shared: Vec<u64> = ids(kind::LOG_SEGMENT)
        .intersection(&ids(kind::COMPACTED))
        .copied()
        .collect();
    assert!(!shared.is_empty(), "the two kinds number files apart");
    w.shutdown().unwrap();
}
