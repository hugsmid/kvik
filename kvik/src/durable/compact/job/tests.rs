use std::collections::BTreeMap;
use std::path::PathBuf;
use std::task::{Context, Poll, Waker};
use std::time::Instant;

use kvik_files::catalogue::Catalogue;
use kvik_files::compaction::compacted_through;
use kvik_files::image::read as read_image;
use kvik_files::release::Backup;
use kvik_log::fs::{FaultOp, MemFs};
use kvik_log::name::SegmentName;
use kvik_log::store::{LOG_DIR, MANIFEST};

use super::super::super::{Emitted, Writer};
use super::super::run::DATA_DIR;
use super::*;
use crate::config::{CompactionConfig, LogConfig, StoreConfig};
use crate::env::{Env, ManualClock};
use crate::health::{CompactionCause, Health, Reason};
use crate::series::{Kind, SeriesSpec};
use crate::time::Timestamp;
use crate::types::{Intent, Reading, SeriesId, Value};

mod cleanup;
mod clock_jump;
mod lease_clock;
mod panicked;
mod release_default;
mod release_merge;
mod release_seed;

const SEAL: Duration = Duration::from_millis(200);

struct Rig {
    fs: MemFs,
    clock: ManualClock,
    dir: PathBuf,
}

fn rig(name: &str) -> Rig {
    Rig {
        fs: MemFs::new(),
        clock: ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap()),
        dir: PathBuf::from(format!("durable-unit/job/{name}")),
    }
}

/// `compaction.enabled` on, or only the manifest writer and the listing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Job {
    On,
    ListOnly,
    /// `ListOnly` with the summary tree off: its checkpoints refresh the store's reader when a test may not expect it.
    ListAlone,
    /// `ListOnly` with a seal timer long enough for several batches in a segment on a busy machine.
    ListLong,
    /// On, with the maintenance share at its floor: only a settle makes progress quickly.
    Slow,
    /// On through `compaction.enabled` alone.
    ConfigOnly,
    /// Neither the chunk job nor compaction.
    Off,
    /// On, with `log.release_after` at one day.
    Release,
    /// On, with `log.release_after` unset.
    ReleaseOff,
}

/// Job retries of the clock per look: under half the store reader's lease refresh (`start.rs`), so a look never
/// skips a lease turn, and the hold the release waits out takes tens of looks rather than thousands.
pub(super) const LOOK: u32 = 15;

/// Steps the job until nothing is due, as the maintenance thread does without its idle recheck on wall time.
pub(super) fn drive(task: &mut Shared) {
    while task.next() != Next::Idle {
        task.step();
    }
}

/// Takes a step of `job`, again while it meets the manifest held by a thread of the store: such a step did nothing.
fn when_free(job: &mut Compactor, mut step: impl FnMut(&mut Compactor)) {
    let deadline = Instant::now() + Duration::from_secs(60);
    job.met_it_held();
    loop {
        step(job);
        if !job.met_it_held() {
            return;
        }
        assert!(Instant::now() < deadline, "the manifest is never free");
        std::thread::sleep(Duration::from_micros(50));
    }
}

fn plan_when_free(job: &mut Compactor) {
    when_free(job, |job| {
        job.state = State::Plan;
        job.plan();
    });
}

impl Rig {
    fn try_open(&self, job: Job) -> Result<Arc<Writer>, crate::OpenError> {
        self.try_open_with(job, crate::config::Limits::default())
    }

    fn try_open_with(
        &self,
        job: Job,
        limits: crate::config::Limits,
    ) -> Result<Arc<Writer>, crate::OpenError> {
        self.try_open_on(Arc::new(self.fs.clone()), job, limits)
    }

    fn try_open_on(
        &self,
        fs: Arc<dyn Fs>,
        job: Job,
        limits: crate::config::Limits,
    ) -> Result<Arc<Writer>, crate::OpenError> {
        self.try_open_with_share(fs, job, limits, None)
    }

    /// `share` is the maintenance share, `None` the default.
    fn try_open_with_share(
        &self,
        fs: Arc<dyn Fs>,
        job: Job,
        limits: crate::config::Limits,
        share: Option<f64>,
    ) -> Result<Arc<Writer>, crate::OpenError> {
        Writer::open(&self.config(fs, job, limits, share))
    }

    /// Opens on the boot after the one of [`Rig::open`], as after a power loss.
    fn open_rebooted(&self, job: Job) -> Arc<Writer> {
        let fs = Arc::new(self.fs.clone());
        let mut config = self.config(fs, job, crate::config::Limits::default(), None);
        config.env.reboot();
        let before = self.mark_boot();
        let w = Writer::open(&config).unwrap();
        assert_ne!(self.mark_boot(), before, "the start is on another boot");
        w
    }

    /// The boot the mark names.
    fn mark_boot(&self) -> [u8; 16] {
        let id = kvik_log::store::read_descriptor(&self.fs, &self.dir)
            .unwrap()
            .store_id;
        let p = self.dir.join(kvik_log::store::LOG_DIR);
        let b = self.fs.read(&p.join(kvik_log::store::MARK)).unwrap();
        kvik_log::mark::read_mark(&b, &id)
            .unwrap()
            .unwrap()
            .1
            .boot_id
    }

    fn config(
        &self,
        fs: Arc<dyn Fs>,
        job: Job,
        limits: crate::config::Limits,
        share: Option<f64>,
    ) -> StoreConfig {
        let mut env = Env::test(self.clock.clone());
        env.fs = fs;
        let log = LogConfig {
            seal_interval: if job == Job::ListLong { 5 * SEAL } else { SEAL },
            release_after: match job {
                Job::Release => Some(Duration::from_secs(24 * 3_600)),
                Job::ReleaseOff => None,
                _ => LogConfig::default().release_after,
            },
            ..LogConfig::default()
        };
        let mut config = StoreConfig::new(&self.dir, "Etc/UTC")
            .create_if_missing(true)
            .env(env)
            .log(log)
            .limits(limits);
        // The scheduled check takes the manifest slot between steps, so a hand-driven job's step counts would vary.
        config.scrub.period = None;
        config.chunk_job = !matches!(job, Job::ConfigOnly | Job::Off);
        config.compaction = CompactionConfig::default().enabled(!matches!(
            job,
            Job::ListOnly | Job::ListAlone | Job::ListLong | Job::Off
        ));
        config.tree = config.tree.enabled(job != Job::ListAlone);
        if job == Job::Slow {
            config.maintenance = crate::config::MaintenanceConfig::default()
                .cpu_share(1e-6)
                .io_rate(128 << 10);
        }
        if let Some(s) = share {
            config.maintenance = config.maintenance.cpu_share(s);
        }
        config
    }

    fn open(&self, job: Job) -> Arc<Writer> {
        self.try_open(job).unwrap()
    }

    fn until(&self, what: &str, mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(120);
        while !f() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Emits a fact and waits until its segment is sealed: the timer of a batch before it can seal another first.
    fn seal(&self, w: &Arc<Writer>, id: SeriesId, t: i64) {
        emit(w, id, t);
        let p = w.log().as_ref().unwrap().stats().durable;
        self.until("the fact's segment sealed", || self.sealed_through(p));
    }

    fn sealed_through(&self, p: kvik_log::writer::Position) -> bool {
        let log = self.dir.join(LOG_DIR);
        let holds = |name: &str| {
            SegmentName::parse(name).is_some_and(|n| n.sealed && n.generation == p.generation)
                && kvik_log::directory::catalogue::read_trailer(&self.fs, &log.join(name))
                    .is_some_and(|(_, t)| t.last_sequence >= p.sequence)
        };
        let names = self.fs.read_dir(&log).unwrap();
        names.iter().any(|e| holds(&e.name))
    }

    fn catalogue(&self, store_id: &[u8; 16]) -> Catalogue {
        let bytes = self.fs.read(&self.dir.join(MANIFEST)).unwrap_or_default();
        let image = read_image(&bytes, store_id).unwrap();
        Catalogue::replay(image.records.iter().map(|p| &p.record)).unwrap()
    }

    fn listed(&self, store_id: &[u8; 16]) -> usize {
        self.catalogue(store_id)
            .files()
            .filter(|e| e.description.kind == kind::LOG_SEGMENT)
            .count()
    }

    /// The last sequence of each generation's listed segments.
    fn listed_end(&self, store_id: &[u8; 16]) -> BTreeMap<u32, u64> {
        let c = self.catalogue(store_id);
        let mut out = BTreeMap::new();
        for e in c
            .files()
            .filter(|e| e.description.kind == kind::LOG_SEGMENT)
        {
            if let Some((_, (g, s))) = e.description.range {
                let v = out.entry(g).or_insert(0);
                *v = s.max(*v);
            }
        }
        out
    }

    fn caught_up(&self, store_id: &[u8; 16]) -> bool {
        let end = self.listed_end(store_id);
        !end.is_empty() && compacted_through(&self.catalogue(store_id)) == end
    }

    fn segments(&self) -> BTreeMap<String, Vec<u8>> {
        self.fs
            .read_dir(&self.dir.join(LOG_DIR))
            .unwrap()
            .into_iter()
            .filter(|e| SegmentName::parse(&e.name).is_some_and(|n| n.sealed))
            // A running job's release may unlink a segment between the listing and its read; it is gone.
            .filter_map(|e| {
                let b = self.fs.read(&self.dir.join(LOG_DIR).join(&e.name))?;
                Some((e.name, b))
            })
            .collect()
    }

    fn data(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .fs
            .read_dir(&self.dir.join(DATA_DIR))
            .map(|d| d.into_iter().map(|e| e.name).collect())
            .unwrap_or_default();
        v.sort();
        v
    }

    /// R-1 by inputs: every listed segment within C(g) is an input of the live files of exactly one publish, and none
    /// above C(g) is; R-3: `data/` holds exactly the live compacted files.
    fn check(&self, store_id: &[u8; 16]) {
        let c = self.catalogue(store_id);
        let through = compacted_through(&c);
        let live: Vec<_> = c
            .live()
            .filter(|e| e.description.kind == kind::COMPACTED)
            .collect();
        for e in c
            .files()
            .filter(|e| e.description.kind == kind::LOG_SEGMENT)
        {
            let d = &e.description;
            let Some((_, (g, last))) = d.range else {
                continue;
            };
            let holders: std::collections::BTreeSet<_> = live
                .iter()
                .filter(|f| f.description.inputs.contains(&d.file_ref()))
                .map(|f| f.published)
                .collect();
            let holders = holders.len();
            let within = through.get(&g).is_some_and(|t| last <= *t);
            assert_eq!(holders, usize::from(within), "segment {}", d.file_id);
        }
        let mut named: Vec<String> = live
            .iter()
            .map(|e| {
                let d = &e.description;
                super::super::final_path(&self.dir, d.generation, d.file_id)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        named.sort();
        assert_eq!(self.data(), named, "data/ at rest");
    }
}

/// How far past a crash to crash next: `step`, but 16 operations inside the zero-fill of a segment, whose writes are
/// alike. The first and last 16 writes of a fill keep `step`.
fn next_crash(fs: &MemFs, step: usize) -> usize {
    const LEN: u64 = 64 << 10;
    let done: Vec<_> = fs.ops().into_iter().filter(|o| o.ok).collect();
    let in_fill = done.last_chunk::<16>().is_some_and(|last| {
        last.iter()
            .all(|o| o.op == FaultOp::Write && o.len == LEN && o.path == last[0].path)
            && last[15].offset + 33 * LEN <= LogConfig::default().segment_size
    });
    if in_fill { 16 } else { step }
}

/// Waits until the log's maintenance thread has created the segment ahead of use and no operation has run for a
/// while, so that a countdown set next counts the caller's operations only (Q-10552).
fn await_segment_ahead(r: &Rig) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut seen = usize::MAX;
    loop {
        let ops = r.fs.ops();
        let newest = ops
            .iter()
            .filter(|o| o.path.extension().is_some_and(|e| e == "open"))
            .max_by(|a, b| a.path.file_name().cmp(&b.path.file_name()))
            .map(|o| o.path.clone());
        let created = newest.is_some_and(|p| {
            let last = ops.iter().rposition(|o| o.path == p).unwrap();
            ops[last].op == FaultOp::Sync
                && ops[last..]
                    .iter()
                    .any(|o| o.op == FaultOp::SyncDir && p.parent() == Some(o.path.as_path()))
        });
        if created && ops.len() == seen {
            return;
        }
        seen = ops.len();
        assert!(
            Instant::now() < deadline,
            "the segment ahead is never created"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The last operation done before a crash, and the name of its file; `None` if there was no crash.
fn crashed_after(fs: &MemFs) -> Option<(FaultOp, String)> {
    let o = fs.ops().pop().filter(|_| fs.crashed())?;
    Some((o.op, o.path.file_name()?.to_string_lossy().into_owned()))
}

fn wait(e: Emitted) {
    if let Emitted::Queued(mut q) = e {
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(r) = q.poll(&mut cx) {
                q.finish(r).unwrap();
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn emit(w: &Arc<Writer>, id: SeriesId, t: i64) {
    let r = Reading::new(id, Timestamp(t), Value::Text(format!("R-{t:04}")));
    wait(w.emit(&[r], Intent::Normal, true).unwrap());
}

fn define(w: &Writer) -> SeriesId {
    w.define(&SeriesSpec::new("a/b/note", Kind::Text, ""))
        .unwrap()
}

/// A store with three listed, uncompacted segments, shut down.
fn listed_store(name: &str) -> Rig {
    let r = rig(name);
    let w = r.open(Job::ListOnly);
    let id = define(&w);
    emit(&w, id, 0);
    for t in 1..=3 {
        r.seal(&w, id, t);
    }
    let n = r.segments().len();
    r.until("all listed", || r.listed(&w.store_id) == n);
    w.shutdown().unwrap();
    r
}

#[test]
fn listed_segments_are_compacted_once_each_and_inputs_stay_byte_identical() {
    let r = listed_store("once");
    let before = r.segments();
    let w = r.open(Job::On);
    r.until("C(g) at the last listed segment", || {
        r.caught_up(&w.store_id)
    });
    let id = w.store_id;
    w.shutdown().unwrap();
    r.check(&id);
    let after = r.segments();
    for (name, bytes) in &before {
        assert_eq!(after.get(name), Some(bytes), "R-2: {name}");
    }
    let files = r.data();
    assert!(!files.is_empty());
    let w = r.open(Job::On);
    std::thread::sleep(Duration::from_millis(300));
    w.shutdown().unwrap();
    assert_eq!(r.data(), files, "a restart compacts nothing again");
    r.check(&id);
}

#[test]
fn segments_sealed_while_the_job_runs_are_compacted_in_turn() {
    let r = rig("live");
    let w = r.open(Job::On);
    let id = define(&w);
    emit(&w, id, 0);
    for t in 1..=4 {
        r.seal(&w, id, t);
    }
    let n = r.segments().len();
    r.until("caught up", || {
        r.listed(&w.store_id) == n && r.caught_up(&w.store_id)
    });
    let report = lock(w.job.as_ref().unwrap()).clone();
    assert!(report.runs >= 1, "{report:?}");
    assert!(report.chunk_bytes > 0);
    let store = w.store_id;
    w.shutdown().unwrap();
    r.check(&store);
}

#[test]
fn with_compaction_off_listing_goes_on_and_no_chunk_file_is_written() {
    let r = listed_store("off");
    let w = r.open(Job::ListOnly);
    std::thread::sleep(Duration::from_millis(300));
    let id = w.store_id;
    w.shutdown().unwrap();
    assert!(r.data().is_empty());
    assert!(compacted_through(&r.catalogue(&id)).is_empty());
}

#[test]
fn a_kill_at_any_file_operation_of_the_job_leaves_a_store_that_catches_up_with_r1_to_r3() {
    let base = listed_store("faults");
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
        if let Ok(w) = r.try_open(Job::On) {
            let id = w.store_id;
            r.until("crashed or caught up", || {
                r.fs.crashed() || r.caught_up(&id)
            });
            completed = !r.fs.crashed();
            drop(w);
        }
        let step = next_crash(&r.fs, 3);
        r.fs.restart();
        let w = r.open(Job::On);
        let id = w.store_id;
        r.until("caught up after the kill", || r.caught_up(&id));
        w.shutdown().unwrap();
        r.check(&id);
        let after = r.segments();
        for (name, bytes) in &before {
            assert_eq!(after.get(name), Some(bytes), "R-2 at {n}: {name}");
        }
        n += step;
    }
    assert!(n > 30, "the loop reached past the open: {n}");
}

#[test]
fn a_held_manifest_is_reported_as_the_cause_past_the_lag_limit() {
    let hour = i64::try_from(LAG_LIMIT.as_nanos()).unwrap();
    let mut rep = Report {
        halt: Some(Halt::Held),
        waiting_since: Some(0),
        ..Report::default()
    };
    assert_eq!(
        rep.behind(hour + 1),
        Some((LAG_LIMIT + Duration::from_nanos(1), CompactionCause::Held))
    );
}

#[test]
fn the_lag_reason_raises_above_an_hour_and_clears_only_below_half_an_hour() {
    let hour = i64::try_from(LAG_LIMIT.as_nanos()).unwrap();
    let mut rep = Report {
        waiting_since: Some(0),
        ..Report::default()
    };
    assert_eq!(rep.behind(hour), None, "at the limit");
    assert!(rep.behind(hour + 1).is_some());
    rep.waiting_since = Some(hour / 2);
    assert!(rep.behind(hour + 1).is_some(), "lag just over half: held");
    rep.waiting_since = Some(hour / 2 + 2);
    assert_eq!(rep.behind(hour + 1), None, "below half: cleared");
    rep.waiting_since = None;
    assert_eq!(rep.behind(hour * 5), None, "nothing waits");
}

#[test]
fn a_store_out_of_room_makes_no_run_and_reports_compaction_behind_after_an_hour() {
    let r = listed_store("health");
    let limits = crate::config::Limits::default();
    r.fs.set_free_space(limits.disk_critical + (1 << 20));
    let w = r.open(Job::On);
    r.until("out of space found", || {
        lock(w.job.as_ref().unwrap()).halt == Some(Halt::OutOfSpace)
    });
    assert!(r.data().is_empty(), "no run without room");
    r.clock.advance(Duration::from_secs(2 * 3_600));
    let behind = |h: Health| match h {
        Health::Degraded { reasons } | Health::ReadOnly { reasons, .. } => {
            reasons.into_iter().find_map(|x| match x {
                Reason::CompactionBehind { cause, .. } => Some(cause),
                _ => None,
            })
        }
        _ => None,
    };
    assert_eq!(behind(w.health()), Some(CompactionCause::OutOfSpace));
    let m = w.stats().maintenance;
    assert!(m.lag >= Duration::from_secs(2 * 3_600), "{m:?}");
    let (creation, seal) = w.log().as_ref().unwrap().maint_wait_totals();
    assert_eq!(m.seal_waits, crate::health::Waits::of(seal));
    assert_eq!(m.creation_waits, crate::health::Waits::of(creation));
    w.shutdown().unwrap();
}

#[test]
fn room_counts_a_quarter_of_the_input_against_the_critical_mark_plus_a_segment() {
    let r = rig("room");
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let clock: Arc<dyn Clock> = Arc::new(kvik_log::writer::SystemClock::default());
    let ctx = Handle::default();
    let job = Compactor::new(Parts {
        lister: Lister::new(ctx.clone(), fs.clone(), r.dir.join(LOG_DIR), clock.clone()),
        ctx,
        fs,
        dir: r.dir.clone(),
        store_id: [1; 16],
        generation: 1,
        clock,
        engine: Arc::new(crate::env::SystemClock::default()),
        set_aside: Arc::new(SetAside::new(vec![])),
        env_clock: Arc::new(crate::env::ManualClock::new(Timestamp(0))),
        boot_id: [0; 16],
        latch: Arc::default(),
        gauge: Default::default(),
        copy: crate::durable::repair_copy::Shared::unset(),
        settings: Settings {
            enabled: true,
            run_bytes: 1,
            memory: 32 << 20,
            held: false,
            disk_critical: 100,
            disk_low: (0, 0),
            segment_size: 1_000,
            started: 0,
            release_after: None,
            upper: false,
            size_cap: crate::durable::compact::merge::SIZE_CAP,
        },
    });
    let seg = |len| super::super::plan::Candidate {
        generation: 1,
        file_id: 1,
        path: PathBuf::new(),
        seal: Some((
            len,
            kvik_log::body::Trailer {
                entry_count: 0,
                first_sequence: 0,
                last_sequence: 0,
                first_commit_time: 0,
                last_commit_time: 0,
                batch_count: 0,
                index_offset: 0,
                file_crc32c: 0,
            },
        )),
        listed: true,
        range: None,
        gaps: Default::default(),
    };
    r.fs.set_free_space(1_201);
    assert!(
        job.room(run_output(&[seg(400)]), None),
        "1,201 less 100 is above 1,100"
    );
    assert!(
        !job.room(run_output(&[seg(404)]), None),
        "1,201 less 101 is not above 1,100"
    );
}

#[test]
fn room_pauses_at_the_low_mark_while_release_is_off_or_a_backup_holds_it() {
    let r = rig("room-low");
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let clock: Arc<dyn Clock> = Arc::new(kvik_log::writer::SystemClock::default());
    let ctx = Handle::default();
    let mut job = Compactor::new(Parts {
        lister: Lister::new(ctx.clone(), fs.clone(), r.dir.join(LOG_DIR), clock.clone()),
        ctx,
        fs,
        dir: r.dir.clone(),
        store_id: [1; 16],
        generation: 1,
        clock,
        engine: Arc::new(crate::env::SystemClock::default()),
        set_aside: Arc::new(SetAside::new(vec![])),
        env_clock: Arc::new(crate::env::ManualClock::new(Timestamp(0))),
        boot_id: [0; 16],
        latch: Arc::default(),
        gauge: Default::default(),
        copy: crate::durable::repair_copy::Shared::unset(),
        settings: Settings {
            enabled: true,
            run_bytes: 1,
            memory: 32 << 20,
            held: false,
            disk_critical: 100,
            disk_low: (5, 2_000),
            segment_size: 1_000,
            started: 0,
            release_after: None,
            upper: false,
            size_cap: crate::durable::compact::merge::SIZE_CAP,
        },
    });
    r.fs.set_total_space(100_000);
    r.fs.set_free_space(4_999);
    assert!(!job.room(0, None), "5 % of 100,000 is 5,000");
    r.fs.set_free_space(5_000);
    assert!(job.room(0, None), "at the mark, not below it");
    r.fs.set_total_space(0);
    r.fs.set_free_space(1_999);
    assert!(
        !job.room(0, None),
        "an unknown total leaves the 2,000 bytes"
    );
    r.fs.set_free_space(2_000);
    assert!(job.room(0, None));
    r.fs.set_total_space(100_000);
    r.fs.set_free_space(1_201);
    job.settings.release_after = Some(Duration::from_secs(1));
    assert!(
        job.room(0, None),
        "with release on, only the critical mark plus a segment holds it (Q-8160)"
    );
    let up = Backup {
        attached: true,
        uploaded_through: 0,
        stalled: false,
    };
    assert!(
        job.room(0, Some(up)),
        "a backup that uploads lets release free space"
    );
    for held in [
        Backup {
            attached: false,
            ..up
        },
        Backup {
            stalled: true,
            ..up
        },
    ] {
        assert!(!job.room(0, Some(held)), "Q-11541: {held:?} frees nothing");
    }
    r.fs.set_free_space(5_000);
    assert!(job.room(
        0,
        Some(Backup {
            attached: false,
            ..up
        })
    ));
}

#[test]
fn the_configuration_defaults_and_the_lag_reason_read_as_documented() {
    let c = StoreConfig::default();
    assert_eq!(
        format!("{:?} {:?}", c.compaction, c.maintenance),
        "CompactionConfig { enabled: false, run_bytes: 67108864 } \
         MaintenanceConfig { cpu_share: None, io_rate: 8388608, memory: 33554432 }"
    );
    let r = Reason::CompactionBehind {
        lag: Duration::from_secs(4_000),
        cause: CompactionCause::Stalled { file_id: 7 },
    };
    assert_eq!(
        r.to_string(),
        "compaction 4000 s behind: stalled at segment 7"
    );
}

#[test]
fn every_publish_record_is_settled_by_a_synced_successor() {
    let r = listed_store("settled");
    let w = r.open(Job::On);
    r.until("caught up", || r.caught_up(&w.store_id));
    let id = w.store_id;
    w.shutdown().unwrap();
    let bytes = r.fs.read(&r.dir.join(MANIFEST)).unwrap();
    let records: Vec<_> = read_image(&bytes, &id).unwrap().records;
    let publishes: Vec<usize> = records
        .iter()
        .enumerate()
        .filter(|(_, p)| matches!(p.record.body, kvik_files::record::Body::Publish(_)))
        .map(|(i, _)| i)
        .collect();
    assert!(!publishes.is_empty());
    assert!(
        publishes.iter().all(|i| i + 1 < records.len()),
        "{publishes:?} of {}",
        records.len()
    );
}

#[test]
fn a_held_manifest_makes_no_run() {
    let r = listed_store("held-run");
    let w = r.open(Job::ListOnly);
    let ctx = Handle::default();
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let _ = ctx.set(super::super::super::manifest::listing::Ctx {
        slot,
        watch: w.log().as_ref().unwrap().watch(),
    });
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let clock: Arc<dyn Clock> = Arc::new(kvik_log::writer::SystemClock::default());
    let mut job = Compactor::new(Parts {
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
        engine: Arc::new(crate::env::SystemClock::default()),
        set_aside: Arc::new(SetAside::new(vec![])),
        env_clock: Arc::new(crate::env::ManualClock::new(Timestamp(0))),
        boot_id: [0; 16],
        latch: Arc::default(),
        gauge: Default::default(),
        copy: crate::durable::repair_copy::Shared::unset(),
        settings: Settings {
            enabled: true,
            run_bytes: 64 << 20,
            memory: 32 << 20,
            held: true,
            disk_critical: 0,
            disk_low: (0, 0),
            segment_size: 0,
            started: 0,
            release_after: None,
            upper: false,
            size_cap: crate::durable::compact::merge::SIZE_CAP,
        },
    });
    r.until("held found", || {
        // The store's own lister may hold the slot, and the plan then waits a minute of the real clock.
        job.replan();
        if job.next() != Next::Idle {
            job.step();
        }
        lock(&job.report()).halt == Some(Halt::Held)
    });
    for _ in 0..50 {
        if job.next() != Next::Idle {
            job.step();
        }
    }
    assert!(r.data().is_empty(), "no run while held");
    assert!(lock(&job.report()).waiting_since.is_some());
    w.shutdown().unwrap();
}

#[test]
fn settle_returns_with_every_segment_sealed_at_the_call_compacted_and_seals_none() {
    let r = rig("settle");
    super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r.open(Job::Slow);
    let sealed = |w: &Writer| w.log().as_ref().unwrap().stats().sealed_segments;
    let id = define(&w);
    emit(&w, id, 0);
    // One advance of exactly SEAL per seal, then the clock stands still: `sealed_segments` counts a seal when its
    // job is done, after the roll, so advancing until the count moved could carry the clock past the next segment's
    // seal time, and its first batch would then be due a timed seal during the settle (log rule, not a settle seal).
    for t in 1..=3 {
        let before = sealed(&w);
        emit(&w, id, t);
        r.clock.advance(SEAL);
        r.until("a segment sealed on the test clock", || sealed(&w) > before);
    }
    r.until("every sealed segment under its sealed name", || {
        r.segments().len() as u64 == sealed(&w)
    });
    emit(&w, id, 10);
    let at_call = sealed(&w);
    let target: Vec<String> = r.segments().into_keys().collect();
    w.settle_job().unwrap();
    let c = r.catalogue(&w.store_id);
    let through = compacted_through(&c);
    for name in &target {
        let n = SegmentName::parse(name).unwrap();
        let last = c
            .file(kvik_files::desc::FileRef {
                kind: kind::LOG_SEGMENT,
                file_id: n.file_id,
            })
            .and_then(|e| e.description.range)
            .map(|r| r.1.1);
        assert!(
            last.is_some_and(|l| through.get(&n.generation).is_some_and(|t| l <= *t)),
            "{name} within C(g) when settle returns"
        );
    }
    assert_eq!(sealed(&w), at_call, "no early seal");
    let store = w.store_id;
    w.shutdown().unwrap();
    super::super::super::LOG_ON_ENV_CLOCK.set(false);
    r.check(&store);
}

#[test]
fn settles_on_two_threads_beside_the_maintenance_thread_leave_r1_to_r3() {
    let r = listed_store("settle-two");
    let w = r.open(Job::On);
    let (a, b) = (w.clone(), w.clone());
    let ta = std::thread::spawn(move || a.settle_job());
    let tb = std::thread::spawn(move || b.settle_job());
    ta.join().unwrap().unwrap();
    tb.join().unwrap().unwrap();
    assert!(r.caught_up(&w.store_id));
    let store = w.store_id;
    w.shutdown().unwrap();
    r.check(&store);
}

#[test]
fn settle_with_compaction_off_returns_and_writes_no_chunk_file() {
    let r = listed_store("settle-off");
    let w = r.open(Job::ListOnly);
    w.settle_job().unwrap();
    w.shutdown().unwrap();
    assert!(r.data().is_empty());
}

#[test]
fn settle_out_of_room_fails_with_the_cause_and_after_shutdown_is_closed() {
    let r = listed_store("settle-room");
    let limits = crate::config::Limits::default();
    r.fs.set_free_space(limits.disk_critical + (1 << 20));
    let w = r.open(Job::Slow);
    match w.settle_job() {
        Err(crate::SettleError::Failed { cause }) => {
            assert_eq!(cause, "out of space")
        }
        other => panic!("{other:?}"),
    }
    w.shutdown().unwrap();
    assert!(matches!(w.settle_job(), Err(crate::SettleError::Closed)));
}

#[test]
fn maintenance_statistics_count_the_jobs_file_bytes_and_its_runs() {
    let r = listed_store("stats");
    let inputs: u64 = r.segments().values().map(|b| b.len() as u64).sum();
    let w = r.open(Job::On);
    let on_disk = || -> u64 {
        r.data()
            .iter()
            .map(|n| r.fs.read(&r.dir.join(DATA_DIR).join(n)).unwrap().len() as u64)
            .sum()
    };
    // The job publishes before it counts the run, so the catalogue can read caught up a moment before the report.
    r.until("caught up and counted", || {
        r.caught_up(&w.store_id) && w.stats().maintenance.chunk_bytes == on_disk()
    });
    let m = w.stats().maintenance;
    let steps = w.log().as_ref().unwrap().maint_waits().steps.max(1);
    let id = w.store_id;
    w.shutdown().unwrap();
    let files = on_disk();
    assert_eq!(m.failed_runs, 0, "{m:?}");
    assert!(m.runs >= 1 && m.rows_compacted >= 4, "{m:?}");
    assert_eq!(m.chunk_bytes, files, "chunk bytes are the files' bytes");
    assert_eq!(
        m.bytes_written, files,
        "S-1: every byte written is a chunk file's"
    );
    assert!(
        m.bytes_read >= inputs + files,
        "inputs read, outputs read back: {m:?}"
    );
    assert!(m.longest_step <= m.work_time);
    assert!(
        m.longest_step * u32::try_from(steps).unwrap() >= m.work_time,
        "the longest step is at least the mean"
    );
    r.check(&id);
}

fn behind_cause(h: Health) -> Option<CompactionCause> {
    match h {
        Health::Degraded { reasons } | Health::ReadOnly { reasons, .. } => {
            reasons.into_iter().find_map(|x| match x {
                Reason::CompactionBehind { cause, .. } => Some(cause),
                _ => None,
            })
        }
        _ => None,
    }
}

#[test]
fn a_segment_the_planner_stalls_at_is_reported_past_the_lag_limit() {
    let r = listed_store("stalled");
    let (g, first) = *r
        .segments()
        .keys()
        .filter_map(|n| SegmentName::parse(n))
        .map(|n| (n.generation, n.file_id))
        .collect::<Vec<_>>()
        .first()
        .unwrap();
    let name = SegmentName {
        generation: g,
        file_id: first,
        sealed: true,
    };
    let path = r.dir.join(LOG_DIR).join(name.to_string());
    let len = r.fs.read(&path).unwrap().len();
    r.fs.poke(&path, len - 40, &[0; 40]);
    let w = r.open(Job::On);
    r.until("stalled", || {
        matches!(lock(w.job.as_ref().unwrap()).halt, Some(Halt::Stalled(_)))
    });
    r.clock.advance(Duration::from_secs(2 * 3_600));
    assert_eq!(
        behind_cause(w.health()),
        Some(CompactionCause::Stalled { file_id: first })
    );
    crate::durable::reasons::tests::agree(&w);
    w.shutdown().unwrap();
}

#[test]
fn compaction_enabled_alone_opens_the_manifest_writer_and_compacts() {
    let r = listed_store("config-only");
    let w = r.open(Job::ConfigOnly);
    r.until("caught up", || r.caught_up(&w.store_id));
    w.shutdown().unwrap();
}

#[test]
fn a_failed_run_is_counted_and_planned_again_after_the_retry_wait_with_no_new_segment() {
    let r = listed_store("retry");
    super::super::super::LOG_ON_ENV_CLOCK.set(true);
    r.fs.fail_nth(
        kvik_log::fs::FaultOp::Write,
        DATA_DIR,
        0,
        std::io::ErrorKind::Other,
    );
    let w = r.open(Job::On);
    let job = w.job.clone().unwrap();
    let tick = |d: Duration| {
        r.clock.advance(d);
        std::thread::sleep(Duration::from_millis(2));
    };
    r.until("failed", || {
        tick(Duration::from_millis(10));
        matches!(lock(&job).halt, Some(Halt::Failed(_)))
    });
    assert_eq!(lock(&job).failed_runs, 1);
    for _ in 0..50 {
        tick(Duration::from_secs(1));
    }
    assert!(!r.caught_up(&w.store_id), "no plan before the wait ends");
    for _ in 0..15 {
        tick(Duration::from_secs(1));
    }
    r.until("caught up after the wait", || {
        tick(Duration::from_millis(10));
        r.caught_up(&w.store_id)
    });
    w.shutdown().unwrap();
    super::super::super::LOG_ON_ENV_CLOCK.set(false);
}

/// MemFs free space moves with the bytes written, so the tests keep 1 GiB either side of the mark.
/// The low mark above the critical mark plus a segment, so that only the low mark can halt the run.
fn low_limits() -> crate::config::Limits {
    let mut limits = crate::config::Limits::default();
    limits.disk_low.bytes = limits.disk_critical + (8 << 30);
    limits
}

#[test]
fn the_low_mark_halts_a_run_with_release_off_and_it_starts_once_free_space_is_back_above_it() {
    let r = listed_store("low-off");
    let limits = low_limits();
    let mark = limits.disk_low.bytes;
    r.fs.set_free_space(mark - (1 << 30));
    super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r.try_open_with(Job::ReleaseOff, limits).unwrap();
    // A plan that finds the slot driven waits `RETRY` on the test clock, so the clock must move.
    r.until("halted below the mark", || {
        r.clock.advance(Duration::from_secs(1));
        lock(w.job.as_ref().unwrap()).halt == Some(Halt::OutOfSpace)
    });
    assert!(r.data().is_empty(), "no run below the low mark");
    r.fs.set_free_space(mark + (1 << 30));
    let sealed = |w: &Writer| w.log().as_ref().unwrap().stats().sealed_segments;
    let before = sealed(&w);
    let id = define(&w);
    emit(&w, id, 4);
    r.clock.advance(SEAL);
    r.until("a segment sealed on the test clock", || sealed(&w) > before);
    r.until("the run starts above the mark", || {
        r.clock.advance(Duration::from_secs(1));
        !r.data().is_empty() || r.caught_up(&w.store_id)
    });
    w.shutdown().unwrap();
    super::super::super::LOG_ON_ENV_CLOCK.set(false);
}

#[test]
fn the_low_mark_does_not_halt_a_run_with_release_on() {
    let r = listed_store("low-on");
    let limits = low_limits();
    r.fs.set_free_space(limits.disk_low.bytes - (1 << 30));
    super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r.try_open_with(Job::Release, limits).unwrap();
    r.until("the run starts below the mark", || {
        r.clock.advance(Duration::from_secs(1));
        !r.data().is_empty() || r.caught_up(&w.store_id)
    });
    assert_ne!(lock(w.job.as_ref().unwrap()).halt, Some(Halt::OutOfSpace));
    w.shutdown().unwrap();
    super::super::super::LOG_ON_ENV_CLOCK.set(false);
}

#[test]
fn the_low_mark_halts_a_run_with_release_on_while_a_backup_holds_release() {
    use std::sync::atomic::Ordering;
    let r = listed_store("low-held");
    let limits = low_limits();
    r.fs.set_free_space(limits.disk_critical);
    super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let low = limits.disk_low.bytes;
    let w = r.try_open_with(Job::Release, limits).unwrap();
    let halted = || lock(w.job.as_ref().unwrap()).halt == Some(Halt::OutOfSpace);
    r.until("halted below the critical mark", || {
        r.clock.advance(Duration::from_secs(1));
        halted()
    });
    w.backup.gauge.attached.store(true, Ordering::SeqCst);
    r.fs.set_free_space(low - (1 << 30));
    for _ in 0..300 {
        r.clock.advance(Duration::from_secs(1));
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(r.data().is_empty(), "Q-11541: no run below the low mark");
    assert!(halted());
    w.backup.gauge.attached.store(false, Ordering::SeqCst);
    r.until("the run starts once no backup holds release", || {
        r.clock.advance(Duration::from_secs(1));
        !r.data().is_empty() || r.caught_up(&w.store_id)
    });
    w.shutdown().unwrap();
    super::super::super::LOG_ON_ENV_CLOCK.set(false);
}

#[test]
fn lag_counts_from_no_earlier_than_the_writers_start() {
    let r = listed_store("floor");
    r.clock.advance(Duration::from_secs(2 * 3_600));
    let limits = crate::config::Limits::default();
    r.fs.set_free_space(limits.disk_critical + (1 << 20));
    let w = r.open(Job::On);
    r.until("out of room", || {
        lock(w.job.as_ref().unwrap()).halt == Some(Halt::OutOfSpace)
    });
    assert_eq!(
        behind_cause(w.health()),
        None,
        "the store was stopped, not behind"
    );
    r.clock.advance(LAG_LIMIT + Duration::from_secs(60));
    assert_eq!(behind_cause(w.health()), Some(CompactionCause::OutOfSpace));
    w.shutdown().unwrap();
}

#[test]
fn a_store_caught_up_is_not_behind_hours_later() {
    let r = listed_store("idle");
    let w = r.open(Job::On);
    r.until("caught up", || r.caught_up(&w.store_id));
    r.until("idle plan", || {
        lock(w.job.as_ref().unwrap()).waiting_since.is_none()
    });
    r.clock.advance(Duration::from_secs(2 * 3_600));
    assert_eq!(behind_cause(w.health()), None);
    w.shutdown().unwrap();
}

#[test]
fn the_share_and_settings_take_the_configured_maintenance_values() {
    let m = crate::config::MaintenanceConfig::default()
        .io_rate(1 << 20)
        .memory(9 << 20);
    let s = share(&m, 1);
    assert_eq!(
        (s.cpu_share, s.io_rate),
        (0.15, 1 << 20),
        "one-core default"
    );
    assert_eq!(share(&m, 4).cpu_share, 0.25);
    assert_eq!(share(&m.cpu_share(0.5), 1).cpu_share, 0.5);
    let mut c = StoreConfig::default()
        .maintenance(m)
        .compaction(CompactionConfig::default().enabled(true).run_bytes(7));
    c.log.release_after = Some(Duration::from_secs(7 * 24 * 3_600));
    assert_eq!(
        Settings::of(&c, true, 5),
        Settings {
            enabled: true,
            run_bytes: 7,
            memory: 9 << 20,
            held: true,
            disk_critical: c.limits.disk_critical,
            disk_low: (5, 2 << 30),
            segment_size: c.log.segment_size,
            started: 5,
            release_after: Some(Duration::from_secs(7 * 24 * 3_600)),
            upper: false,
            size_cap: crate::durable::compact::merge::SIZE_CAP,
        }
    );
    let off = c.compaction(CompactionConfig::default().enabled(false));
    assert_eq!(
        Settings::of(&off, false, 5).release_after,
        None,
        "compaction off builds no executor"
    );
}

#[test]
fn the_configuration_refuses_each_maintenance_key_out_of_bounds_by_name() {
    let refused = |f: &dyn Fn(&mut StoreConfig)| {
        let mut c = StoreConfig::default();
        f(&mut c);
        match c.validate() {
            Err(crate::OpenError::Config { key, .. }) => Some(key),
            _ => None,
        }
    };
    assert_eq!(
        refused(&|c| c.compaction.run_bytes = 0),
        Some("compaction.run_bytes")
    );
    for bad in [0.0, 1.01, f64::NAN] {
        assert_eq!(
            refused(&|c| c.maintenance.cpu_share = Some(bad)),
            Some("maintenance.cpu_share")
        );
    }
    assert_eq!(
        refused(&|c| c.maintenance.io_rate = (128 << 10) - 1),
        Some("maintenance.io_rate")
    );
    assert_eq!(
        refused(&|c| c.maintenance.memory = (8 << 20) - 1),
        Some("maintenance.memory")
    );
    assert_eq!(
        refused(&|c| {
            c.compaction.run_bytes = 1;
            c.maintenance = crate::config::MaintenanceConfig::default()
                .cpu_share(1.0)
                .io_rate(128 << 10)
                .memory(8 << 20);
        }),
        None,
        "the bounds are accepted"
    );
}

#[test]
fn a_publish_naming_a_position_above_the_synced_mark_is_refused_with_nothing_renamed() {
    let r = listed_store("above-mark");
    let w = r.open(Job::ListOnly);
    let ctx = Handle::default();
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let _ = ctx.set(super::super::super::manifest::listing::Ctx {
        slot: slot.clone(),
        watch: w.log().as_ref().unwrap().watch(),
    });
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let clock: Arc<dyn Clock> = Arc::new(kvik_log::writer::SystemClock::default());
    let mut job = Compactor::new(Parts {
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
        engine: Arc::new(crate::env::SystemClock::default()),
        set_aside: Arc::new(SetAside::new(vec![])),
        env_clock: Arc::new(crate::env::ManualClock::new(Timestamp(0))),
        boot_id: [0; 16],
        latch: Arc::default(),
        gauge: Default::default(),
        copy: crate::durable::repair_copy::Shared::unset(),
        settings: Settings::of(
            &StoreConfig::default()
                .compaction(CompactionConfig::default().enabled(true))
                .log(LogConfig {
                    release_after: None,
                    ..LogConfig::default()
                }),
            false,
            0,
        ),
    });
    to_publish(&r, &mut job);
    let State::Publish(outputs, _) = &job.state else {
        unreachable!()
    };
    let before = r.fs.read(&r.dir.join(MANIFEST)).unwrap();
    let mut d = loop {
        if let Ok(d) = slot.drive() {
            break d;
        }
    };
    d.set_synced(Box::new(|| (0, 0)));
    let e = d.publish(&*job.fs, &r.dir, outputs, &[], 0);
    assert!(matches!(e, Err(DriveError::AboveMark { .. })), "{e:?}");
    drop(d);
    assert_eq!(
        r.fs.read(&r.dir.join(MANIFEST)).unwrap(),
        before,
        "no record"
    );
    assert!(
        r.data().iter().all(|n| n.ends_with(".tmp")),
        "nothing renamed: {:?}",
        r.data()
    );
    w.shutdown().unwrap();
}

#[test]
fn store_settle_drives_the_chunk_job_first() {
    let r = listed_store("store-settle");
    let w = r.open(Job::Slow);
    w.settle_store().unwrap();
    assert!(r.caught_up(&w.store_id));
    w.shutdown().unwrap();
}

/// A job stepped by hand beside a store whose own job only lists.
fn by_hand(
    r: &Rig,
    w: &Writer,
    clock: Arc<dyn Clock>,
) -> (Compactor, Arc<super::super::super::manifest::Slot>) {
    let ctx = Handle::default();
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let _ = ctx.set(super::super::super::manifest::listing::Ctx {
        slot: slot.clone(),
        watch: w.log().as_ref().unwrap().watch(),
    });
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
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
        engine: Arc::new(crate::env::SystemClock::default()),
        set_aside: Arc::new(SetAside::new(vec![])),
        env_clock: Arc::new(crate::env::ManualClock::new(Timestamp(0))),
        boot_id: [0; 16],
        latch: Arc::default(),
        gauge: Default::default(),
        copy: crate::durable::repair_copy::Shared::unset(),
        settings: Settings::of(
            &StoreConfig::default()
                .compaction(CompactionConfig::default().enabled(true))
                .log(LogConfig {
                    release_after: None,
                    ..LogConfig::default()
                }),
            false,
            0,
        ),
    });
    (job, slot)
}

fn system() -> Arc<dyn Clock> {
    Arc::new(kvik_log::writer::SystemClock::default())
}

/// Steps `job` until its outputs are ready. A plan that finds the slot held by the store's own lister waits a minute of
/// the real clock, which this drops.
fn to_publish(r: &Rig, job: &mut Compactor) {
    r.until("outputs ready", || {
        if !matches!(job.state, State::Publish(..)) {
            // The store's own threads take the slot too, and a job that met it held waits a retry of the real clock.
            if job.next() == Next::Idle {
                job.replan();
            }
            job.step();
        }
        matches!(job.state, State::Publish(..))
    });
}

/// Steps `job` until its outputs are published: the store's own lister can hold the slot, and a step that finds it
/// held publishes nothing until its retry, a minute of the real clock away.
fn publish(r: &Rig, job: &mut Compactor) {
    to_publish(r, job);
    r.until("outputs published", || {
        job.publish_at = None;
        job.step();
        !matches!(job.state, State::Publish(..))
    });
}

fn drive_slot(
    slot: &Arc<super::super::super::manifest::Slot>,
) -> super::super::super::manifest::Driver {
    loop {
        if let Ok(d) = slot.drive() {
            return d;
        }
    }
}

/// Steps a settle towards `target` until it ends. It is idle while one of the store's own threads holds the slot. The
/// limit is below [`RETRY`], so that a settle that waits out a retry does not end.
fn settled(job: &mut Compactor, target: &[(u32, u64)]) -> SettleStep {
    let deadline = Instant::now() + RETRY / 2;
    let mut target = Target::new(target.to_vec());
    loop {
        assert!(Instant::now() < deadline, "the settle ends");
        match job.settle_step(&mut target) {
            SettleStep::More => {}
            SettleStep::Idle => std::thread::sleep(Duration::from_millis(1)),
            end => return end,
        }
    }
}

fn waits_with_deadline(job: &Compactor) -> bool {
    matches!(job.state, State::Wait { until: Some(_), .. })
}

#[test]
fn a_failed_run_is_reported_with_the_failed_cause() {
    let rep = Report {
        halt: Some(Halt::Failed("x".into())),
        ..Report::default()
    };
    assert_eq!(rep.cause(), CompactionCause::Failed);
}

#[test]
fn a_publish_that_finds_the_slot_driven_keeps_its_outputs_and_publishes_after_the_retry() {
    let r = listed_store("pub-driven");
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    to_publish(&r, &mut job);
    let d = drive_slot(&slot);
    job.step();
    drop(d);
    assert!(matches!(job.state, State::Publish(..)));
    assert!(!r.data().is_empty());
    assert_ne!(job.next(), Next::Device(0), "held until the retry");
    job.publish_at = Some(Duration::ZERO);
    assert_eq!(job.next(), Next::Device(0));
    job.step();
    assert!(!matches!(job.state, State::Publish(..)));
    assert!(
        r.data().iter().any(|n| !n.ends_with(".tmp")),
        "{:?}",
        r.data()
    );
    w.shutdown().unwrap();
}

#[test]
fn a_publish_refused_by_the_mark_removes_its_outputs_and_waits_with_a_deadline() {
    let r = listed_store("pub-mark");
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    to_publish(&r, &mut job);
    drive_slot(&slot).set_synced(Box::new(|| (0, 0)));
    job.step();
    assert!(waits_with_deadline(&job));
    assert!(r.data().is_empty(), "{:?}", r.data());
    w.shutdown().unwrap();
}

#[test]
fn planning_on_a_driven_slot_waits_with_a_deadline() {
    let r = listed_store("plan-driven");
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    let d = drive_slot(&slot);
    job.turn = Turn::Job;
    job.step();
    drop(d);
    assert!(waits_with_deadline(&job));
    w.shutdown().unwrap();
}

#[test]
fn a_run_made_clears_the_last_halt() {
    let r = listed_store("clears");
    let w = r.open(Job::ListOnly);
    let (mut job, _slot) = by_hand(&r, &w, system());
    lock(&job.report).halt = Some(Halt::Failed("earlier".into()));
    r.until("a run made", || {
        if job.next() != Next::Idle {
            job.step();
        }
        matches!(job.state, State::Run(..))
    });
    assert_eq!(lock(&job.report).halt, None);
    w.shutdown().unwrap();
}

/// A monotonic clock that moves by `step` at every reading.
#[derive(Debug, Default)]
struct Stepping {
    now: std::sync::atomic::AtomicU64,
    step: std::sync::atomic::AtomicU64,
    wall: std::sync::atomic::AtomicI64,
}

impl Clock for Stepping {
    fn monotonic(&self) -> Duration {
        use std::sync::atomic::Ordering::SeqCst;
        let s = self.step.load(SeqCst);
        Duration::from_nanos(self.now.fetch_add(s, SeqCst) + s)
    }
    fn wall(&self) -> i64 {
        self.wall.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[test]
fn the_longest_step_is_the_longest_not_the_last() {
    use std::sync::atomic::Ordering::SeqCst;
    let r = listed_store("longest");
    let w = r.open(Job::ListOnly);
    let clock = Arc::new(Stepping::default());
    let (mut job, _slot) = by_hand(&r, &w, clock.clone());
    clock.step.store(1_000_000_000, SeqCst);
    job.next();
    job.step();
    clock.step.store(1_000, SeqCst);
    for _ in 0..5 {
        job.next();
        job.step();
    }
    assert!(lock(&job.report).longest_step >= Duration::from_secs(1));
    w.shutdown().unwrap();
}

#[test]
fn a_settle_after_a_failed_run_plans_again_rather_than_failing_at_once() {
    let r = listed_store("settle-after-fail");
    let w = r.open(Job::Slow);
    lock(w.job_task.as_ref().unwrap()).wait(Some(RETRY));
    lock(w.job.as_ref().unwrap()).halt = Some(Halt::Failed("earlier".into()));
    w.settle_job().unwrap();
    assert!(r.caught_up(&w.store_id));
    w.shutdown().unwrap();
}

#[test]
fn a_run_failing_during_a_settle_fails_it_with_the_runs_error_in_words() {
    let r = listed_store("settle-run-fails");
    for _ in 0..3 {
        r.fs.fail_nth(
            kvik_log::fs::FaultOp::Write,
            DATA_DIR,
            0,
            std::io::ErrorKind::Other,
        );
    }
    let w = r.open(Job::Slow);
    lock(w.job_task.as_ref().unwrap()).wait(Some(RETRY));
    let cause = match w.settle_job() {
        Err(crate::SettleError::Failed { cause }) => cause,
        other => panic!("{other:?}"),
    };
    let Some(Halt::Failed(e)) = lock(w.job.as_ref().unwrap()).halt.clone() else {
        panic!("a failed halt");
    };
    assert!(!e.is_empty());
    assert_eq!(cause, format!("the last run failed: {e}"));
    w.shutdown().unwrap();
}

#[test]
fn the_maintenance_statistics_take_creation_and_seal_waits_each_from_its_own_kind() {
    let r = listed_store("wait-kinds");
    let w = r.open(Job::ListOnly);
    let t = |count, ms| kvik_log::writer::WaitTotals {
        count,
        total: Duration::from_millis(ms),
        longest: Duration::from_millis(ms),
    };
    let m = w.maintenance_stats(Some((t(1, 3), t(2, 5))));
    assert_eq!(m.creation_waits, crate::health::Waits::of(t(1, 3)));
    assert_eq!(m.seal_waits, crate::health::Waits::of(t(2, 5)));
    w.shutdown().unwrap();
}

#[test]
fn a_maintenance_step_with_nothing_due_under_the_lock_steps_nothing() {
    use std::sync::atomic::Ordering::SeqCst;
    let r = listed_store("shared-idle");
    let w = r.open(Job::ListOnly);
    let clock = Arc::new(Stepping::default());
    let (mut job, _slot) = by_hand(&r, &w, clock.clone());
    while job.next() != Next::Idle {
        job.step();
    }
    clock.step.store(1_000_000, SeqCst);
    let report = job.report();
    let work = lock(&report).work;
    let mut shared = Shared(Arc::new(Mutex::new(job)));
    shared.step();
    assert_eq!(lock(&report).work, work, "no step taken");
    w.shutdown().unwrap();
}

#[test]
fn a_kill_at_any_file_operation_of_a_settle_is_a_kill_during_a_run() {
    let base = listed_store("settle-faults");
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
        if let Ok(w) = r.try_open(Job::Slow) {
            completed = w.settle_job().is_ok() && !r.fs.crashed();
            drop(w);
        }
        r.fs.restart();
        let w = r.open(Job::On);
        let id = w.store_id;
        r.until("caught up after the kill", || r.caught_up(&id));
        w.shutdown().unwrap();
        r.check(&id);
        let after = r.segments();
        for (name, bytes) in &before {
            assert_eq!(after.get(name), Some(bytes), "R-2 at {n}: {name}");
        }
        n += 3;
    }
    assert!(n > 30, "the loop reached past the open: {n}");
}

#[test]
fn the_maintenance_statistics_and_the_lag_reason_keep_their_shape() {
    insta::assert_debug_snapshot!(crate::health::MaintenanceStats::default());
    insta::assert_debug_snapshot!(Reason::CompactionBehind {
        lag: Duration::from_secs(4_000),
        cause: CompactionCause::Stalled { file_id: 7 },
    });
}

mod behind;
mod held_publish;
mod holds;
mod merges;
mod quarantine_marks;
mod segment_examine;
mod settle_ends;

#[test]
fn a_merge_takes_the_size_cap_only_with_the_upper_levels_on() {
    let mut s = Settings::of(&StoreConfig::default(), false, 0);
    s.size_cap = 7;
    assert_eq!(s.merge_cap(), None);
    s.upper = true;
    assert_eq!(s.merge_cap(), Some(7));
}
