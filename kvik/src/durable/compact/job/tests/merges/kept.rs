//! The job's removal of kept `N.damaged-<e>` files (restore-83 I-9, Q-11301) and its wake while one waits (Q-11114).

use std::path::PathBuf;

use kvik_files::corruption::Corruption;

use super::repair::merged_holder;
use super::*;

/// What became of the damaged file before its finding is seen; `Retired` removes it by hand, as retirement does.
#[derive(Clone, Copy, Debug)]
enum Ending {
    Recompacted,
    Retired,
    Lost,
}

/// A side job with the merged holder quarantined under finding `e` and a kept link of it on disk.
fn kept_job(name: &str) -> (Rig, Arc<Writer>, Compactor, (u32, u64), Corruption, PathBuf) {
    kept_job_after(name, |_, _| {})
}

/// As `kept_job`, running `first` on the side job before the quarantine.
fn kept_job_after(
    name: &str,
    first: impl FnOnce(&Rig, &mut Compactor),
) -> (Rig, Arc<Writer>, Compactor, (u32, u64), Corruption, PathBuf) {
    let (r, w, mut job) = side_job(name);
    first(&r, &mut job);
    let holder = merged_holder(&r, &w.store_id);
    let file = FileRef {
        kind: kind::COMPACTED,
        file_id: holder.1,
    };
    let n = crate::durable::compact::publish::final_path(&r.dir, holder.0, holder.1);
    let epoch = {
        let ctx = job.ctx.get().unwrap();
        let mut d = ctx.slot.drive().unwrap();
        let desc = d
            .appender()
            .catalogue()
            .file(file)
            .unwrap()
            .description
            .clone();
        let q = kvik_files::quarantine::Quarantine {
            file: desc,
            reason: kvik_files::quarantine::Reason::DamagedOnHot,
            copy_tried: kvik_files::quarantine::CopyTried::Deep,
        };
        d.append(q.to_body(), 1).unwrap()
    };
    let kept = crate::durable::side_names::kept(&n, epoch);
    r.fs.hard_link(&n, &kept).unwrap();
    r.fs.sync_dir(kept.parent().unwrap()).unwrap();
    // As the swap that keeps a file does.
    job.replan();
    (r, w, job, holder, Corruption::File { file, epoch }, kept)
}

fn finding_file(c: Corruption) -> FileRef {
    match c {
        Corruption::File { file, .. } => file,
        c => panic!("{c:?}"),
    }
}

fn see(job: &Compactor, finding: Corruption) {
    let ctx = job.ctx.get().unwrap();
    let mut d = ctx.slot.drive().unwrap();
    assert!(d.acknowledge(Vec::new(), vec![finding], 1).unwrap());
}

fn kept_goes_once_seen(name: &str, ending: Ending) {
    // A lost file must have no repair: its inputs leave before the quarantine, so the recompaction fails.
    let (r, w, mut job, holder, finding, kept) = match ending {
        Ending::Lost => kept_job_after(name, |r, job| {
            for _ in 0..12 {
                if lock(&job.report()).removed > 0 {
                    break;
                }
                drive(r, job, 10);
            }
            assert!(lock(&job.report()).removed > 0);
        }),
        _ => kept_job(name),
    };
    let n = crate::durable::compact::publish::final_path(&r.dir, holder.0, holder.1);
    match ending {
        Ending::Recompacted | Ending::Retired => {
            job.latch
                .mark_damaged(holder, "a block failed its checksum".into());
            drive(&r, &mut job, 90);
            assert_eq!(lock(&job.report()).repaired, 1, "{ending:?}");
            assert!(
                r.catalogue(&w.store_id)
                    .file(finding_file(finding))
                    .unwrap()
                    .retired
                    .is_some()
            );
            if matches!(ending, Ending::Retired) {
                r.fs.remove_file(&n).unwrap();
                r.fs.sync_dir(n.parent().unwrap()).unwrap();
            }
        }
        Ending::Lost => {
            drive(&r, &mut job, 10);
            r.fs.poke(&n, 64, b"XXXXXXXX");
            w.latch
                .mark_damaged(holder, "a block failed its checksum".into());
            let call = crate::lost::RecordLost {
                file: crate::lost::CompactedFile {
                    generation: holder.0,
                    file_id: holder.1,
                },
                accept_unreadable: false,
                abandon_sources: true,
            };
            assert!(w.record_file_lost(call).unwrap().report.recorded);
        }
    }
    drive(&r, &mut job, 90);
    assert!(r.fs.read(&kept).is_some(), "{ending:?}: not seen");
    see(&job, finding);
    drive(&r, &mut job, 60);
    assert!(r.fs.read(&kept).is_none(), "{ending:?}");
    w.shutdown().unwrap();
}

#[test]
fn a_kept_file_whose_file_was_recompacted_goes_once_its_finding_is_seen() {
    kept_goes_once_seen("kept-recompacted", Ending::Recompacted);
}

#[test]
fn a_kept_file_whose_file_was_retired_and_removed_goes_once_its_finding_is_seen() {
    kept_goes_once_seen("kept-retired", Ending::Retired);
}

#[test]
fn a_kept_file_whose_file_was_recorded_lost_goes_once_its_finding_is_seen() {
    kept_goes_once_seen("kept-lost", Ending::Lost);
}

/// Q-11114: an unseen kept file wakes the job about once an hour, and its removal follows the acknowledgement
/// within the hour.
#[test]
fn an_unseen_kept_file_wakes_the_job_hourly_and_goes_within_an_hour_of_being_seen() {
    let (r, w, mut job, _, finding, kept) = kept_job("kept-wake");
    clear_unseen(&job, finding);
    drive(&r, &mut job, 240);
    let mut woken = 0u32;
    for _ in 0..1_440 {
        r.clock.advance(Duration::from_secs(60));
        let mut any = false;
        for _ in 0..20 {
            if job.next() == Next::Idle {
                break;
            }
            job.step();
            any = true;
        }
        woken += u32::from(any);
    }
    assert!((24..=26).contains(&woken), "woken {woken} minutes of 1440");
    assert!(r.fs.read(&kept).is_some());
    see(&job, finding);
    drive(&r, &mut job, 60);
    assert!(r.fs.read(&kept).is_none());
    w.shutdown().unwrap();
}

/// Outcome 5 clears the finding without seeing it, as a swap does.
fn clear_unseen(job: &Compactor, finding: Corruption) {
    use kvik_files::record::{Acknowledgement, Body, OUTCOME_FROM_COPY};
    let ctx = job.ctx.get().unwrap();
    let mut d = ctx.slot.drive().unwrap();
    let clear = Body::Acknowledgement(Acknowledgement {
        restated: None,
        restored: None,
        losses: Vec::new(),
        rebuild: None,
        outcome: Some(OUTCOME_FROM_COPY),
        seen: vec![finding],
    });
    d.append(clear, 1).unwrap();
}
