//! The durable backend: the interface on the log of `kvik-log` (roadmap 5.1).
//!
//! `Store::open` opens the log writer, whose start recovers the log (`spec.md` §3 Order of a start), then reads the
//! kept log once with a log reader to build the series registry and the state the duplicate rule needs, and starts the
//! writer's threads. Every call that appends an entry is decided against that state and queued in the log; it resolves
//! when the log acknowledges it (after the sync and the mark update, and for an entry that is not a fact or the first
//! batch in a segment after the mark sync, Q-630). Reads go through a log reader, in this process or another, and so
//! see only what is durable. Live state, windows, chart buckets and calendar results are evaluated from the reader's
//! facts (roadmap 5.4, [`windows`]).
//!
//! Consumers, routing, condition funnels and durable cursors are in [`deliver`] and [`routing`] (roadmap 5.2).
//!
//! Not supported yet, with the roadmap item that brings each: starting a consumer at a position or a time and
//! saved points (5.3), windowed operators in funnels, stored summaries (7.x), decimal series, calendar-length
//! interval series and changes of the staleness limit or counter rules, compaction (6.x), backup and restore (8.x).

mod acks;
pub(crate) mod backup;
mod by_id;
#[cfg(test)]
mod cached_fs;
#[cfg(test)]
mod caller_commit_tests;
#[cfg(test)]
mod capped;
mod clock;
// Wired into the maintenance loop once the running store writes the manifest (Q-1853); until then only its tests
// call it.
#[cfg_attr(not(test), allow(dead_code))]
mod compact;
mod completion;
mod consumers;
#[cfg(test)]
mod default_store_tests;
mod deliver;
mod derived;
mod drill;
mod emit;
mod entries;
#[cfg(test)]
mod entries_tests;
pub(crate) mod fast;
mod gates;
#[cfg(test)]
mod held_state;
mod history;
#[cfg(test)]
mod idle_reads;
#[cfg(test)]
pub(crate) mod image_rig;
mod index;
mod ingest;
mod keys;
#[cfg(test)]
mod label_drop_tests;
#[cfg_attr(not(test), allow(dead_code))]
mod labels;
mod loss;
mod lost_file;
// Driven by the chunk task once it exists (chunk track C1c1); until then only its tests take the slot.
#[cfg(test)]
mod disk_ladder_tests;
#[cfg(test)]
mod low_mark_tests;
#[cfg_attr(not(test), allow(dead_code))]
mod manifest;
mod open;
mod pass_missing;
#[cfg(test)]
mod pause;
#[cfg(test)]
mod quiet_deliver;
pub(crate) mod read;
pub(crate) mod reader;
#[cfg(test)]
mod reader_refresh_tests;
mod reasons;
mod rebuild;
#[cfg(test)]
mod registering;
pub(crate) mod registry;
mod release;
#[path = "release_executor.rs"]
pub(crate) mod release_executor;
pub(crate) mod repair;
mod repair_copy;
#[cfg(test)]
mod repair_matrix;
pub(crate) mod restore;
mod routing;
mod saved;
mod scan;
mod scrub;
mod seed;
mod set_aside;
mod side_names;
mod start;
mod status;
mod summary;
#[cfg(test)]
mod torn_tail_tests;
mod tree;
mod waiting;
#[cfg(test)]
mod wakes_tests;
mod wfold_tree;
pub(crate) mod windows;

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, Weak};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use kvik_log::content::Item;
use kvik_log::entries::{Entry, ParameterChange as LogChange};
use kvik_log::store::{NewStore, StoreDir, StoreError};
use kvik_log::writer::{
    Ack as LogAck, CommitError, Fault as LogFault, FaultOp, Log, LogWriter,
    MarkSync as LogMarkSync, MarkSyncMode as LogMarkSyncMode, OpenError as LogOpenError,
    Pending as LogPending, Reason as LogReason, SubmitError, Wait as LogWait, WriterConfig,
};

use crate::backend::Error;
use crate::backend::convert;
use crate::config::{Limits, MarkSync, StoreConfig};
use crate::env::{Clock, Env};
use crate::error::{EmitError, Fault, OpenError, QueryError, Wait, WriteError};
use crate::health::{
    ClockStats, DiskStats, Health, IngestStats, Latency, LogStats, LossKind, LossReport,
    MarkSyncMode, Reason, SeriesStats, Stats,
};
use crate::read::ReaderState;
use crate::series::{IntervalLength, Kind, ParameterChange, SeriesInfo, SeriesKey, SeriesSpec};
use crate::time::{Timestamp, ZoneName};
use crate::types::{Ack, Fact, Intent, Outcome, Position, Reading, SeriesId, TimeSource, Value};
use completion::Completion;
pub(crate) use completion::{Emitted, Queued};
pub(crate) use drill::Drill;
use entries::Decided;
pub(crate) use index::pos as index_pos;
use index::{Index, cause_out, fact_out, mark_state_out, pos};
use ingest::{Decider, Decision};
use loss::Latch;
pub(crate) use read::cache::{LEAST_MEMORY, Sizes};
pub(crate) use read::latest::{fact_count as fact_count_at, live as live_at, series as series_at};
pub(crate) use read::view::View as SnapshotView;
pub(crate) use reader::DurableReader;
pub(crate) use reader::{copy as copy_error, losses_of as losses_at};
pub(crate) use windows::{
    buckets, buckets_at, buckets_of, distinct, live, window, window_at, window_of,
};

/// The most readings in one call, whatever the ingest queue (`docs/api.md` Writing).
const CALL_READINGS: usize = 65_536;
/// The most plain-encoded bytes in one call.
const CALL_BYTES: usize = 8 << 20;
/// Commit latencies kept for the percentiles.
const LATENCIES: usize = 1_024;
/// The lease refresh of the reader the writer's process keeps.
const READER_LEASE: Duration = Duration::from_secs(30 * 60);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The log's clocks: the wall clock from the environment, and a monotonic time of this process for the log's
/// timers (group commit, mark sync, sealing), so that a manual clock that stands still does not hold back a sync.
#[derive(Debug)]
pub(crate) struct LogClock {
    env: Arc<dyn Clock>,
    origin: Instant,
    #[cfg(test)]
    skew: Option<Arc<std::sync::atomic::AtomicU64>>,
    #[cfg(test)]
    on_env: bool,
}

#[cfg(test)]
thread_local! {
    /// Set by tests: nanoseconds added to the log's monotonic clock of a store opened on this thread, so that a test
    /// can seal a segment by time without waiting.
    pub(crate) static LOG_SKEW: std::cell::RefCell<Option<Arc<std::sync::atomic::AtomicU64>>> =
        const { std::cell::RefCell::new(None) };
    /// Set by tests: the log of a store opened on this thread takes its monotonic time from the environment's clock,
    /// so that a manual clock alone moves the log's timers (mark sync, free-space check, sealing).
    pub(crate) static LOG_ON_ENV_CLOCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl LogClock {
    pub(crate) fn new(env: Arc<dyn Clock>) -> Self {
        LogClock {
            env,
            origin: Instant::now(),
            #[cfg(test)]
            skew: LOG_SKEW.with_borrow(Clone::clone),
            #[cfg(test)]
            on_env: LOG_ON_ENV_CLOCK.get(),
        }
    }
}

impl kvik_log::writer::Clock for LogClock {
    fn monotonic(&self) -> Duration {
        #[cfg(test)]
        if self.on_env {
            return Duration::from_nanos(self.env.monotonic().0);
        }
        #[cfg(test)]
        if let Some(s) = &self.skew {
            let skew = Duration::from_nanos(s.load(std::sync::atomic::Ordering::SeqCst));
            return self.origin.elapsed() + skew;
        }
        self.origin.elapsed()
    }
    fn wall(&self) -> i64 {
        self.env.wall().0
    }
}

/// The interface's fault for a fault of the log.
fn fault_out(f: &LogFault) -> Fault {
    match (f.op, f.kind) {
        (_, io::ErrorKind::StorageFull) => Fault::NoSpace {
            path: f.path.clone(),
        },
        (FaultOp::Sync | FaultOp::MarkSync, _) => Fault::SyncFailed {
            path: f.path.clone(),
        },
        (op, kind) => Fault::Io {
            op: match op {
                FaultOp::Create => "create",
                FaultOp::Write => "write",
                FaultOp::MarkWrite => "mark write",
                FaultOp::Seal => "seal",
                FaultOp::Panic => "writer thread",
                FaultOp::Stopped => "stopped",
                FaultOp::Sync | FaultOp::MarkSync => "sync",
            },
            path: f.path.clone(),
            kind,
        },
    }
}

/// The interface's wait for one of the log's (Q-115 (k)): a segment not yet created ahead holds the queue as a
/// full queue does.
fn wait_out(w: LogWait) -> Wait {
    match w {
        LogWait::QueueFull | LogWait::NoSegment => Wait::QueueFull,
        LogWait::DiskCritical { .. } => Wait::DiskFull,
        LogWait::SealBlocked => Wait::SealBlocked,
    }
}

pub(crate) fn store_error(dir: &Path, e: StoreError) -> OpenError {
    match e {
        StoreError::NotAStore => OpenError::NotAStore,
        StoreError::Locked => OpenError::Locked,
        StoreError::Corrupt(what) => OpenError::Corrupt {
            file: dir.join(what),
        },
        StoreError::ManifestCorrupt => OpenError::Corrupt {
            file: dir.join(kvik_log::store::MANIFEST),
        },
        StoreError::Unsupported { file, error } => OpenError::unsupported(dir.join(file), &error),
        StoreError::SegmentMisnamed { ref file, .. } => OpenError::Misnamed {
            file: dir.join(kvik_log::store::LOG_DIR).join(file),
            detail: e.to_string(),
        },
        StoreError::Io(source) => OpenError::Io {
            path: dir.to_path_buf(),
            source,
        },
        other => OpenError::Io {
            path: dir.to_path_buf(),
            source: io::Error::other(other.to_string()),
        },
    }
}

/// The store's reader once opened.
type ReaderSlot = Arc<Mutex<Option<Arc<DurableReader>>>>;

/// The reader in `slot`, opened there on first use.
fn open_reader(
    slot: &Mutex<Option<Arc<DurableReader>>>,
    dir: &Path,
    env: &Env,
    clocks: &Arc<clock::Clocks>,
    latch: &Arc<Latch>,
    local: impl FnOnce() -> Option<reader::Local>,
) -> Result<Arc<DurableReader>, QueryError> {
    let mut r = lock(slot);
    if let Some(r) = r.as_ref() {
        return Ok(r.clone());
    }
    let opened = Arc::new(
        DurableReader::open_with(
            dir,
            env,
            (READER_LEASE, READER_LEASE),
            clocks.clone(),
            latch.clone(),
            local(),
        )
        .map_err(|e| QueryError::NotAvailable {
            reason: e.to_string(),
        })?,
    );
    *r = Some(opened.clone());
    Ok(opened)
}

/// Counters kept by this process since the store was opened, and those rebuilt from the log.
#[derive(Debug, Default)]
struct Counters {
    series: BTreeMap<u32, SeriesStats>,
    /// The start read the kept log whole into memory (Q-752).
    start_whole: bool,
    /// The start was seeded (`spec.md` §3 Order of a start).
    start_seeded: bool,
    /// The positions between the start's seed and the end of its log, lost ones included (Q-12716).
    positions_above_seed: u64,
    /// Damaged regions the start passed over that no lost range records (Q-755).
    start_regions: u64,
    /// Sealed segments the start could not read and passed over as a torn prefix (Q-7645).
    start_unreadable: Vec<u64>,
    /// Readings recorded unchecked because local data could not be read (Q-750).
    unchecked_readings: u64,
    slow_path: u64,
    latencies: VecDeque<Duration>,
    max_latency: Duration,
}

/// The writer of a durable store, shared by the clones of its `Store`.
#[derive(Debug)]
pub(crate) struct Writer {
    dir: PathBuf,
    env: Env,
    limits: Limits,
    /// Self-repair, read at open (repair-85c 2.4).
    repair: crate::config::RepairConfig,
    pub(crate) driver: Arc<repair::driver::RepairDriver>,
    log: RwLock<Option<Log>>,
    /// A fault of the start, or of a registry file write (`spec.md` §3 Write or sync failure).
    own_fault: Arc<Mutex<Option<LogFault>>>,
    store_id: [u8; 16],
    decider: Mutex<Decider>,
    /// Notified when `Decider::entry` is lowered.
    entry_done: Condvar,
    /// The slow path's reads of local data, taken after the decision lock (roadmap 11.0).
    local: Mutex<Box<dyn keys::LocalFacts>>,
    counters: Arc<Mutex<Counters>>,
    /// The calls waiting to be queued.
    pub(crate) waiting: Arc<waiting::Waiting>,
    /// Shared with the tree job's call for it, which never holds the writer (see [`Writer::readers`]).
    reader: ReaderSlot,
    /// What the manifest says is acknowledged and seen; empty with no manifest writer (B1: never held apart).
    acks: Arc<Mutex<acks::Acks>>,
    /// Calls queued and not yet known to be acknowledged, by call number (Q-123 (b)).
    inflight: Mutex<BTreeMap<u64, Arc<Completion>>>,
    next_call: AtomicU64,
    closed: Arc<AtomicBool>,
    /// Set as the writer is dropped: the tree job's call for the reader then gives none.
    dropped: Arc<AtomicBool>,
    /// The window clock and the refresh instants of live staleness, shared with the reader of this process.
    clocks: Arc<clock::Clocks>,
    /// Consumers and routing; `None` when the start left the store read-only before the log could be read.
    hub: Option<Arc<deliver::Hub>>,
    /// The losses the scanning readers of this process find (Q-200).
    latch: Arc<Latch>,
    /// The reader `losses` and `health` move (Q-927).
    watch: Arc<Mutex<loss::Watch>>,
    /// The loss reports and the closing step over parts the writer holds too, shared with the maintenance thread
    /// (Q-12045).
    reports: Arc<loss::Reports>,
    /// The registry file's `through` as last written, and the lock of every write of the file (Q-1001).
    registry_written: derived::RegistryWritten,
    /// A seeded start's damage scan of the log below its seed, while it runs (Q-1115).
    scan: Mutex<Option<scan::Scan>>,
    /// What attaching a bucket warns of under this configuration (Q-970).
    bucket_warning: Option<String>,
    /// The provisional streams' ring (spec §4 Provisional streams).
    fast: Arc<fast::Fast>,
    /// The summary tree's dirty set, marked before each call is offered (design 7.1b section 5).
    dirty: Arc<tree::Dirty>,
    /// A start found `REBUILD`: the next settle that drains the tree removes it (restore design 4.4).
    rebuild_owed: AtomicBool,
    /// The summary tree's checkpoint job; `None` with `tree.enabled` off or when the start left the store read-only.
    tree: Option<Arc<tree::Job>>,
    /// Whether `watch` writes its entry; off until gates are judged live ([`gates::LIVE`]).
    gates_live: AtomicBool,
    /// The manifest writer of the chunk job (design 4.1 C1a); `None` with the job off or a read-only start.
    manifest: Option<manifest::Manifest>,
    /// The chunk job's report (design 4.1 C1c2); `None` with no manifest writer.
    job: Option<compact::job::Reports>,
    /// The chunk job itself, for a settle on the caller's thread (design 4.1 C1e).
    job_task: Option<Arc<Mutex<compact::job::Compactor>>>,
    /// The scheduled check's statistics, damaged segments and suspect queue; `None` with it off or no manifest writer.
    scrub: Option<Arc<scrub::Handle>>,
    /// The highest manifest epoch synced while the store runs, which its readers follow (reader cuts design 3.3).
    published: kvik_log::published::Published,
    /// What health is built from, shared with the seal hook, which writes it to the status file.
    sources: Arc<reasons::Sources>,
    /// The latest restore record's start, when the directory holds one (restore-83 §2.1).
    restore: Option<Restore>,
    /// The attached backup (backup-81d 3.1).
    pub(crate) backup: Arc<backup::Backup>,
    /// Sealed segments are listed in the manifest in this run, so a backup has files to upload (Q-10520).
    lists_segments: bool,
    /// The repair from a verified copy's state in this run (restore-83 2.4).
    copy: Arc<repair_copy::Shared>,
    /// What a file listed again voids or owes (Q-12881).
    made: repair_copy::MadeWithout,
}

/// What a restored store reports: the latest restore, and what the restores set aside.
#[derive(Debug)]
pub(crate) struct Restore {
    report: crate::RestoreReport,
    aside: kvik_log::setaside::SetAside,
    reports: Vec<crate::health::SetAsideReport>,
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
        self.backup.stop();
        if let Some(m) = &self.manifest {
            m.close();
        }
        self.fast.close();
    }
}

impl Writer {
    pub(crate) fn store_id(&self) -> [u8; 16] {
        self.store_id
    }

    pub(crate) fn bucket_warning(&self) -> Option<&str> {
        self.bucket_warning.as_deref()
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    fn log(&self) -> RwLockReadGuard<'_, Option<Log>> {
        self.log.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn fault(&self) -> Option<LogFault> {
        lock(&self.own_fault)
            .clone()
            .or_else(|| self.hub.as_ref().and_then(|h| lock(&h.fault).clone()))
            .or_else(|| self.log().as_ref().and_then(Log::fault))
    }

    /// The interface's fault for `f`: `Superseded` once a restore retired the store, whatever came first (backup-81d
    /// 3.4).
    fn fault_of(&self, f: &LogFault) -> Fault {
        self.backup.superseded().map_or_else(
            || fault_out(f),
            |generation| Fault::Superseded { generation },
        )
    }

    /// What [`Writer::fault`] reads, without the writer.
    pub(crate) fn faults(self: &Arc<Self>) -> Faults {
        Faults {
            gone: Arc::downgrade(self),
            own: self.own_fault.clone(),
            hub: self.hub.clone(),
            log: self.log().as_ref().map(Log::watch),
        }
    }

    /// Retires the store for the rest of the process (backup-81d 3.4): writes stop as for a disk fault (E14, E15).
    pub(crate) fn supersede(&self, by: u32) {
        self.superseder().supersede(by);
    }

    /// What retiring the store touches, without the writer, so the upload thread never holds the store's lock.
    pub(crate) fn superseder(&self) -> Superseder {
        Superseder {
            superseded: self.backup.superseded_cell(),
            own_fault: self.own_fault.clone(),
            hub: self.hub.as_ref().map(Arc::downgrade).unwrap_or_default(),
            log: self.log().as_ref().map(Log::stopper),
            dir: self.dir.clone(),
        }
    }

    /// Fails if the store is closed or read-only.
    fn writable(&self) -> Result<(), Error> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(Error::Closed);
        }
        if let Some(generation) = self.backup.superseded() {
            return Err(Error::Superseded(generation));
        }
        if let Some(f) = self.fault() {
            return Err(Error::ReadOnly(f.to_string()));
        }
        Ok(())
    }

    /// The store's `now`, which never runs backwards (spec §6 `now`).
    pub(crate) fn now(&self) -> Timestamp {
        Timestamp(self.clocks.now())
    }

    /// The reader this process uses for its own reads, opened on first use.
    pub(crate) fn reader(&self) -> Result<Arc<DurableReader>, QueryError> {
        open_reader(
            &self.reader,
            &self.dir,
            &self.env,
            &self.clocks,
            &self.latch,
            || {
                self.log()
                    .as_ref()
                    .map(|l| (l.watch(), self.published.clone()))
            },
        )
    }

    /// A handle woken at every turn of the writer that published something, the durable mark's moves among them:
    /// what the live sessions of this process wait on (the query design's section 3.6).
    pub(crate) fn progress(&self) -> Option<kvik_log::writer::Watch> {
        self.log().as_ref().map(Log::watch)
    }

    /// A provisional stream from the next accepted call (spec §4 Provisional streams).
    pub(crate) fn provisional(
        &self,
        o: &crate::provisional::ProvisionalOptions,
    ) -> Result<fast::Stream, QueryError> {
        o.check()?;
        // Under the decision lock, as a call is checked, offered and published: a call in flight is then either
        // published before the stream's cursor and above its floor, or seen by it.
        let _d = lock(&self.decider);
        let watch = self.progress().ok_or_else(|| QueryError::NotAvailable {
            reason: "the store is closed".into(),
        })?;
        Ok(self.fast.open(o, Box::new(watch)))
    }

    /// From the deliverer's held state; the reader of the process only when there is no deliverer or its
    /// summaries could not be made exact.
    pub(crate) fn series(&self, key: &SeriesKey) -> Result<SeriesInfo, QueryError> {
        if let Some(r) = self.held(|d| d.series(key)) {
            return r.map_err(Error::query);
        }
        let r = self.reader()?;
        r.with_latest(|v| read::latest::series(v, key))
    }
}

/// Each side's share of `limits.window_memory`: the writer's decision windows and the deliverer's windows (Q-751).
fn window_budget(l: &Limits) -> usize {
    usize::try_from(l.window_memory / 2).unwrap_or(usize::MAX)
}

pub(crate) use reader::facts::{at, at_view, facts, facts_at, facts_of};

/// The interval of a fixed-length interval series that contains `t`.
pub(crate) fn interval(
    r: &DurableReader,
    id: SeriesId,
    t: Timestamp,
) -> Result<(Timestamp, Timestamp), QueryError> {
    let info = r.with_latest(|v| read::latest::series(v, &SeriesKey::Id(id)))?;
    interval_of(&info, t).map_err(Error::query)
}

fn interval_of(info: &SeriesInfo, t: Timestamp) -> Result<(Timestamp, Timestamp), Error> {
    match info.spec.kind {
        Kind::Interval {
            length: IntervalLength::Fixed { d, phase },
            ..
        } => {
            let (d, phase) = (
                i128::from(convert::dur_nanos(d, "kind")?),
                i128::from(convert::dur_nanos(phase, "kind")?),
            );
            let start = (i128::from(t.0) - phase).div_euclid(d) * d + phase;
            let outside = || Error::InvalidQuery("interval outside the time range".into());
            let end = i64::try_from(start + d).map_err(|_| outside())?;
            let start = i64::try_from(start).map_err(|_| outside())?;
            Ok((Timestamp(start), Timestamp(end)))
        }
        Kind::Interval { .. } => Err(Error::NotSupportedYet(
            "calendar-length interval series (a local day or month)",
        )),
        _ => Err(Error::InvalidQuery("not an interval series".into())),
    }
}

/// What the reader held at a view's cut.
pub(crate) fn state_at(v: &SnapshotView) -> ReaderState {
    reader::state_of(v)
}

/// The reader state of a durable reader.
pub(crate) fn refresh(r: &DurableReader) -> Result<ReaderState, QueryError> {
    r.refresh()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    use super::Writer;
    use super::completion::Emitted;
    use super::pause::{Gate, Point};
    use crate::config::{LogConfig, StoreConfig};
    use crate::env::{Env, ManualClock, MemFs};
    use crate::error::EmitError;
    use crate::series::{Kind, SeriesSpec, ValueType};
    use crate::types::{Intent, Reading, Value};

    #[test]
    fn each_side_gets_half_of_window_memory() {
        let limits = crate::config::Limits {
            window_memory: 64 << 20,
            ..crate::config::Limits::default()
        };
        assert_eq!(super::window_budget(&limits), 32 << 20);
    }

    /// Runs a future to its end on this thread.
    pub(crate) fn block_on<F: std::future::Future>(f: F) -> F::Output {
        struct Unpark(std::thread::Thread);
        impl std::task::Wake for Unpark {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let mut f = std::pin::pin!(f);
        let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
                return v;
            }
            std::thread::park();
        }
    }

    /// Polls a queued call to its end on this thread.
    pub(super) fn wait(mut q: super::Queued) -> Result<crate::types::Ack, EmitError> {
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(r) = q.poll(&mut cx) {
                return q.finish(r);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A duplicate decided while the original's call has been decided but not yet returned still finds that call
    /// and waits for it: here the original's sync fails, so neither is acknowledged (Q-123 (b)).
    #[test]
    fn a_duplicate_decided_right_after_the_original_waits_for_it() {
        let fs = MemFs::new();
        let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
        let mut env = Env::test(clock.clone());
        env.fs = Arc::new(fs.clone());
        let log = LogConfig {
            segment_size: 16 << 20,
            ..LogConfig::default()
        };
        let dir = PathBuf::from("durable-unit/decided");
        let config = StoreConfig::new(&dir, "Europe/London")
            .create_if_missing(true)
            .env(env)
            .log(log);
        let w = Writer::open(&config).unwrap();
        let spec = SeriesSpec::new(
            "a/b/c",
            Kind::Gauge {
                value: ValueType::F64,
            },
            "W",
        );
        let id = w.define(&spec).unwrap();
        let reading = [Reading::new(id, clock.wall(), Value::F64(1.0))];

        // The original's batch sync is held, then fails.
        let (sync_entered, sync_seen) = mpsc::channel::<()>();
        let (sync_release, sync_wait) = mpsc::channel::<()>();
        let sync_wait = Mutex::new(sync_wait);
        let sync_armed = Arc::new(AtomicBool::new(true));
        let failing = fs.clone();
        let armed = sync_armed.clone();
        fs.set_sync_hook(Some(Arc::new(move |p: &Path| {
            let in_use = p
                .to_str()
                .is_some_and(|p| p.ends_with("-0000000000000001.open"));
            if in_use && armed.swap(false, Ordering::SeqCst) {
                sync_entered.send(()).unwrap();
                sync_wait.lock().unwrap().recv().unwrap();
                failing.fail_syncs(true);
            }
        })));
        let paused = Gate::new(&dir, Point::AfterDecision);

        let w2 = w.clone();
        let first = reading.clone();
        let original = std::thread::spawn(move || match w2.emit(&first, Intent::Normal, false) {
            Ok(Emitted::Queued(q)) => wait(q),
            Ok(Emitted::Ready(a)) => Ok(a),
            Err(e) => Err(e),
        });
        paused.reached();
        // The duplicate, decided now, must wait for the original's call.
        let duplicate = match w.emit(&reading, Intent::Normal, false) {
            Ok(Emitted::Queued(q)) => q,
            Ok(Emitted::Ready(a)) => panic!("acknowledged before the original: {:?}", a.outcomes),
            Err(e) => panic!("{e:?}"),
        };
        paused.release();
        sync_seen
            .recv_timeout(Duration::from_secs(5))
            .expect("the original's sync started");
        sync_release.send(()).unwrap();
        assert!(matches!(wait(duplicate), Err(EmitError::OutcomeUnknown(_))));
        assert!(matches!(
            original.join().unwrap(),
            Err(EmitError::OutcomeUnknown(_))
        ));
        fs.set_sync_hook(None);
    }
}

/// [`Writer::superseder`] (3.4).
#[derive(Debug, Default)]
pub(crate) struct Superseder {
    superseded: Arc<Mutex<Option<u32>>>,
    own_fault: Arc<Mutex<Option<LogFault>>>,
    /// Weak: the consumers are woken while the store lives, which this must not prolong.
    hub: Weak<deliver::Hub>,
    log: Option<kvik_log::writer::Stopper>,
    dir: PathBuf,
}

impl Superseder {
    pub(crate) fn supersede(&self, by: u32) {
        let f = LogFault {
            op: FaultOp::Stopped,
            path: self.dir.clone(),
            kind: io::ErrorKind::Other,
            message: format!("generation {by} was claimed by a restore"),
        };
        // The generation first, so that no call names the fault without it.
        lock(&self.superseded).get_or_insert(by);
        lock(&self.own_fault).get_or_insert_with(|| f.clone());
        if let Some(log) = &self.log {
            log.stop_writes(f);
        }
        if let Some(h) = self.hub.upgrade() {
            h.wake_all();
        }
    }
}

/// [`Writer::faults`]: a thread that holds this never keeps the writer, and with it the store's lock, alive; a
/// dropped store reads as faulted.
#[derive(Debug)]
pub(crate) struct Faults {
    gone: Weak<Writer>,
    own: Arc<Mutex<Option<LogFault>>>,
    hub: Option<Arc<deliver::Hub>>,
    log: Option<kvik_log::writer::Watch>,
}

impl Faults {
    pub(crate) fn any(&self) -> bool {
        self.gone.strong_count() == 0
            || lock(&self.own).is_some()
            || self.hub.as_ref().is_some_and(|h| lock(&h.fault).is_some())
            || self.log.as_ref().is_some_and(|l| l.fault().is_some())
    }
}
