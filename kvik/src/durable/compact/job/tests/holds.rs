//! `Compactor::holds`, the job's answer to `JobHolds` (corruption-ack design 2, S3, S4).

use kvik_files::quarantine::{CopyTried, Quarantine, Reason as QReason};

use super::*;

#[test]
fn the_inputs_of_a_held_publish_are_held_until_it_publishes() {
    let r = listed_store("holds-publish");
    let w = r.open(Job::ListOnly);
    let (mut job, _slot) = by_hand(&r, &w, system());
    to_publish(&r, &mut job);
    let State::Publish(outputs, _) = &job.state else {
        unreachable!()
    };
    let input = super::super::super::publish::description(&outputs[0]).inputs[0];
    let c = r.catalogue(&w.store_id);
    assert!(job.holds(&c, input));
    job.step();
    assert!(!matches!(job.state, State::Publish(..)));
    assert!(!job.holds(&r.catalogue(&w.store_id), input));
    w.shutdown().unwrap();
}

#[test]
fn a_file_the_job_would_still_repair_is_held_until_its_repair_is_tried() {
    let r = listed_store("holds-repair");
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    to_publish(&r, &mut job);
    job.step();
    let c = r.catalogue(&w.store_id);
    let f = c
        .live()
        .find(|e| e.description.kind == kind::COMPACTED)
        .unwrap()
        .description
        .clone();
    assert!(
        !job.holds(&c, f.file_ref()),
        "an undamaged file is not held"
    );
    let q = Quarantine {
        file: f.clone(),
        reason: QReason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    drive_slot(&slot).append(q.to_body(), 1).unwrap();
    let c = r.catalogue(&w.store_id);
    assert!(job.holds(&c, f.file_ref()));
    job.repairs_tried.insert(f.file_ref());
    assert!(!job.holds(&c, f.file_ref()), "its repair ended in this run");
    w.shutdown().unwrap();
}

fn quarantined_compacted(
    r: &Rig,
    w: &Writer,
    slot: &Arc<super::super::super::super::manifest::Slot>,
) -> FileDescription {
    let c = r.catalogue(&w.store_id);
    let f = c
        .live()
        .find(|e| e.description.kind == kind::COMPACTED)
        .unwrap()
        .description
        .clone();
    let q = Quarantine {
        file: f.clone(),
        reason: QReason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    drive_slot(slot).append(q.to_body(), 1).unwrap();
    f
}

#[test]
fn a_job_with_compaction_off_or_stopped_holds_no_damaged_file() {
    let r = listed_store("holds-off");
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    to_publish(&r, &mut job);
    job.step();
    let f = quarantined_compacted(&r, &w, &slot);
    let c = r.catalogue(&w.store_id);
    assert!(job.holds(&c, f.file_ref()));
    job.settings.enabled = false;
    assert!(!job.holds(&c, f.file_ref()), "compaction off");
    job.settings.enabled = true;
    job.state = State::Stopped;
    assert!(!job.holds(&c, f.file_ref()), "job stopped");
    w.shutdown().unwrap();
}

#[test]
fn a_compacted_file_a_held_publish_retires_is_held() {
    let r = listed_store("holds-retired");
    let w = r.open(Job::ListOnly);
    let (mut job, _slot) = by_hand(&r, &w, system());
    to_publish(&r, &mut job);
    job.step();
    let c = r.catalogue(&w.store_id);
    let f = c
        .live()
        .find(|e| e.description.kind == kind::COMPACTED)
        .unwrap()
        .description
        .clone();
    assert!(!job.holds(&c, f.file_ref()));
    job.state = State::Publish(Vec::new(), vec![f.clone()]);
    assert!(job.holds(&c, f.file_ref()), "a merge's retired input");
    w.shutdown().unwrap();
}

#[test]
fn a_file_the_job_would_still_repair_is_refused_job_holds() {
    use crate::lost::{CompactedFile, LostRefusal, RecordLost, RecordLostError};
    let r = listed_store("holds-call");
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    to_publish(&r, &mut job);
    job.step();
    let f = quarantined_compacted(&r, &w, &slot);
    w.job_task
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .settings
        .enabled = true;
    let got = w.record_file_lost(RecordLost {
        file: CompactedFile {
            generation: f.generation,
            file_id: f.file_id,
        },
        accept_unreadable: false,
        abandon_sources: false,
    });
    assert!(
        matches!(got, Err(RecordLostError::Refused(LostRefusal::JobHolds))),
        "{:?}",
        got.map(|_| ())
    );
    w.shutdown().unwrap();
}
