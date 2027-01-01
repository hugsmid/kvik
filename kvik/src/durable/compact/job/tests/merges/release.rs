//! The release executor at the job's call site: marked holders (H-1, Q-7485), a read-back mismatch marks the holder
//! (H-6, Q-7083) and a failed directory sync after an unlink stops the job and faults the store (H-7, Q-7101, Q-7710).

use std::io;

use kvik_log::fs::FaultOp;

use super::*;
use crate::durable::compact::job::releasing::mark_mismatches;

const PAST_THE_HOLD: Duration = Duration::from_secs(8 * 24 * 3_600);

/// A side job with release on, the clocks past the hold and the grace hour.
fn releasing(name: &str) -> (Rig, Arc<Writer>, Compactor) {
    let (r, w, job) = side_job(name);
    drop(job);
    let (r, w, job) = job_with(r, w, true);
    r.clock.advance(PAST_THE_HOLD);
    (r, w, job)
}

fn live_compacted(r: &Rig, id: &[u8; 16]) -> Vec<kvik_files::catalogue::FileEntry> {
    r.catalogue(id)
        .live()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .cloned()
        .collect()
}

fn residences(r: &Rig, id: &[u8; 16]) -> usize {
    r.catalogue(id).released().len()
}

/// Runs the job's release step `n` times, ten seconds apart so a lease first seen expires, or until `stop` holds;
/// whether it held.
fn release_steps(
    r: &Rig,
    job: &mut Compactor,
    n: usize,
    mut stop: impl FnMut(&Compactor) -> bool,
) -> bool {
    for _ in 0..n {
        r.clock.advance(Duration::from_secs(10));
        when_free(job, Compactor::release_step);
        if stop(job) {
            return true;
        }
    }
    false
}

fn stopped(job: &Compactor) -> bool {
    matches!(job.state, State::Stopped)
}

#[test]
fn with_no_mark_the_job_release_step_unlinks_a_compacted_segment() {
    let (r, w, mut job) = releasing("release-unmarked");
    let before = r.segments().len();
    assert!(release_steps(&r, &mut job, 10_000, |_| r.segments().len() < before));
    assert!(residences(&r, &w.store_id) > 0);
    w.shutdown().unwrap();
}

#[test]
fn a_marked_holder_holds_the_job_release_step() {
    let (r, w, mut job) = releasing("release-marked");
    for e in live_compacted(&r, &w.store_id) {
        let d = &e.description;
        job.latch.mark_damaged(
            (d.generation, d.file_id),
            "a block failed its checksum".into(),
        );
    }
    let before = r.segments();
    release_steps(&r, &mut job, 2_000, |_| false);
    assert_eq!(residences(&r, &w.store_id), 0, "no residence record");
    assert_eq!(r.segments(), before, "nothing unlinked");
    w.shutdown().unwrap();
}

fn corrupt(r: &Rig, d: &kvik_files::desc::FileDescription) {
    let path = crate::durable::compact::final_path(&r.dir, d.generation, d.file_id);
    let f = r.fs.open(&path, kvik_log::fs::OpenMode::ReadWrite).unwrap();
    let mut b = [0u8; 1];
    f.read_at(&mut b, 100).unwrap();
    b[0] ^= 0xff;
    f.write_at(&b, 100).unwrap();
}

#[test]
fn a_read_back_mismatch_marks_the_holder_and_the_next_plan_quarantines_it() {
    let (r, w, mut job) = releasing("release-mismatch");
    let id = w.store_id;
    let holders = live_compacted(&r, &id);
    for e in &holders {
        corrupt(&r, &e.description);
    }
    let marked = |job: &Compactor| {
        holders.iter().any(|e| {
            let d = &e.description;
            job.latch.damage((d.generation, d.file_id)).is_some()
        })
    };
    assert!(
        release_steps(&r, &mut job, 10_000, marked),
        "a holder marked"
    );
    assert_eq!(residences(&r, &id), 0);
    assert!(quarantines(&r, &id).is_empty());
    plan_when_free(&mut job);
    let q = quarantines(&r, &id);
    assert_eq!(q.len(), 1, "one quarantine record: {q:?}");
    w.shutdown().unwrap();
}

/// The good bytes of `d` in place of the damaged ones, as the swap of its copy tells the job under its lock.
fn swap_in(r: &Rig, job: &mut Compactor, d: &kvik_files::desc::FileDescription, good: &[u8]) {
    let path = crate::durable::compact::final_path(&r.dir, d.generation, d.file_id);
    let tmp = path.with_extension("good");
    let f = r.fs.open(&tmp, kvik_log::fs::OpenMode::CreateNew).unwrap();
    f.write_at(good, 0).unwrap();
    r.fs.rename(&tmp, &path).unwrap();
    job.latch.unmark_damaged((d.generation, d.file_id));
    job.swapped(d.file_ref());
}

/// Every holder damaged, with its good bytes.
fn corrupted(r: &Rig, id: &[u8; 16]) -> Vec<(kvik_files::desc::FileDescription, Vec<u8>)> {
    let damaged = |e: kvik_files::catalogue::FileEntry| {
        let d = e.description;
        let path = crate::durable::compact::final_path(&r.dir, d.generation, d.file_id);
        let good = r.fs.read(&path).unwrap();
        corrupt(r, &d);
        (d, good)
    };
    live_compacted(r, id).into_iter().map(damaged).collect()
}

/// Q-11994: the read-back holds the old file across the job's steps.
#[test]
fn a_release_read_back_of_the_old_file_does_not_mark_the_repaired_one() {
    let (r, w, mut job) = releasing("release-second-mark");
    let holders = corrupted(&r, &w.store_id);
    let reading = |job: &Compactor| job.releaser.as_ref().unwrap().reading_for_test();
    assert!(release_steps(&r, &mut job, 10_000, |j| reading(j).is_some()));
    for (d, good) in &holders {
        swap_in(&r, &mut job, d, good);
    }
    let before = r.segments().len();
    assert!(release_steps(&r, &mut job, 10_000, |_| r.segments().len() < before));
    assert!(job.latch.damaged().is_empty());
    w.shutdown().unwrap();
}

#[test]
fn a_repaired_file_licenses_a_release_after_an_earlier_mismatch() {
    let (r, w, mut job) = releasing("release-after-mismatch");
    let holders = corrupted(&r, &w.store_id);
    let before = r.segments().len();
    let none = |_: &Compactor| r.segments().len() < before;
    for _ in &holders {
        // One holder at a time meets its mismatch, which holds the release until it is repaired.
        let done = |job: &Compactor| !job.latch.damaged().is_empty() || none(job);
        assert!(release_steps(&r, &mut job, 10_000, done));
        let marked = job.latch.damaged();
        for (d, good) in &holders {
            if marked.iter().any(|(k, _)| *k == (d.generation, d.file_id)) {
                release_steps(&r, &mut job, 50, none);
                assert_eq!(r.segments().len(), before, "held");
                swap_in(&r, &mut job, d, good);
            }
        }
    }
    assert!(release_steps(&r, &mut job, 10_000, none), "released");
    w.shutdown().unwrap();
}

/// The retirement's read-back and its evidence, as the release's.
#[test]
fn a_swap_drops_what_the_retirement_read_of_the_old_file() {
    let (r, w, mut job) = releasing("retire-second-mark");
    let d = live_compacted(&r, &w.store_id).remove(0).description;
    let path = crate::durable::compact::final_path(&r.dir, d.generation, d.file_id);
    let good = r.fs.read(&path).unwrap();
    corrupt(&r, &d);
    let start = || crate::durable::release::DeviceReadBack::start(&r.fs, &path, d.hash, 1).unwrap();
    let mut old = start();
    let old = loop {
        if let Some(x) = old.step(1 << 20).unwrap() {
            break x;
        }
    };
    assert!(!old.matched);
    job.evidence.device.insert((d.file_ref(), d.hash), old);
    job.tries.insert(d.file_ref(), Default::default());
    job.state = State::ReadBack(Box::new(start()), (d.file_ref(), d.hash));
    swap_in(&r, &mut job, &d, &good);
    assert!(matches!(job.state, State::Plan));
    assert!(job.evidence.device.is_empty() && job.tries.is_empty());
    w.shutdown().unwrap();
}

#[test]
fn a_mismatch_of_a_file_since_replaced_marks_nothing() {
    let (r, w, job) = releasing("release-replaced");
    let e = live_compacted(&r, &w.store_id).remove(0);
    let d = &e.description;
    let c = r.catalogue(&w.store_id);
    let mut other = d.hash;
    other[0] ^= 1;
    mark_mismatches(&job.latch, &c, vec![(d.file_ref(), other)]);
    assert_eq!(job.latch.damage((d.generation, d.file_id)), None);
    let retired = c
        .files()
        .find(|e| e.description.kind == kind::COMPACTED && !e.is_live())
        .unwrap();
    let rd = &retired.description;
    mark_mismatches(&job.latch, &c, vec![(rd.file_ref(), rd.hash)]);
    assert_eq!(job.latch.damage((rd.generation, rd.file_id)), None);
    mark_mismatches(&job.latch, &c, vec![(d.file_ref(), d.hash)]);
    assert!(job.latch.damage((d.generation, d.file_id)).is_some());
    w.shutdown().unwrap();
}

#[test]
fn a_read_back_io_error_marks_nothing() {
    let (r, w, mut job) = releasing("release-read-error");
    let holders = live_compacted(&r, &w.store_id);
    r.fs.fail_nth(FaultOp::Read, DATA_DIR, 0, io::ErrorKind::Other);
    let errored = |job: &Compactor| lock(&job.report()).release.step_errors > 0;
    assert!(release_steps(&r, &mut job, 10_000, errored));
    for e in &holders {
        let d = &e.description;
        assert_eq!(job.latch.damage((d.generation, d.file_id)), None);
    }
    w.shutdown().unwrap();
}

#[test]
fn a_failed_directory_sync_after_an_unlink_stops_the_job_and_faults_the_store() {
    let (r, w, mut job) = releasing("release-sync-dir");
    let id = w.store_id;
    let before = r.segments().len();
    let log = r.dir.join(LOG_DIR);
    r.fs.fail_nth(
        FaultOp::SyncDir,
        &log.to_string_lossy(),
        0,
        io::ErrorKind::Other,
    );
    assert!(
        release_steps(&r, &mut job, 10_000, stopped),
        "Q-7710: the job stops"
    );
    assert_eq!(r.segments().len(), before - 1, "one segment unlinked");
    let rep = lock(&job.report()).clone();
    assert_eq!(rep.release.released_segments, 0, "not counted released");
    assert_eq!(rep.halt, Some(Halt::Stopped));
    let records = residences(&r, &id);
    release_steps(&r, &mut job, 1_000, |_| false);
    assert_eq!(residences(&r, &id), records, "no further record");
    assert_eq!(r.segments().len(), before - 1, "nothing more unlinked");
    assert!(job.next() == Next::Idle, "no step offered once stopped");
    assert!(
        matches!(w.health(), crate::health::Health::ReadOnly { .. }),
        "the store's fault: {:?}",
        w.health()
    );
    let series = define_or_refused(&w);
    assert!(series, "a commit is refused after the fault");
    drop(w);
}

/// Whether the store refuses a write.
fn define_or_refused(w: &Writer) -> bool {
    w.define(&SeriesSpec::new("a/b/after", Kind::Text, ""))
        .is_err()
}
