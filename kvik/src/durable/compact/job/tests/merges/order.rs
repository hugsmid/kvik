//! The repair gate's order against runs and merges (Q-4580), and the retire check's irreversibility (Q-4543).

use super::*;
use repair::merged_holder;

/// Steps `job`, a minute a tick when idle, until a run, a merge or a repair is published; returns the report's
/// `(runs, merges, repaired)` gained.
fn first_publish(r: &Rig, job: &mut Compactor) -> (u64, u64, u64) {
    let count = |job: &Compactor| {
        let rep = job.report();
        let rep = lock(&rep);
        (rep.runs, rep.merges, rep.repaired)
    };
    let base = count(job);
    // Bounded in wall time, not turns: the writer's maintenance thread can hold the manifest slot for any number
    // of turns under load, and each of them is a wait.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        if job.next() == Next::Idle {
            r.clock.advance(Duration::from_secs(60));
            std::thread::yield_now();
        }
        job.step();
        let now = count(job);
        if now != base {
            return (now.0 - base.0, now.1 - base.1, now.2 - base.2);
        }
    }
    panic!("nothing was published");
}

fn mark(job: &Compactor, d: &kvik_files::catalogue::FileEntry) {
    let d = &d.description;
    job.latch.mark_damaged(
        (d.generation, d.file_id),
        "a block failed its checksum".into(),
    );
}

#[test]
fn a_repair_waits_while_a_run_starts() {
    let r = three_runs("repair-after-run");
    let w = r.open(Job::ListOnly);
    let id = w.store_id;
    let series = define(&w);
    r.seal(&w, series, 6);
    let n = r.segments().len();
    r.until("listed", || r.listed(&id) == n);
    assert!(!r.caught_up(&id));
    let (r, w, mut job) = job_on(r, w);
    let x = r
        .catalogue(&id)
        .live()
        .find(|e| e.description.kind == kind::COMPACTED)
        .unwrap()
        .clone();
    mark(&job, &x);
    assert_eq!(first_publish(&r, &mut job), (1, 0, 0), "the run goes first");
    drive(&r, &mut job, 90);
    assert_eq!(lock(&job.report()).repaired, 1);
    w.shutdown().unwrap();
}

#[test]
fn a_repair_waits_for_a_due_merge_of_another_partition() {
    const HOUR: i64 = 3_600_000_000_000;
    let r = three_runs("repair-after-merge");
    let w = r.open(Job::ListOnly);
    let id = w.store_id;
    let series = define(&w);
    r.seal(&w, series, 240 * HOUR);
    let n = r.segments().len();
    r.until("listed", || r.listed(&id) == n);
    let (r, w, mut job) = job_on(r, w);
    assert_eq!(first_publish(&r, &mut job).0, 1);
    let c = r.catalogue(&id);
    let late = c
        .live()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .max_by_key(|e| e.description.file_id)
        .unwrap()
        .clone();
    mark(&job, &late);
    r.clock.advance(Duration::from_secs(36_000));
    assert_eq!(
        first_publish(&r, &mut job),
        (0, 1, 0),
        "the merge goes first"
    );
    drive(&r, &mut job, 600);
    assert_eq!(lock(&job.report()).repaired, 1);
    w.shutdown().unwrap();
}

#[test]
fn nothing_is_removed_while_the_holders_publish_cannot_be_settled() {
    let (r, w, mut job) = side_job_with("unsettled-held", true);
    r.fs.fail_syncs(true);
    drive(&r, &mut job, 80);
    assert_eq!(lock(&job.report()).removed, 0);
    assert!(retired_on_disk(&r, &w.store_id) > 0);
    r.fs.fail_syncs(false);
    // The failed syncs left the store read-only.
    let _ = w.shutdown();
}

#[test]
fn nothing_is_removed_while_a_replacements_publish_cannot_be_settled() {
    let (r, w, mut job) = side_job("replacement-unsettled");
    let id = w.store_id;
    let holder = merged_holder(&r, &id);
    job.latch
        .mark_damaged(holder, "a block failed its checksum".into());
    let mut steps = 0;
    while lock(&job.report()).repaired == 0 {
        assert!(steps < 200, "no repair");
        steps += 1;
        if job.next() == Next::Idle {
            r.clock.advance(Duration::from_secs(60));
        }
        job.step();
    }
    while job.next() != Next::Idle {
        job.step();
    }
    assert_eq!(lock(&job.report()).removed, 0, "inside the grace hour");
    drop(job);
    w.shutdown().unwrap();
    unsettle_last_publish(&r, &id);
    let w = r.open(Job::ListOnly);
    let (r, w, mut job) = job_on(r, w);
    r.fs.fail_syncs(true);
    drive(&r, &mut job, 80);
    assert_eq!(lock(&job.report()).removed, 0);
    assert!(retired_on_disk(&r, &id) > 0);
    r.fs.fail_syncs(false);
    // The failed syncs left the store read-only.
    let _ = w.shutdown();
}
