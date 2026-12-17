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

#[test]
fn a_bucket_loss_finding_offers_no_repair() {
    let r = listed_store("repair-bucket");
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    to_publish(&r, &mut job);
    job.step();
    let f = live_of(&r, &w, kind::COMPACTED);
    quarantine(&slot, &f, QReason::LostInBucket);
    let c = r.catalogue(&w.store_id);
    assert!(job.repair_due(&c).is_none(), "Q-10751: no repair offered");
    assert!(!job.holds(&c, f.file_ref()), "Q-10751: not held as damaged");
    for _ in 0..200 {
        if job.next() == Next::Idle {
            break;
        }
        job.step();
        if let State::Publish(_, retired) = &job.state {
            assert!(!retired.iter().any(|d| d.file_ref() == f.file_ref()));
        }
    }
    assert!(!job.repairs_tried.contains(&f.file_ref()));
    w.shutdown().unwrap();
}

#[test]
fn a_mark_on_a_file_with_only_a_bucket_finding_is_recorded() {
    let r = listed_store("marks-recorded");
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    to_publish(&r, &mut job);
    job.step();
    let f = live_of(&r, &w, kind::COMPACTED);
    quarantine(&slot, &f, QReason::LostInBucket);
    job.latch
        .mark_damaged((f.generation, f.file_id), "found".into());
    job.quarantine(&mut drive_slot(&slot));
    assert!(
        r.catalogue(&w.store_id).damaged_on_hot(f.file_ref()),
        "Q-10500: a restart gives the mark back"
    );
    w.shutdown().unwrap();
}

#[test]
fn a_file_marked_in_this_run_is_held_and_offered_a_repair_before_its_record() {
    let r = listed_store("marks-in-run");
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    to_publish(&r, &mut job);
    job.step();
    let f = live_of(&r, &w, kind::COMPACTED);
    job.latch
        .mark_damaged((f.generation, f.file_id), "found".into());
    assert!(job.holds(&r.catalogue(&w.store_id), f.file_ref()));
    quarantine(&slot, &f, QReason::LostInBucket);
    assert!(job.repair_due(&r.catalogue(&w.store_id)).is_some());
    w.shutdown().unwrap();
}
