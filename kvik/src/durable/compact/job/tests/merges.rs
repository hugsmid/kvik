use kvik_chunk::file::Level;
use kvik_files::compaction::{Judgement, judge};

use kvik_log::fs::FaultOp;

use super::*;

mod announce;
mod backup;
mod kept;
mod listing;
mod lost;
mod marks;
mod order;
mod release;
mod repair;
mod repair_stats;
mod served;
mod stepped;
use repair::{merged_holder, quarantines};
mod unsupported;
mod upper;

/// A store with three runs of today, compacted, the job closed.
pub(super) fn three_runs(name: &str) -> Rig {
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
pub(super) fn retired_on_disk(r: &Rig, id: &[u8; 16]) -> usize {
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
pub(super) fn open_on_clock(r: &Rig) -> Result<Arc<Writer>, crate::OpenError> {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    // A look moves the clock a minute, in which a step may stand: its pacing by the share would wait out twenty.
    let (fs, limits) = (Arc::new(r.fs.clone()), crate::config::Limits::default());
    let w = r.try_open_with_share(fs, Job::On, limits, Some(1.0));
    super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    w
}

pub(super) fn tick(r: &Rig) {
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
        let step = next_crash(&r.fs, 1);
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
        n += step;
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
pub(super) fn side_job(name: &str) -> (Rig, Arc<Writer>, Compactor) {
    side_job_with(name, false)
}

/// As `side_job`; with `unsettle`, the empty record that settled the merge is cut off, as by a crash between the
/// publish's sync and its settle.
fn side_job_with(name: &str, unsettle: bool) -> (Rig, Arc<Writer>, Compactor) {
    let r = three_runs(name);
    // Q-7466: the merge falls due well inside this writer's grace hour, so its own job cannot remove the inputs;
    // 55 ticks keep the fixture inside that hour. The job is stepped here as well, so a tick passes only once it has
    // nothing due: its own thread can be too late for all of them (Q-13884).
    r.clock.advance(Duration::from_secs(150 * 60));
    let w = open_on_clock(&r).unwrap();
    let job = w.job.clone().unwrap();
    let mut task = super::Shared(w.job_task.clone().unwrap());
    let mut ticks = 0;
    r.until("merged", || {
        super::drive(&mut task);
        if ticks < 55 {
            tick(&r);
            ticks += 1;
        } else {
            // An idle job is asked again a second of this clock later.
            r.clock.advance(Duration::from_millis(10));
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
    let bytes = kvik_log::fs::read_whole(&*f, kvik_log::fs::NO_LIMIT).unwrap();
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
pub(super) fn job_on(r: Rig, w: Arc<Writer>) -> (Rig, Arc<Writer>, Compactor) {
    job_with(r, w, false)
}

/// As `job_on`; with `release`, `log.release_after` is seven days and the executor reads the rig's clock.
fn job_with(r: Rig, w: Arc<Writer>, release: bool) -> (Rig, Arc<Writer>, Compactor) {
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
        env_clock: if release {
            Arc::new(r.clock.clone())
        } else {
            Arc::new(crate::env::ManualClock::new(Timestamp(0)))
        },
        boot_id: [0; 16],
        latch: Default::default(),
        gauge: Default::default(),
        copy: crate::durable::repair_copy::Shared::unset(),
        settings: Settings {
            enabled: true,
            run_bytes: 64 << 20,
            memory: 32 << 20,
            held: false,
            disk_critical: 0,
            disk_low: (0, 0),
            segment_size: 0,
            started: 0,
            release_after: release.then_some(Duration::from_secs(7 * 24 * 3_600)),
            upper: false,
            size_cap: crate::durable::compact::merge::SIZE_CAP,
        },
    });
    (r, w, job)
}

/// Steps `job` for `minutes` of the rig's clock, a minute a tick, as the job's waits allow.
pub(super) fn drive(r: &Rig, job: &mut Compactor, minutes: u32) {
    // The store's own threads take the slot too, and every retry of this clock can pass while one of them holds it.
    let until = Instant::now() + Duration::from_secs(5);
    for _ in 0..minutes {
        let slot = job.ctx.get().map(|c| c.slot.clone());
        while slot.as_ref().is_some_and(|s| s.drive().is_err()) && Instant::now() < until {
            std::thread::yield_now();
        }
        r.clock.advance(Duration::from_secs(60));
        for _ in 0..500 {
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
    // The settle is made durable off this thread (Q-7466): wait on the state, not on the simulated minutes.
    let deadline = Instant::now() + Duration::from_secs(10);
    while retired_on_disk(&r, &w.store_id) != 0 && Instant::now() < deadline {
        drive(&r, &mut job, 1);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(retired_on_disk(&r, &w.store_id), 0);
    w.shutdown().unwrap();
}
