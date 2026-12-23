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

/// A store whose one compacted file is live, and its job at the wait after the publish.
fn waiting(
    name: &str,
) -> (
    Rig,
    Arc<Writer>,
    Compactor,
    Arc<super::super::super::super::manifest::Slot>,
    FileDescription,
) {
    let r = listed_store(name);
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    to_publish(&r, &mut job);
    job.step();
    steps(&mut job);
    let f = live_of(&r, &w, kind::COMPACTED);
    (r, w, job, slot, f)
}

/// The steps the job takes to its next wait.
fn steps(job: &mut Compactor) -> usize {
    for n in 0..100 {
        if job.next() == Next::Idle {
            assert!(matches!(job.state, State::Wait { .. }));
            return n;
        }
        job.step();
    }
    panic!("the job spins");
}

/// Q-13112. The repair is taken as tried, so one plan is all the mark asks for.
#[test]
fn a_mark_ends_a_wait_once_and_is_recorded() {
    let (r, w, mut job, _slot, f) = waiting("marks-wake");
    job.repairs_tried.insert(f.file_ref());
    job.sleep_for_test();
    assert_eq!(steps(&mut job), 0);
    let key = (f.generation, f.file_id);
    assert!(job.latch.mark_damaged(key, "found".into()));
    assert_eq!(steps(&mut job), 1);
    assert!(r.catalogue(&w.store_id).damaged_on_hot(f.file_ref()));
    assert!(!job.latch.mark_damaged(key, "found again".into()));
    assert_eq!(steps(&mut job), 0);
    w.shutdown().unwrap();
}

#[test]
fn a_mark_the_manifest_gave_back_asks_for_no_second_plan() {
    let (_r, w, mut job, slot, f) = waiting("marks-back");
    job.repairs_tried.insert(f.file_ref());
    quarantine(&slot, &f, QReason::DamagedOnHot);
    job.replan();
    assert_eq!(steps(&mut job), 1);
    assert!(job.latch.damage((f.generation, f.file_id)).is_some());
    w.shutdown().unwrap();
}

#[test]
fn a_mark_beside_a_driven_manifest_waits_for_the_retry_and_is_then_recorded() {
    let (r, w, mut job, slot, f) = waiting("marks-driven");
    job.repairs_tried.insert(f.file_ref());
    job.latch
        .mark_damaged((f.generation, f.file_id), "found".into());
    let d = drive_slot(&slot);
    assert_eq!(steps(&mut job), 1);
    assert!(!job.sleeps_without_timer());
    drop(d);
    job.replan();
    assert_eq!(steps(&mut job), 1);
    assert!(r.catalogue(&w.store_id).damaged_on_hot(f.file_ref()));
    w.shutdown().unwrap();
}
