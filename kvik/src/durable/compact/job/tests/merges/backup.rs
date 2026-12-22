//! The retire job under a backup (Q-11450): it keeps every retired input while the backup holds retirement.

use std::sync::atomic::Ordering;

use super::*;

/// Steps the job until the retired inputs are gone, moving the clock a minute at a time up to `extra_minutes`.
fn settle_removal(r: &Rig, id: &[u8; 16], job: &mut Compactor, extra_minutes: u32) -> bool {
    let mut removed = false;
    for extra in 0..=extra_minutes {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !removed && Instant::now() < deadline {
            for _ in 0..20 {
                if job.next() == Next::Idle {
                    break;
                }
                job.step();
            }
            removed = retired_on_disk(r, id) == 0;
            std::thread::sleep(Duration::from_millis(2));
        }
        if removed || extra == extra_minutes {
            break;
        }
        r.clock.advance(Duration::from_secs(60));
    }
    removed
}

#[test]
fn with_a_backup_attached_the_side_job_keeps_every_retired_input_until_it_is_detached() {
    let (r, w, mut job) = side_job("backup-keeps");
    let before = retired_on_disk(&r, &w.store_id);
    assert!(before > 0);
    job.gauge.attached.store(true, Ordering::SeqCst);
    drive(&r, &mut job, 80);
    assert!(!settle_removal(&r, &w.store_id, &mut job, 10));
    assert_eq!(retired_on_disk(&r, &w.store_id), before);
    assert_eq!(lock(&job.report()).removed, 0);
    job.gauge.attached.store(false, Ordering::SeqCst);
    assert!(settle_removal(&r, &w.store_id, &mut job, 10));
    w.shutdown().unwrap();
}

/// 3.3 retire clause: every record marked and the thread healthy, the inputs stay while the output has no deep copy.
#[test]
fn with_every_record_marked_the_side_job_keeps_retired_inputs_until_the_merge_output_is_copied_then_removes_them()
 {
    let (r, w, mut job) = side_job("backup-uncopied");
    let before = retired_on_disk(&r, &w.store_id);
    assert!(before > 0);
    job.gauge.attached.store(true, Ordering::SeqCst);
    let _shared = job.gauge.published(u64::MAX);
    drive(&r, &mut job, 80);
    assert!(!settle_removal(&r, &w.store_id, &mut job, 10));
    assert_eq!(retired_on_disk(&r, &w.store_id), before);
    copy_outputs(&w, &r.catalogue(&w.store_id));
    assert!(settle_removal(&r, &w.store_id, &mut job, 10));
    w.shutdown().unwrap();
}

/// Appends a deep copy-verified record for every live compacted file that has inputs; its epoch is below the
/// gauge's `u64::MAX` marked epoch.
fn copy_outputs(w: &Writer, c: &kvik_files::catalogue::Catalogue) {
    use kvik_files::tier::{CopyVerified, DeepCopy};
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let outputs: Vec<_> = c
        .live()
        .filter(|e| {
            e.description.kind == kvik_files::desc::kind::COMPACTED
                && !e.description.inputs.is_empty()
        })
        .map(|e| e.description.clone())
        .collect();
    assert!(!outputs.is_empty());
    let mut d = slot.wait().unwrap();
    for file in outputs {
        let c = CopyVerified {
            file,
            tier: kvik_files::catalogue::Tier::Deep,
            copy: DeepCopy {
                size: 1,
                sha256: [0; 32],
                restatement: 0,
            },
        };
        d.append(c.to_body(), 13).unwrap();
    }
}

/// 3.3, A1.4: the release check is given the gauge's attach, marked epoch and stall as they stand.
#[test]
fn the_job_passes_the_gauges_reading_to_the_release_check() {
    let (_r, w, job) = side_job("backup-reading");
    let c = kvik_files::catalogue::Catalogue::new();
    assert_eq!(job.backup(&c), None);
    job.gauge.attached.store(true, Ordering::SeqCst);
    let s = job.gauge.published(7);
    let want = |stalled| {
        Some(kvik_files::release::Backup {
            attached: true,
            uploaded_through: 7,
            stalled,
        })
    };
    assert_eq!(job.backup(&c), want(false));
    lock(&s).ended = true;
    assert_eq!(job.backup(&c), want(true));
    w.shutdown().unwrap();
}
