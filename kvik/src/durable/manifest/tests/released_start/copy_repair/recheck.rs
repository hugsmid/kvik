//! The swap's re-check, a copy that cannot be read back (Q-11115) and a start beside a kept file whose finding is settled.

use kvik_files::record::{Acknowledgement, Body, OUTCOME_READS_CLEAN};

use super::*;

fn rewrite(r: &Rig, p: &Path, bytes: &[u8]) {
    r.fs.remove_file(p).unwrap();
    let f = r.fs.open(p, OpenMode::CreateNew).unwrap();
    f.write_at(bytes, 0).unwrap();
    f.sync_all().unwrap();
}

fn next_epoch(w: &Writer) -> u64 {
    slot(w).wait().unwrap().appender().next_epoch()
}

#[test]
fn a_pending_copy_whose_finding_was_cleared_and_written_again_is_not_swapped() {
    let (r, f, plain) = copy_store("copy-recheck-epoch");
    let source = Fake::new(plain);
    let w = open_with(&r, &source);
    let e = quarantine_epoch(&w, &f).unwrap();
    let before = r.fs.read(&n_path(&r, &f));
    assert_eq!(step(&w), CopyStep::Fetched { file: f.file_ref() });
    {
        let s = slot(&w);
        let mut d = drive_soon(&s);
        let clear = Body::Acknowledgement(Acknowledgement {
            restated: None,
            restored: None,
            losses: Vec::new(),
            rebuild: None,
            outcome: Some(OUTCOME_READS_CLEAN),
            seen: vec![Corruption::File {
                file: f.file_ref(),
                epoch: e,
            }],
        });
        d.append(clear, 20).unwrap();
        let q = kvik_files::quarantine::Quarantine {
            file: f.clone(),
            reason: kvik_files::quarantine::Reason::DamagedOnHot,
            copy_tried: kvik_files::quarantine::CopyTried::Deep,
        };
        d.append(q.to_body(), 21).unwrap();
    }
    assert_ne!(quarantine_epoch(&w, &f), Some(e));
    assert_eq!(step(&w), CopyStep::Idle);
    assert!(r.fs.read(&n_path(&r, &f)) == before);
    assert_eq!(r.fs.read(&tmp(&r, &f)), None);
    w.shutdown().unwrap();
}

#[test]
fn a_copy_replaced_under_its_name_is_not_swapped() {
    let (r, f, plain) = copy_store("copy-recheck-identity");
    let source = Fake::new(plain.clone());
    let w = open_with(&r, &source);
    let before = r.fs.read(&n_path(&r, &f));
    assert_eq!(step(&w), CopyStep::Fetched { file: f.file_ref() });
    rewrite(&r, &tmp(&r, &f), &plain);
    assert_eq!(step(&w), CopyStep::Idle);
    assert!(r.fs.read(&n_path(&r, &f)) == before);
    assert_eq!(r.fs.read(&tmp(&r, &f)), None);
    w.shutdown().unwrap();
}

/// Q-11115: a local read error is no verdict on the download, so it never counts towards `NoCopy`.
#[test]
fn a_copy_that_cannot_be_read_back_waits_and_never_counts_towards_no_copy() {
    let (r, f, plain) = copy_store("copy-unreadable");
    let source = Fake::new(plain.clone());
    let w = open_with(&r, &source);
    r.fs.fail_reads(Some(".copy.tmp"));
    for _ in 0..4 {
        r.clock.advance(Duration::from_secs(3_600));
        assert!(matches!(step(&w), CopyStep::Waiting { .. }));
        assert_eq!(r.fs.read(&tmp(&r, &f)), None);
    }
    r.fs.fail_reads(None);
    assert!(matches!(
        w.record_file_lost(call(&f)),
        Err(RecordLostError::Refused(LostRefusal::Backup))
    ));
    r.clock.advance(Duration::from_secs(3_600));
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    assert!(r.fs.read(&n_path(&r, &f)) == Some(plain));
    w.shutdown().unwrap();
}

#[test]
fn a_second_start_beside_the_kept_file_of_a_repaired_finding_appends_nothing() {
    let (r, f, plain) = copy_store("copy-start-twice");
    let source = Fake::new(plain);
    let w = open_with(&r, &source);
    let e = quarantine_epoch(&w, &f).unwrap();
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    let first = next_epoch(&w);
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(next_epoch(&w), first);
    assert!(r.fs.read(&kept(&r, &f, e)).is_some());
    assert_eq!(cleared_by(&w, &f, e), Some(5));
    w.shutdown().unwrap();
}

/// [`copy_store`] whose next writer has a chunk job.
fn with_a_job(name: &str) -> (Rig, FileDescription, Vec<u8>) {
    let (r, f, plain) = copy_store(name);
    crate::durable::manifest::listing::LISTS.set(true);
    let r = Rig {
        config: crate::durable::manifest::tests::config_on(&r.fs, &r.clock, &r.dir, true),
        fs: r.fs.clone(),
        clock: r.clock.clone(),
        dir: r.dir.clone(),
    };
    (r, f, plain)
}

/// Q-11114: a swap's kept file wakes a job that waits for nothing else, so its removal never waits for a listing.
#[test]
fn a_swap_wakes_a_job_that_waits_without_a_timer() {
    let (r, f, plain) = with_a_job("copy-wakes-job");
    let source = Fake::new(plain);
    let w = open_with(&r, &source);
    let job = w.job_task.clone().expect("a chunk job");
    assert_eq!(step(&w), CopyStep::Fetched { file: f.file_ref() });
    crate::durable::lock(&job).sleep_until_replanned();
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    assert!(!crate::durable::lock(&job).waits_to_be_replanned());
    w.shutdown().unwrap();
}

/// Q-13025: the file is the job's from that try on, and nothing else may ever wake it.
#[test]
fn the_first_unanswered_try_wakes_a_job_that_waits_without_a_timer() {
    let (r, _, plain) = with_a_job("copy-unanswered-wakes-job");
    let source = Fake::new(plain);
    let w = open_with(&r, &source);
    let job = w.job_task.clone().expect("a chunk job");
    for (a, wakes) in [
        (Answer::Retry, false),
        (Answer::Unreachable, true),
        (Answer::Unreachable, false),
        (Answer::Retry, false),
        (Answer::Mute, true),
    ] {
        source.set(a);
        crate::durable::lock(&job).sleep_until_replanned();
        assert!(matches!(step(&w), CopyStep::Waiting { .. }));
        let sleeps = crate::durable::lock(&job).waits_to_be_replanned();
        assert_eq!(sleeps, !wakes, "{a:?}");
    }
    w.shutdown().unwrap();
}
