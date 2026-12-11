use kvik_chunk::file::Level;
use kvik_files::compaction::{Judgement, judge};

use kvik_log::fs::FaultOp;

use super::*;

mod announce;
mod listing;
mod order;
mod unsupported;

/// A store with three runs of today, compacted, the job closed.
fn three_runs(name: &str) -> Rig {
    let r = listed_store(name);
    let w = r.open(Job::On);
    let id = w.store_id;
    r.until("caught up", || r.caught_up(&id));
    let series = define(&w);
    for t in 4..=5 {
        let before = r.listed(&id);
        r.seal(&w, series, t);
        // `caught_up` holds while the lister has yet to list the new segment; a run taking both segments leaves no merge due.
        r.until("caught up again", || {
            r.listed(&id) > before && r.caught_up(&id)
        });
    }
    w.shutdown().unwrap();
    assert_eq!(runs_compacted(&r, &id), 3, "{name}: one run per segment");
    r
}

/// The distinct input sets of live compacted files: one per run that made them.
fn runs_compacted(r: &Rig, id: &[u8; 16]) -> usize {
    r.catalogue(id)
        .live()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .map(|e| e.description.inputs.clone())
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

#[test]
fn segments_sealed_before_the_job_lists_them_compact_in_one_run_with_no_merge_due() {
    let r = listed_store("one-run");
    let w = r.open(Job::ListOnly);
    let id = w.store_id;
    let series = define(&w);
    for t in 4..=5 {
        let before = r.listed(&id);
        r.seal(&w, series, t);
        r.until("listed", || r.listed(&id) > before);
    }
    w.shutdown().unwrap();
    let w = r.open(Job::On);
    r.until("caught up", || r.caught_up(&id));
    w.shutdown().unwrap();
    assert_eq!(runs_compacted(&r, &id), 1);
    let w = r.open(Job::ListOnly);
    let (r, w, mut job) = job_on(r, w);
    r.clock.advance(Duration::from_secs(36_000));
    drive(&r, &mut job, 120);
    assert_eq!(lock(&job.report()).merges, 0, "no merge is due");
    w.shutdown().unwrap();
}

fn merged(r: &Rig, id: &[u8; 16]) -> bool {
    r.catalogue(id).files().any(|e| e.retired.is_some())
}

/// Judge holds and `data/` holds every live compacted file and only files the
/// catalogue names (a retired one may be gone).
pub(super) fn sound(r: &Rig, id: &[u8; 16]) {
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
    // This process's leases name the start's epoch (Q-4254) until one of its readers takes the merged manifest and
    // renews; when that happens is scheduling, so removal here is allowed and counted, never required.
    let early = lock(&job).removed;
    if early > 0 {
        let merged_at = r
            .catalogue(&id)
            .files()
            .filter_map(|e| e.retired)
            .max()
            .expect("a merge retired inputs");
        let leases =
            kvik_log::lease::read_leases(&r.fs, &r.dir.join(kvik_log::store::LEASES_DIR), &id)
                .unwrap();
        for (_, s) in leases {
            assert!(
                s.is_some_and(|s| s.epoch >= merged_at),
                "early removal under a lease naming {s:?} before the merge at {merged_at}"
            );
        }
    }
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
    assert!(early + lock(&job).removed >= 2);
    w.shutdown().unwrap();
    sound(&r, &id);
}

/// A merged store, its retired inputs on disk, opened again without its job (so its readers' leases are past the
/// merge), and a second job on it with the rig's clocks.
fn side_job(name: &str) -> (Rig, Arc<Writer>, Compactor) {
    side_job_with(name, false)
}

/// As `side_job`; with `unsettle`, the empty record that settled the merge is cut off, as by a crash between the
/// publish's sync and its settle.
fn side_job_with(name: &str, unsettle: bool) -> (Rig, Arc<Writer>, Compactor) {
    let r = three_runs(name);
    // Q-7466: the merge falls due well inside this writer's grace hour, so its own job cannot remove the inputs;
    // 55 ticks keep the fixture inside that hour.
    r.clock.advance(Duration::from_secs(150 * 60));
    let w = open_on_clock(&r).unwrap();
    let job = w.job.clone().unwrap();
    let mut ticks = 0;
    r.until("merged", || {
        if ticks < 55 {
            tick(&r);
            ticks += 1;
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }
        lock(&job).merges >= 1
    });
    let id = w.store_id;
    w.shutdown().unwrap();
    if unsettle {
        unsettle_last_publish(&r, &id);
    }
    let w = r.open(Job::ListOnly);
    assert!(retired_on_disk(&r, &w.store_id) > 0);
    job_on(r, w)
}

/// Cuts the empty record that settled the manifest's last publish, as by a crash between its sync and its settle.
fn unsettle_last_publish(r: &Rig, id: &[u8; 16]) {
    use kvik_log::fs::OpenMode;
    let path = r.dir.join(MANIFEST);
    let f = r.fs.open(&path, OpenMode::ReadWrite).unwrap();
    let bytes = super::super::super::run::read_whole(&*f).unwrap();
    let image = read_image(&bytes, id).unwrap();
    let n = image.records.len();
    assert!(matches!(
        image.records[n - 1].record.body,
        kvik_files::record::Body::Empty
    ));
    assert!(matches!(
        image.records[n - 2].record.body,
        kvik_files::record::Body::Publish(_)
    ));
    f.set_len(image.records[n - 1].offset).unwrap();
    f.sync_all().unwrap();
}

/// A job with the rig's clocks and a fresh latch on `w`, opened without its own job.
fn job_on(r: Rig, w: Arc<Writer>) -> (Rig, Arc<Writer>, Compactor) {
    let ctx = Handle::default();
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let _ = ctx.set(super::super::super::super::manifest::listing::Ctx {
        slot,
        watch: w.log().as_ref().unwrap().watch(),
    });
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let clock: Arc<dyn Clock> = Arc::new(super::super::super::super::LogClock::new(Arc::new(
        r.clock.clone(),
    )));
    super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    let job = Compactor::new(Parts {
        lister: Lister::new(
            Handle::default(),
            fs.clone(),
            r.dir.join(LOG_DIR),
            clock.clone(),
        ),
        ctx,
        fs,
        dir: r.dir.clone(),
        store_id: w.store_id,
        generation: 1,
        clock,
        engine: Arc::new(r.clock.clone()),
        set_aside: Arc::new(SetAside::new(vec![])),
        env_clock: Arc::new(crate::env::ManualClock::new(Timestamp(0))),
        boot_id: [0; 16],
        latch: Default::default(),
        settings: Settings {
            enabled: true,
            run_bytes: 64 << 20,
            memory: 32 << 20,
            held: false,
            disk_critical: 0,
            segment_size: 0,
            started: 0,
            release_after: None,
        },
    });
    (r, w, job)
}

/// Steps `job` for `minutes` of the rig's clock, a minute a tick, as the job's waits allow.
pub(super) fn drive(r: &Rig, job: &mut Compactor, minutes: u32) {
    for _ in 0..minutes {
        r.clock.advance(Duration::from_secs(60));
        for _ in 0..20 {
            if job.next() == Next::Idle {
                break;
            }
            job.step();
        }
    }
}

fn removes_under_data(r: &Rig) -> usize {
    r.fs.ops()
        .iter()
        .filter(|o| o.op == FaultOp::Remove && o.path.to_string_lossy().contains("data"))
        .count()
}

#[test]
fn the_side_job_removes_the_retired_inputs_after_the_grace_hour() {
    let (r, w, mut job) = side_job("side-removes");
    drive(&r, &mut job, 50);
    assert_eq!(lock(&job.report()).removed, 0, "grace hour");
    drive(&r, &mut job, 30);
    // Q-7466: past the grace hour a removal waits for the settle of the merge's publish, made durable off this thread.
    // The wait is wall time; the clock moves at most `EXTRA` minutes, for the job's own retry waits, so removal is
    // pinned to minute 90 at the latest.
    const EXTRA: u32 = 10;
    let mut removed = false;
    for extra in 0..=EXTRA {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !removed && Instant::now() < deadline {
            for _ in 0..20 {
                if job.next() == Next::Idle {
                    break;
                }
                job.step();
            }
            removed = retired_on_disk(&r, &w.store_id) == 0;
            std::thread::sleep(Duration::from_millis(2));
        }
        if removed || extra == EXTRA {
            break;
        }
        r.clock.advance(Duration::from_secs(60));
    }
    assert!(removed, "retired inputs removed by minute {}", 80 + EXTRA);
    w.shutdown().unwrap();
}

#[test]
fn a_long_running_job_keeps_retired_inputs_for_the_hour_after_the_merge_record() {
    let (r, w, mut job) = side_job("side-long-running");
    job.started = crate::durable::release::Started(crate::env::Monotonic(0));
    assert!(
        job.clock.monotonic() >= super::super::GRACE,
        "the job started over an hour ago"
    );
    drive(&r, &mut job, 30);
    assert_eq!(lock(&job.report()).removed, 0, "grace hour from the merge");
    drive(&r, &mut job, 50);
    assert_eq!(retired_on_disk(&r, &w.store_id), 0);
    w.shutdown().unwrap();
}

#[test]
fn a_failed_lease_scan_removes_nothing() {
    let (r, w, mut job) = side_job("side-lease-scan");
    drive(&r, &mut job, 55);
    for _ in 0..5000 {
        r.fs.fail_nth(FaultOp::ReadDir, "leases", 0, std::io::ErrorKind::Other);
    }
    drive(&r, &mut job, 30);
    assert_eq!(lock(&job.report()).removed, 0);
    assert!(retired_on_disk(&r, &w.store_id) > 0);
    w.shutdown().unwrap();
}

#[test]
fn a_failing_unlink_is_tried_a_bounded_number_of_times_then_left_for_the_next_run() {
    let (r, w, mut job) = side_job("side-unlink");
    let on_disk = retired_on_disk(&r, &w.store_id);
    for _ in 0..1000 {
        r.fs.fail_nth(FaultOp::Remove, "data", 0, std::io::ErrorKind::Other);
    }
    let before = removes_under_data(&r);
    r.until("first unlink", || {
        drive(&r, &mut job, 1);
        removes_under_data(&r) > before
    });
    drive(&r, &mut job, 3);
    assert_eq!(
        lock(&job.report()).retire_given_up,
        0,
        "attempts are spaced by a growing wait"
    );
    drive(&r, &mut job, 180);
    let tries = removes_under_data(&r) - before;
    assert!(
        tries <= on_disk * super::super::retire::TRIES as usize,
        "{tries} unlinks for {on_disk} files"
    );
    assert_eq!(lock(&job.report()).retire_given_up, on_disk as u64);
    w.shutdown().unwrap();
}

#[test]
fn a_read_back_that_does_not_match_is_repeated_a_bounded_number_of_times() {
    let (r, w, mut job) = side_job("side-read-back");
    let c = r.catalogue(&w.store_id);
    let holder = c
        .files()
        .find(|e| {
            e.description.kind == kind::COMPACTED
                && e.retired.is_none()
                && e.description
                    .inputs
                    .iter()
                    .any(|i| i.kind == kind::COMPACTED)
        })
        .map(|e| {
            super::super::super::final_path(&r.dir, e.description.generation, e.description.file_id)
        })
        .expect("a merged file");
    {
        use kvik_log::fs::OpenMode;
        let f = r.fs.open(&holder, OpenMode::ReadWrite).unwrap();
        f.write_at(&[0xff; 8], 64).unwrap();
    }
    drive(&r, &mut job, 240);
    let drops = r.fs.cache_drops(&holder);
    assert!(
        (1..=super::super::retire::TRIES as u64).contains(&drops),
        "{drops} read-backs of a holder that never matches"
    );
    assert_eq!(lock(&job.report()).removed, 0);
    w.shutdown().unwrap();
}

#[test]
fn a_merge_whose_publish_was_never_settled_is_settled_by_the_job_then_its_inputs_removed() {
    let (r, w, mut job) = side_job_with("side-unsettled", true);
    drive(&r, &mut job, 80);
    assert_eq!(retired_on_disk(&r, &w.store_id), 0);
    w.shutdown().unwrap();
}

fn quarantines(r: &Rig, id: &[u8; 16]) -> Vec<kvik_files::quarantine::Quarantine> {
    use kvik_log::fs::OpenMode;
    let f = r.fs.open(&r.dir.join(MANIFEST), OpenMode::Read).unwrap();
    let bytes = super::super::super::run::read_whole(&*f).unwrap();
    read_image(&bytes, id)
        .unwrap()
        .records
        .iter()
        .filter_map(|x| kvik_files::quarantine::Quarantine::from_body(&x.record.body))
        .map(Result::unwrap)
        .collect()
}

/// The live merged file that holds the retired inputs, as the latch keys it.
fn merged_holder(r: &Rig, id: &[u8; 16]) -> (u32, u64) {
    let c = r.catalogue(id);
    let e = c
        .files()
        .find(|e| {
            e.description.kind == kind::COMPACTED
                && e.is_live()
                && e.description
                    .inputs
                    .iter()
                    .all(|i| i.kind == kind::COMPACTED)
        })
        .unwrap();
    (e.description.generation, e.description.file_id)
}

/// Takes `file`'s repair as tried, so that it stays quarantined.
fn no_repair(job: &mut Compactor, file: (u32, u64)) {
    job.repairs_tried.insert(FileRef {
        kind: kind::COMPACTED,
        file_id: file.1,
    });
}

#[test]
fn a_damaged_holder_keeps_its_inputs_and_gets_one_quarantine_record() {
    let (r, w, mut job) = side_job("side-damaged");
    let holder = merged_holder(&r, &w.store_id);
    no_repair(&mut job, holder);
    job.latch
        .mark_damaged(holder, "a block failed its checksum".into());
    drive(&r, &mut job, 90);
    assert_eq!(lock(&job.report()).removed, 0);
    assert!(retired_on_disk(&r, &w.store_id) > 0);
    let q = quarantines(&r, &w.store_id);
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].file.file_id, holder.1);
    w.shutdown().unwrap();
}

#[test]
fn a_quarantine_record_survives_a_restart_and_keeps_the_inputs_and_the_mark_without_a_second_record()
 {
    let (r, w, mut job) = side_job("side-quarantine-restart");
    let holder = merged_holder(&r, &w.store_id);
    no_repair(&mut job, holder);
    job.latch
        .mark_damaged(holder, "a block failed its checksum".into());
    drive(&r, &mut job, 5);
    let id = w.store_id;
    drop(job);
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    let (r, w, mut job) = job_on(r, w);
    no_repair(&mut job, holder);
    drive(&r, &mut job, 90);
    assert!(job.latch.damage(holder).is_some());
    assert_eq!(lock(&job.report()).removed, 0);
    assert!(retired_on_disk(&r, &id) > 0);
    assert_eq!(quarantines(&r, &id).len(), 1);
    w.shutdown().unwrap();
}

#[test]
fn a_quarantined_merged_file_is_replaced_by_one_holding_its_positions_and_its_inputs_then_leave() {
    let (r, w, mut job) = side_job("side-repair");
    let id = w.store_id;
    let holder = merged_holder(&r, &id);
    let before = r.catalogue(&id);
    let old = before
        .file(FileRef {
            kind: kind::COMPACTED,
            file_id: holder.1,
        })
        .unwrap()
        .clone();
    let old_layout = before.layout(old.description.file_ref()).unwrap().clone();
    job.latch
        .mark_damaged(holder, "a block failed its checksum".into());
    drive(&r, &mut job, 90);
    assert_eq!(lock(&job.report()).repaired, 1);
    let c = r.catalogue(&id);
    assert!(
        c.file(old.description.file_ref())
            .unwrap()
            .retired
            .is_some()
    );
    let new = c
        .live()
        .filter(|e| e.description.inputs == old.description.inputs)
        .max_by_key(|e| e.description.file_id)
        .unwrap();
    assert_ne!(new.description.file_id, old.description.file_id);
    assert_eq!(new.description.range, old.description.range);
    let mut l = c.layout(new.description.file_ref()).unwrap().clone();
    l.file_id = old_layout.file_id;
    assert_eq!(l, old_layout);
    assert_eq!(judge(&c), Judgement::Holds);
    // Q-4610: a lease the first writer left may name an epoch before the merge; it lapses an hour after the
    // job first scans it, past the grace hour.
    for _ in 0..12 {
        if lock(&job.report()).removed > 0 {
            break;
        }
        drive(&r, &mut job, 10);
    }
    assert!(
        lock(&job.report()).removed > 0,
        "the inputs leave under a sound holder"
    );
    assert_eq!(quarantines(&r, &id).len(), 1);
    w.shutdown().unwrap();
}

#[test]
fn a_quarantined_file_whose_input_is_gone_stays_quarantined_and_counts_a_failed_repair() {
    let (r, w, mut job) = side_job("side-repair-gone");
    let id = w.store_id;
    let holder = merged_holder(&r, &id);
    let c = r.catalogue(&id);
    let input = c
        .file(FileRef {
            kind: kind::COMPACTED,
            file_id: holder.1,
        })
        .unwrap()
        .description
        .inputs[0];
    let gen_of = c.file(input).unwrap().description.generation;
    r.fs.remove_file(&super::super::super::final_path(
        &r.dir,
        gen_of,
        input.file_id,
    ))
    .unwrap();
    job.latch
        .mark_damaged(holder, "a block failed its checksum".into());
    drive(&r, &mut job, 90);
    let report = job.report();
    let rep = lock(&report);
    assert_eq!((rep.repaired, rep.repairs_failed), (0, 1));
    drop(rep);
    let c = r.catalogue(&id);
    let f = FileRef {
        kind: kind::COMPACTED,
        file_id: holder.1,
    };
    assert!(c.file(f).unwrap().is_live());
    assert!(c.quarantined().contains_key(&f));
    assert!(!r.data().iter().any(|n| n.ends_with(".tmp")));
    w.shutdown().unwrap();
}

#[test]
fn a_quarantined_run_file_is_replaced_from_its_log_segments() {
    let r = listed_store("side-repair-run");
    let w = r.open(Job::On);
    let id = w.store_id;
    r.until("caught up", || r.caught_up(&id));
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    let (r, w, mut job) = job_on(r, w);
    let old = r
        .catalogue(&id)
        .live()
        .find(|e| e.description.kind == kind::COMPACTED)
        .unwrap()
        .clone();
    assert!(
        old.description
            .inputs
            .iter()
            .all(|i| i.kind == kind::LOG_SEGMENT)
    );
    let key = (old.description.generation, old.description.file_id);
    job.latch
        .mark_damaged(key, "a block failed its checksum".into());
    drive(&r, &mut job, 5);
    let report = job.report();
    let rep = lock(&report);
    assert_eq!(
        rep.repaired,
        1,
        "failed {} {:?} halt {:?} runs {} merges {} quarantined {:?}",
        rep.repairs_failed,
        rep.repair_error,
        rep.halt,
        rep.runs,
        rep.merges,
        r.catalogue(&id).quarantined()
    );
    drop(rep);
    let c = r.catalogue(&id);
    let new = c
        .live()
        .filter(|e| e.description.inputs == old.description.inputs)
        .max_by_key(|e| e.description.file_id)
        .unwrap();
    assert_eq!(new.description.class, old.description.class);
    assert_ne!(new.description.file_id, old.description.file_id);
    assert_eq!(new.description.range, old.description.range);
    assert_eq!(judge(&c), Judgement::Holds);
    w.shutdown().unwrap();
}

fn due_merge_over_a_marked_file(name: &str, corrupt: bool) {
    use kvik_log::fs::OpenMode;
    let r = three_runs(name);
    let w = r.open(Job::ListOnly);
    let id = w.store_id;
    let (r, w, mut job) = job_on(r, w);
    let x = r
        .catalogue(&id)
        .live()
        .find(|e| e.description.kind == kind::COMPACTED)
        .unwrap()
        .clone();
    let d = &x.description;
    if corrupt {
        let p = super::super::super::final_path(&r.dir, d.generation, d.file_id);
        let f = r.fs.open(&p, OpenMode::ReadWrite).unwrap();
        let len = f.len().unwrap();
        f.write_at(&[0xa5; 48], len / 2).unwrap();
        f.sync_all().unwrap();
    }
    r.clock.advance(Duration::from_secs(36_000));
    job.latch.mark_damaged(
        (d.generation, d.file_id),
        "a block failed its checksum".into(),
    );
    drive(&r, &mut job, 600);
    let report = job.report();
    let rep = lock(&report);
    assert_eq!(rep.repaired, 1, "{name}: {:?}", rep.repair_error);
    assert_eq!(rep.failed_runs, 0, "{name}");
    assert_eq!(
        rep.merges, 1,
        "{name}: the merge runs once the repair is in"
    );
    drop(rep);
    let c = r.catalogue(&id);
    assert!(!c.file(d.file_ref()).unwrap().is_live());
    assert_eq!(quarantines(&r, &id).len(), 1);
    w.shutdown().unwrap();
}

#[test]
fn a_due_merge_over_a_corrupt_file_waits_for_its_repair() {
    due_merge_over_a_marked_file("due-merge-corrupt", true);
}

#[test]
fn a_due_merge_never_takes_a_marked_readable_file_as_input() {
    due_merge_over_a_marked_file("due-merge-marked", false);
}

fn live_holders_of(r: &Rig, id: &[u8; 16], inputs: &[FileRef]) -> Vec<(u32, u64)> {
    r.catalogue(id)
        .live()
        .filter(|e| e.description.inputs == inputs)
        .map(|e| (e.description.generation, e.description.file_id))
        .collect()
}

#[test]
fn a_kill_at_any_file_operation_of_a_replacement_leaves_exactly_one_readable_holder_after_restart()
{
    let (base, w, mut job) = side_job("repair-faults");
    let id = w.store_id;
    let holder = merged_holder(&base, &id);
    no_repair(&mut job, holder);
    job.latch
        .mark_damaged(holder, "a block failed its checksum".into());
    drive(&base, &mut job, 5);
    drop(job);
    w.shutdown().unwrap();
    assert_eq!(quarantines(&base, &id).len(), 1);
    let inputs = base
        .catalogue(&id)
        .file(FileRef {
            kind: kind::COMPACTED,
            file_id: holder.1,
        })
        .unwrap()
        .description
        .inputs
        .clone();
    let mut n = 0;
    let mut completed = false;
    while !completed {
        let r = Rig {
            fs: base.fs.snapshot(),
            clock: base.clock.clone(),
            dir: base.dir.clone(),
        };
        r.fs.crash_after(n);
        let r = match r.try_open(Job::ListOnly) {
            Ok(w) if w.manifest.as_ref().is_some_and(|m| m.slot.is_some()) => {
                let (r, w, mut job) = job_on(r, w);
                drive(&r, &mut job, 30);
                completed = !r.fs.crashed();
                drop(job);
                drop(w);
                r
            }
            _ => r,
        };
        r.fs.restart();
        let w = r.open(Job::ListOnly);
        let (r, w, mut job) = job_on(r, w);
        drive(&r, &mut job, 30);
        drop(job);
        w.shutdown().unwrap();
        let live = live_holders_of(&r, &id, &inputs);
        assert_eq!(live.len(), 1, "at {n}: {live:?}");
        let p = super::super::super::final_path(&r.dir, live[0].0, live[0].1);
        assert!(r.fs.read(&p).is_some(), "at {n}: the holder is on disk");
        assert_eq!(quarantines(&r, &id).len(), 1, "at {n}");
        sound(&r, &id);
        n += 1;
    }
    assert!(n > 10, "the loop reached the replacement: {n}");
}

#[test]
fn bytes_damaged_on_disk_are_marked_by_a_read_then_repaired_and_the_range_reads_again() {
    use crate::QueryError;
    use crate::durable::read::source::{Pass, Read, Source};
    let r = three_runs("real-damage");
    let w = open_on_clock(&r).unwrap();
    let id = w.store_id;
    let job = w.job.clone().unwrap();
    r.until("merged", || {
        tick(&r);
        lock(&job).merges >= 1
    });
    w.shutdown().unwrap();
    // Readers' views name the epoch of the start (Q-4254): a restart lets the read meet the merged file.
    let w = open_on_clock(&r).unwrap();
    let job = w.job.clone().unwrap();
    let holder = merged_holder(&r, &id);
    let series: Vec<u32> = (0..64).collect();
    let rows = || {
        let reader = w.reader().unwrap();
        let v = reader.snapshot().unwrap();
        let pass = Pass {
            series: &series,
            from: i64::MIN,
            to: i64::MAX,
            above: None,
            upto: v.cut().durable,
            revisions: false,
        };
        let mut src = reader.chunk_source(&v, false);
        match src.read(&pass, u64::MAX / 4, 0)? {
            Read::Rows(rows) => Ok(rows.len()),
            Read::TooMany => panic!("within the budget"),
        }
    };
    let before: usize = rows().unwrap();
    assert!(before > 0);
    let p = super::super::super::final_path(&r.dir, holder.0, holder.1);
    let bytes = r.fs.read(&p).unwrap();
    r.fs.poke(&p, 16, &vec![0xa5; bytes.len() - 32]);
    let damaged = rows();
    assert!(
        matches!(damaged, Err(QueryError::Corrupt { .. })),
        "{damaged:?} {holder:?} {before}"
    );
    r.until("repaired", || {
        tick(&r);
        lock(&job).repaired >= 1
    });
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    let reader = w.reader().unwrap();
    let v = reader.snapshot().unwrap();
    let pass = Pass {
        series: &series,
        from: i64::MIN,
        to: i64::MAX,
        above: None,
        upto: v.cut().durable,
        revisions: false,
    };
    match reader.chunk_source(&v, false).read(&pass, u64::MAX / 4, 0) {
        Ok(Read::Rows(rows)) => assert_eq!(rows.len(), before),
        other => panic!("{other:?}"),
    }
    drop(reader);
    w.shutdown().unwrap();
    assert_eq!(quarantines(&r, &id).len(), 1);
    sound(&r, &id);
}
