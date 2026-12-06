use kvik_chunk::file::Level;
use kvik_files::compaction::{Judgement, judge};

use super::*;

/// A store with three runs of today, compacted, the job closed.
fn three_runs(name: &str) -> Rig {
    let r = listed_store(name);
    let w = r.open(Job::On);
    let id = w.store_id;
    r.until("caught up", || r.caught_up(&id));
    let series = define(&w);
    for t in 4..=5 {
        r.seal(&w, series, t);
        r.until("caught up again", || r.caught_up(&id));
    }
    w.shutdown().unwrap();
    r
}

fn merged(r: &Rig, id: &[u8; 16]) -> bool {
    r.catalogue(id).files().any(|e| e.retired.is_some())
}

/// Judge holds and `data/` holds every live compacted file and only files the
/// catalogue names (a retired one may be gone).
fn sound(r: &Rig, id: &[u8; 16]) {
    let c = r.catalogue(id);
    assert_eq!(judge(&c), Judgement::Holds);
    let name = |e: &kvik_files::catalogue::FileEntry| {
        let d = &e.description;
        let p = super::super::super::final_path(&r.dir, d.generation, d.file_id);
        p.file_name().unwrap().to_string_lossy().into_owned()
    };
    let compacted = || c.files().filter(|e| e.description.kind == kind::COMPACTED);
    let named: std::collections::BTreeSet<String> = compacted().map(name).collect();
    let data: std::collections::BTreeSet<String> = r.data().into_iter().collect();
    for e in compacted().filter(|e| e.retired.is_none()) {
        assert!(
            data.contains(&name(e)),
            "a live file is missing: {}",
            name(e)
        );
    }
    assert!(
        data.is_subset(&named),
        "data/ holds a file no record names: {data:?}"
    );
}

/// Retired compacted files still in `data/`.
fn retired_on_disk(r: &Rig, id: &[u8; 16]) -> usize {
    let c = r.catalogue(id);
    let data: std::collections::BTreeSet<String> = r.data().into_iter().collect();
    c.files()
        .filter(|e| e.description.kind == kind::COMPACTED && e.retired.is_some())
        .filter(|e| {
            let d = &e.description;
            let p = super::super::super::final_path(&r.dir, d.generation, d.file_id);
            data.contains(&*p.file_name().unwrap().to_string_lossy())
        })
        .count()
}

/// Opens with the log on the rig's clock, so ticks move the job's deadlines.
fn open_on_clock(r: &Rig) -> Result<Arc<Writer>, crate::OpenError> {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r.try_open(Job::On);
    super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    w
}

fn tick(r: &Rig) {
    r.clock.advance(Duration::from_secs(60));
    std::thread::sleep(Duration::from_millis(2));
}

#[test]
fn a_kill_at_any_file_operation_of_a_merge_or_a_removal_leaves_a_store_that_merges_and_removes_after_restart()
 {
    let base = three_runs("merge-faults");
    let before = base.segments();
    let mut n = 0;
    let mut completed = false;
    while !completed {
        let r = Rig {
            fs: base.fs.snapshot(),
            clock: base.clock.clone(),
            dir: base.dir.clone(),
        };
        r.fs.crash_after(n);
        if let Ok(w) = open_on_clock(&r) {
            let id = w.store_id;
            r.until("crashed or merged", || {
                tick(&r);
                r.fs.crashed() || (merged(&r, &id) && retired_on_disk(&r, &id) == 0)
            });
            completed = !r.fs.crashed();
            drop(w);
        }
        r.fs.restart();
        let w = open_on_clock(&r).unwrap();
        let id = w.store_id;
        r.until("merged and caught up after the kill", || {
            tick(&r);
            merged(&r, &id) && r.caught_up(&id)
        });
        w.shutdown().unwrap();
        // Readers' leases name the epoch of the start (Q-4254): a restart moves them past the merge's record.
        let w = open_on_clock(&r).unwrap();
        r.until("removed after the kill", || {
            tick(&r);
            retired_on_disk(&r, &id) == 0
        });
        w.shutdown().unwrap();
        sound(&r, &id);
        let after = r.segments();
        for (name, bytes) in &before {
            assert_eq!(after.get(name), Some(bytes), "R-2 at {n}: {name}");
        }
        n += 1;
    }
    assert!(n > 30, "the loop reached past the open: {n}");
}

#[test]
fn an_hour_after_its_runs_the_job_merges_a_partitions_l0_files_and_retires_them_in_the_same_record()
{
    let r = three_runs("merge");
    let w = open_on_clock(&r).unwrap();
    let id = w.store_id;
    let job = w.job.clone().unwrap();
    for _ in 0..50 {
        tick(&r);
    }
    assert_eq!(
        lock(&job).merges,
        0,
        "no merge before the oldest L0 file is an hour old"
    );
    r.until("merged", || {
        tick(&r);
        lock(&job).merges >= 1
    });
    w.shutdown().unwrap();
    sound(&r, &id);
    let c = r.catalogue(&id);
    let hour: Vec<_> = c
        .live()
        .filter(|e| {
            c.layout(e.description.file_ref())
                .is_some_and(|l| l.level == Level::Hour as u8)
        })
        .collect();
    assert!(!hour.is_empty());
    let retired: std::collections::BTreeSet<_> = c
        .files()
        .filter(|e| e.retired.is_some())
        .map(|e| e.description.file_ref())
        .collect();
    let named: std::collections::BTreeSet<_> = hour
        .iter()
        .flat_map(|e| e.description.inputs.iter().copied())
        .collect();
    assert_eq!(retired, named, "a merge retires exactly its inputs");
}

#[test]
fn a_retired_input_whose_positions_are_in_the_log_is_removed_after_the_grace_hour_and_a_read_back()
{
    let r = three_runs("retire");
    let w = open_on_clock(&r).unwrap();
    let id = w.store_id;
    let job = w.job.clone().unwrap();
    r.until("merged", || {
        tick(&r);
        lock(&job).merges >= 1
    });
    for _ in 0..90 {
        tick(&r);
    }
    assert_eq!(
        lock(&job).removed,
        0,
        "this process's readers name an epoch before the merge (Q-4254)"
    );
    w.shutdown().unwrap();
    let w = open_on_clock(&r).unwrap();
    let job = w.job.clone().unwrap();
    for _ in 0..30 {
        tick(&r);
    }
    assert_eq!(
        lock(&job).removed,
        0,
        "nothing is removed within the grace hour"
    );
    r.until("removed", || {
        tick(&r);
        retired_on_disk(&r, &id) == 0
    });
    assert!(lock(&job).removed >= 2);
    w.shutdown().unwrap();
    sound(&r, &id);
}
