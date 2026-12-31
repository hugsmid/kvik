//! The writer's threads (`api.md` Threads): `kvik-writer` runs [`LogWriter::step`] in a loop and `kvik-maint` creates
//! and seals segments. Both are started by [`Log::start`] and joined by [`Log::shutdown`]. The returned
//! [`Pending`] is runtime-neutral: the writer thread completes it, and it can be awaited on any executor or blocked
//! on.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::task::Waker;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::directories::{Directories, DirectoryOptions};
use super::maint::{AheadSegment, CreateError, DescribeError, SealError, SealJob, SegmentRequest};
use super::share::{SyncSignal, Task};
use super::{
    Call, CallError, CallSource, Fault, Halt, IngestQueue, LogStats, LogWriter, Reason, Wait,
};
use crate::batch::SegmentIdentity;
use crate::content::Item;
use crate::fs::Fs;
use crate::segment::SealedFile;

mod loops;
#[cfg(test)]
mod stop_tests;
mod wakes;
mod watch;
use loops::{drive_turns, maint_loop, writer_loop};
pub use wakes::{CallHandle, Pending, Wakes};
use wakes::{Slot, WakeCounters, Woken};
pub use watch::Watch;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The writer's clock: a monotonic time and the wall clock. Tests of timing drive [`LogWriter`] directly instead.
pub trait Clock: Send + Sync + fmt::Debug {
    /// Time since an origin fixed per process; never decreases.
    fn monotonic(&self) -> Duration;
    /// The wall clock, nanoseconds since the Unix epoch.
    fn wall(&self) -> i64;
}

/// The system's clocks.
#[derive(Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn monotonic(&self) -> Duration {
        self.origin.elapsed()
    }
    fn wall(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
    }
}

/// Why a call was not queued.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SubmitError {
    /// Back-pressure ([`Log::try_submit`] only): the reason ingest would wait.
    #[error("busy: {0:?}")]
    Busy(Wait),
    /// The store is read-only.
    #[error("the store is read-only")]
    ReadOnly,
    /// The log is shutting down.
    #[error("the log is shutting down")]
    ShutDown,
    /// The call itself.
    #[error(transparent)]
    Call(#[from] CallError),
}

#[derive(Debug)]
struct Front {
    queue: IngestQueue,
    slots: HashMap<u64, Arc<Slot>>,
    wake: bool,
    shutdown: bool,
    read_only: bool,
    waiting: Option<Wait>,
    /// A caller asked for the mark to be synced now ([`Log::sync_mark`]).
    mark_sync: bool,
    /// `kvik-writer` waits on `writer_cv`; while it runs its turn, `wake` alone brings it back.
    writer_waiting: bool,
    /// While `writer_waiting`, the deadline it sleeps to; `None` without one.
    writer_until: Option<Duration>,
    /// Callers waiting on `room_cv`.
    room_waiters: usize,
}

#[derive(Debug, Default)]
struct Maint {
    request: Option<SegmentRequest>,
    /// When the request and each job were handed over, for [`MaintWaits`].
    requested_at: Option<Duration>,
    job_times: VecDeque<Duration>,
    created: Option<Result<AheadSegment, CreateError>>,
    jobs: VecDeque<SealJob>,
    results: Vec<(SealJob, Result<SealedFile, SealError>)>,
    describe: Option<(PathBuf, SegmentIdentity)>,
    described: Option<Result<SealedFile, DescribeError>>,
    stop: bool,
    /// `kvik-maint` waits on `maint_cv`; work handed over while it runs is seen before it waits again.
    idle: bool,
    /// A [`MaintWake`] asked for the derived files' step now.
    derived_now: bool,
    /// What the series directory's position rule waits for (`format.md` A.18 Cadence, Q-12706).
    series_at: Option<SeriesAt>,
}

/// A sequence at which `kvik-maint` is woken for the series directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SeriesAt {
    /// Once durable: `kvik-maint` then asks for the mark sync the write needs.
    Durable(u64),
    /// Once the mark is synced past it.
    Synced(u64),
}

impl SeriesAt {
    fn reached(self, stats: &LogStats) -> bool {
        match self {
            SeriesAt::Durable(at) => stats.durable.sequence >= at,
            SeriesAt::Synced(at) => stats.mark_synced.sequence >= at,
        }
    }
}

#[derive(Debug)]
struct Info {
    stats: LogStats,
    reasons: Vec<Reason>,
    /// When the ingest wait in `reasons` began, whatever its causes since (Q-13678).
    waiting_since: Option<Duration>,
    fault: Option<Fault>,
    /// Raised at every turn that published something, with `progress_cv` notified.
    progress: u64,
    /// Threads waiting on `progress_cv`.
    progress_waiters: usize,
    /// The writer thread has ended.
    stopped: bool,
    sealed: Vec<SealedFile>,
    /// [`LogWriter::en_route`] at the last publish, raised before `kvik-maint` is handed work; published with
    /// `sealed`, so a description is always either here or announced (Q-4281).
    en_route: bool,
    /// [`LogWriter::on_way`] at the last publish: work handed on since was in it.
    on_way: Arc<BTreeSet<u64>>,
}

/// A panic of a caller's turn, passed on at the shutdown as a writer thread's is (Q-3207 C-4).
struct CallerPanic(Box<dyn Any + Send>);

impl fmt::Debug for CallerPanic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CallerPanic")
    }
}

#[derive(Debug)]
struct Shared {
    /// The writer, taken by whichever thread runs a turn (Q-3207 C-1); lock order: `turn`, then `front`. `None`
    /// once the writer thread has stopped.
    turn: Mutex<Option<LogWriter>>,
    /// `log.commit_on_caller`.
    caller: bool,
    caller_panic: Mutex<Option<CallerPanic>>,
    front: Mutex<Front>,
    writer_cv: Condvar,
    room_cv: Condvar,
    maint: Mutex<Maint>,
    maint_cv: Condvar,
    info: Mutex<Info>,
    progress_cv: Condvar,
    /// Woken with `progress_cv`, by id ([`Watch::on_progress`]).
    progress_wakers: Mutex<(u64, BTreeMap<u64, Waker>)>,
    /// Woken at a seal, a fault or the writer's stop, by id ([`Watch::on_change`]).
    change_wakers: Mutex<(u64, BTreeMap<u64, Waker>)>,
    /// A shutdown has begun: no description is handed out and one in flight is dropped (Q-221 (b)).
    stopping: AtomicBool,
    /// A shutdown was asked for, not a drop: its last status file may mark a clean stop (Q-13677).
    shut_down: AtomicBool,
    halt: Arc<Halt>,
    fs: Arc<dyn Fs>,
    clock: Arc<dyn Clock>,
    sync: Arc<SyncSignal>,
    waits: Mutex<MaintWaits>,
    commit_clock: Arc<super::CommitClock>,
    wakes: WakeCounters,
    /// The writer's held batch entries and calls as the last acknowledgements were delivered, and just after.
    #[cfg(test)]
    held: Mutex<Option<(usize, usize)>>,
    /// The writer has left its loop and waits for the seals under way.
    #[cfg(test)]
    seal_wait: AtomicBool,
}

impl Shared {
    fn wake_writer(&self) {
        lock(&self.front).wake = true;
        self.notify_writer();
    }

    fn notify_writer(&self) {
        self.wakes.count(Woken::Writer);
        self.writer_cv.notify_one();
    }

    fn notify_room(&self) {
        self.wakes.count(Woken::Room);
        self.room_cv.notify_all();
    }

    fn notify_maint(&self) {
        self.wakes.count(Woken::Maint);
        self.maint_cv.notify_all();
    }

    /// Waits for room as `front` is; the caller re-checks what it waits for.
    fn wait_room<'a>(&self, mut f: MutexGuard<'a, Front>) -> MutexGuard<'a, Front> {
        f.room_waiters += 1;
        let mut f = self.room_cv.wait(f).unwrap_or_else(PoisonError::into_inner);
        f.room_waiters -= 1;
        f
    }
}

/// How long creation ahead and seals waited for `kvik-maint` after the writer handed them over: the delay a
/// background task adds is measured from these (compaction design §4, Q-801).
#[doc(hidden)]
#[derive(Clone, Debug, Default)]
pub struct MaintWaits {
    /// Waits of creation ahead, in order, at most [`MaintWaits::KEPT`].
    pub creation: Vec<Duration>,
    /// Waits of seals.
    pub seal: Vec<Duration>,
    /// Steps of the background task run.
    pub steps: u64,
    /// Every creation wait, beyond the kept ones too.
    pub creation_totals: WaitTotals,
    /// Every seal wait.
    pub seal_totals: WaitTotals,
}

/// Count, sum and longest of a kind of wait, over every wait.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaitTotals {
    /// How many.
    pub count: u64,
    /// Their sum.
    pub total: Duration,
    /// The longest.
    pub longest: Duration,
}

impl MaintWaits {
    /// The most waits kept of each kind.
    pub const KEPT: usize = 1 << 16;

    fn push(v: &mut Vec<Duration>, t: &mut WaitTotals, d: Duration) {
        if v.len() < Self::KEPT {
            v.push(d);
        }
        t.count += 1;
        t.total += d;
        t.longest = t.longest.max(d);
    }
}

struct SharedSource<'a> {
    shared: &'a Shared,
    taken_at: Option<i64>,
}

impl<'a> SharedSource<'a> {
    fn new(shared: &'a Shared) -> Self {
        SharedSource {
            shared,
            taken_at: None,
        }
    }
}

impl CallSource for SharedSource<'_> {
    fn is_empty(&self) -> bool {
        lock(&self.shared.front).queue.is_empty()
    }
    fn take(&mut self, max_bytes: u64) -> Vec<Call> {
        let (calls, waiters) = {
            let mut f = lock(&self.shared.front);
            (f.queue.take(max_bytes), f.room_waiters > 0)
        };
        // After the take, so after every call taken was queued (Q-1070); not under the lock, so a slow clock stalls
        // no submitter.
        self.taken_at = Some(self.shared.clock.wall());
        if waiters {
            self.shared.notify_room();
        }
        calls
    }
    fn put_back(&mut self, calls: Vec<Call>) {
        lock(&self.shared.front).queue.put_back(calls);
    }
    fn taken_at(&self) -> Option<i64> {
        self.taken_at
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Wait,
    Try,
    Offer,
}

/// Wakes `kvik-maint` to step the store's derived files now ([`super::SealHook::wake_with`]).
#[derive(Clone)]
pub struct MaintWake(std::sync::Weak<Shared>);

impl std::fmt::Debug for MaintWake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MaintWake")
    }
}

impl PartialEq for MaintWake {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Weak::ptr_eq(&self.0, &other.0)
    }
}

impl MaintWake {
    /// Asks for the derived files' step at once; nothing once the log has stopped.
    pub fn wake(&self) {
        if let Some(s) = self.0.upgrade() {
            lock(&s.maint).derived_now = true;
            s.notify_maint();
        }
    }
}

/// Waits for room in a log's ingest queue ([`Log::room`]).
#[derive(Debug, Clone)]
pub struct Room {
    shared: Arc<Shared>,
}

impl Room {
    /// Blocks until a call of `len` entries would be queued, or the log turns read-only or shuts down. Room found
    /// here may be taken by another caller before this one queues.
    pub fn wait(&self, len: usize) -> Result<(), SubmitError> {
        let mut f = lock(&self.shared.front);
        loop {
            if f.read_only {
                return Err(SubmitError::ReadOnly);
            }
            if f.shutdown {
                return Err(SubmitError::ShutDown);
            }
            if f.queue.has_room_for_any(len) {
                return Ok(());
            }
            f = self.shared.wait_room(f);
        }
    }
}

/// The log writer on its threads. See the module documentation of [`crate::writer`].
#[derive(Debug)]
pub struct Log {
    shared: Arc<Shared>,
    call_limit: usize,
    writer: Option<JoinHandle<(Result<(), Fault>, LogWriter)>>,
    maint: Option<JoinHandle<()>>,
}

impl Log {
    /// Starts `kvik-writer` and `kvik-maint` on an opened writer.
    pub fn start(writer: LogWriter, clock: Arc<dyn Clock>) -> io::Result<Self> {
        Self::start_with(writer, clock, None)
    }

    /// [`Log::start`], with `kvik-maint` also writing the derived files (`format.md` A.18) as `dirs` says.
    pub fn start_with(
        writer: LogWriter,
        clock: Arc<dyn Clock>,
        dirs: Option<DirectoryOptions>,
    ) -> io::Result<Self> {
        Self::start_with_task(writer, clock, dirs, None)
    }

    /// [`Log::start_with`], with `kvik-maint` also stepping a background task within its share.
    #[doc(hidden)]
    pub fn start_with_task(
        mut writer: LogWriter,
        clock: Arc<dyn Clock>,
        dirs: Option<DirectoryOptions>,
        task: Option<Task>,
    ) -> io::Result<Self> {
        if let Some(t) = &task {
            t.share.check()?;
        }
        let mut dirs = dirs.map(|opts| {
            let start = writer.directory_start();
            let store = writer.store();
            Directories::new(
                store.fs().clone(),
                store.dir(),
                store.descriptor().store_id,
                start,
                opts,
            )
            .leaving_out(&writer.start_report().strays)
        });
        writer.set_sync_clock(clock.clone());
        let sync = Arc::new(SyncSignal::default());
        if task.is_some() {
            writer.set_sync_signal(sync.clone());
        }
        let cfg = writer.config().clone();
        let stats = writer.stats().clone();
        let en_route = writer.en_route();
        let on_way = Arc::new(writer.on_way());
        let halt = writer.halt();
        let fs = writer.store().fs().clone();
        let commit_clock = writer.commit_clock();
        let shared = Arc::new(Shared {
            turn: Mutex::new(Some(writer)),
            caller: cfg.commit_on_caller,
            caller_panic: Mutex::new(None),
            front: Mutex::new(Front {
                queue: IngestQueue::new(cfg.ingest_queue, cfg.ingest_queue_bytes),
                slots: HashMap::new(),
                wake: false,
                shutdown: false,
                read_only: false,
                waiting: None,
                mark_sync: false,
                writer_waiting: false,
                writer_until: None,
                room_waiters: 0,
            }),
            writer_cv: Condvar::new(),
            room_cv: Condvar::new(),
            maint: Mutex::new(Maint::default()),
            maint_cv: Condvar::new(),
            info: Mutex::new(Info {
                stats,
                reasons: Vec::new(),
                waiting_since: None,
                fault: None,
                progress: 0,
                progress_waiters: 0,
                stopped: false,
                sealed: Vec::new(),
                en_route,
                on_way,
            }),
            progress_cv: Condvar::new(),
            progress_wakers: Mutex::new((0, BTreeMap::new())),
            change_wakers: Mutex::new((0, BTreeMap::new())),
            stopping: AtomicBool::new(false),
            shut_down: AtomicBool::new(false),
            halt,
            fs,
            commit_clock,
            wakes: WakeCounters::default(),
            clock,
            sync,
            waits: Mutex::new(MaintWaits::default()),
            #[cfg(test)]
            held: Mutex::new(None),
            #[cfg(test)]
            seal_wait: AtomicBool::new(false),
        });
        if let Some(h) = dirs.as_ref().and_then(Directories::hook) {
            h.wake_with(MaintWake(Arc::downgrade(&shared)));
        }
        if let Some(d) = dirs.as_mut().filter(|_| !shared.halt.is_set()) {
            d.copy_at_open(shared.clock.monotonic());
        }
        let s = shared.clone();
        let maint = std::thread::Builder::new()
            .name("kvik-maint".into())
            .spawn(move || maint_loop(&s, dirs, task))?;
        let s = shared.clone();
        let w = std::thread::Builder::new()
            .name("kvik-writer".into())
            .spawn(move || writer_loop(&s));
        let w = match w {
            Ok(w) => w,
            Err(e) => {
                lock(&shared.maint).stop = true;
                shared.notify_maint();
                let _ = maint.join();
                return Err(e);
            }
        };
        Ok(Self {
            shared,
            call_limit: cfg.call_limit(),
            writer: Some(w),
            maint: Some(maint),
        })
    }

    fn enqueue(&self, items: Vec<Item>, mode: Mode, driven: bool) -> Result<Pending, SubmitError> {
        let call = Call::new(items, self.call_limit)?;
        let mut f = lock(&self.shared.front);
        loop {
            if f.read_only {
                return Err(SubmitError::ReadOnly);
            }
            if f.shutdown {
                return Err(SubmitError::ShutDown);
            }
            if mode == Mode::Try
                && let Some(w) = f.waiting
            {
                return Err(SubmitError::Busy(w));
            }
            if f.queue.has_room(call.len(), call.data_len()) {
                break;
            }
            if mode != Mode::Wait {
                return Err(SubmitError::Busy(Wait::QueueFull));
            }
            f = self.shared.wait_room(f);
        }
        let id = f
            .queue
            .push(call)
            .map_err(|_| SubmitError::Busy(Wait::QueueFull))?;
        let slot = Arc::new(Slot::default());
        f.slots.insert(id, slot.clone());
        f.wake = true;
        // A driven call is left for its caller's `drive` (Q-3207 C-3).
        let waiting = f.writer_waiting && !(driven && self.shared.caller);
        drop(f);
        if waiting {
            self.shared.notify_writer();
        }
        Ok(Pending { slot })
    }

    /// Queues a call, waiting while the queue is full (back-pressure).
    pub fn submit(&self, items: Vec<Item>) -> Result<Pending, SubmitError> {
        self.enqueue(items, Mode::Wait, false)
    }

    /// Queues a call without waiting: [`SubmitError::Busy`] names the reason ingest would wait.
    pub fn try_submit(&self, items: Vec<Item>) -> Result<Pending, SubmitError> {
        self.enqueue(items, Mode::Try, false)
    }

    /// [`Log::try_submit`] for a caller that then calls [`Log::drive`]: with `log.commit_on_caller` the writer
    /// thread is not woken for the call.
    pub fn try_submit_driven(&self, items: Vec<Item>) -> Result<Pending, SubmitError> {
        self.enqueue(items, Mode::Try, true)
    }

    /// [`Log::offer`] for a caller that then calls [`Log::drive`]: with `log.commit_on_caller` the writer thread
    /// is not woken for the call.
    pub fn offer_driven(&self, items: Vec<Item>) -> Result<Pending, SubmitError> {
        self.enqueue(items, Mode::Offer, true)
    }

    /// Commits a call queued by [`Log::offer_driven`] or [`Log::try_submit_driven`] on this thread if no other turn
    /// runs, until it completes or must wait (the sync-rate budget, the disk, a segment), and hands what is left to
    /// `kvik-writer`; if a turn runs, its holder commits the call (Q-3207). Without
    /// `log.commit_on_caller`, does nothing. Must follow every driven queueing, with no lock held that a turn takes.
    pub fn drive(&self, call: &CallHandle) {
        if !self.shared.caller {
            return;
        }
        // Held: the holder sees the call queued before it lets go. Poisoned: the panic failed every call.
        let Ok(t) = self.shared.turn.try_lock() else {
            return;
        };
        if t.is_none() {
            return;
        }
        let s = &self.shared;
        if let Err(p) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drive_turns(s, t, call)))
        {
            *lock(&s.caller_panic) = Some(CallerPanic(p));
        }
    }

    /// Queues a call if the queue has room for it now, as [`Log::submit`] would without waiting, whatever else
    /// ingest waits on; [`SubmitError::Busy`] with [`Wait::QueueFull`] otherwise. With [`Log::room`], a caller
    /// that must not wait while it holds a lock queues as `submit` does.
    pub fn offer(&self, items: Vec<Item>) -> Result<Pending, SubmitError> {
        self.enqueue(items, Mode::Offer, false)
    }

    /// Waits until no turn runs: `kvik-writer` sleeps or waits for the turn, and no caller drives.
    #[doc(hidden)]
    pub fn settle_turns(&self) {
        let t = self.shared.turn.lock();
        // A driven call queued while this held the turn found it held: its turn is handed to `kvik-writer` (Q-3300).
        let f = lock(&self.shared.front);
        if f.wake && f.writer_waiting {
            self.shared.notify_writer();
        }
        drop(t);
        drop(f);
    }

    /// A handle that waits for room in the queue without borrowing the log.
    pub fn room(&self) -> Room {
        Room {
            shared: self.shared.clone(),
        }
    }

    /// The writer's statistics, as of its last turn.
    pub fn stats(&self) -> LogStats {
        lock(&self.shared.info).stats.clone()
    }

    /// The health reasons, as of the writer's last turn.
    pub fn reasons(&self) -> Vec<Reason> {
        lock(&self.shared.info).reasons.clone()
    }

    /// How long ingest has waited, as of the writer's last turn: from the first turn that published a wait, through
    /// any change of its cause; `None` while it does not (Q-13678).
    pub fn ingest_waited(&self) -> Option<Duration> {
        self.watch().ingest_waited()
    }

    /// A handle that stops writes from another thread without keeping the store's lock alive.
    pub fn stopper(&self) -> Stopper {
        Stopper(self.shared.clone())
    }

    /// The fault that made the store read-only, if any.
    pub fn fault(&self) -> Option<Fault> {
        lock(&self.shared.info).fault.clone()
    }

    /// Waits until the writer has published a turn after `seen` (a value this returned before; 0 at first), at most
    /// `timeout`, and returns the latest value. A caller that watches for acknowledged batches, and must not run on
    /// the writer thread, waits here and then looks at [`Log::stats`]. Returns at once once the writer has stopped.
    pub fn wait_progress(&self, seen: u64, timeout: Duration) -> u64 {
        self.watch().wait_progress(seen, timeout)
    }

    /// A handle that waits for the writer's progress without holding the log, for a thread that outlives a borrow
    /// of it.
    pub fn watch(&self) -> Watch {
        Watch {
            shared: self.shared.clone(),
        }
    }

    /// Asks the writer to sync the mark now rather than at its timer, and waits until the mark on stable storage
    /// names at least the durable position at the call (`spec.md` §3 Durable mark: a file that would name a
    /// position above the last synced mark waits for the next mark sync or forces one). Returns the last synced
    /// position, or the fault if the store is or becomes read-only; after a shutdown, the last synced position.
    pub fn sync_mark(&self) -> Result<super::Position, Fault> {
        self.watch().sync_mark()
    }

    /// The descriptions of segments sealed, and of sealed segments no manifest record listed at the start, since the
    /// last call ([`LogWriter::take_sealed`]).
    pub fn take_sealed(&self) -> Vec<SealedFile> {
        std::mem::take(&mut lock(&self.shared.info).sealed)
    }

    /// The waits of creation ahead and seals for `kvik-maint` so far.
    #[doc(hidden)]
    pub fn maint_waits(&self) -> MaintWaits {
        lock(&self.shared.waits).clone()
    }

    /// Creation and seal wait totals, without copying the kept waits.
    #[doc(hidden)]
    pub fn maint_wait_totals(&self) -> (WaitTotals, WaitTotals) {
        let w = lock(&self.shared.waits);
        (w.creation_totals, w.seal_totals)
    }

    /// Entries queued.
    pub fn queue_depth(&self) -> usize {
        lock(&self.shared.front).queue.depth()
    }

    /// Clean shutdown: commits the calls already queued, finishes the seals under way, drops a description in flight
    /// (Q-221 (b)), syncs the mark and joins both threads. Calls that cannot be committed (ingest waiting on the disk) fail with
    /// [`CommitError::ShutDown`](super::CommitError::ShutDown). Returns the fault if the store became read-only.
    pub fn shutdown(mut self) -> Result<(), Fault> {
        self.shared.shut_down.store(true, Ordering::SeqCst);
        self.stop().0
    }

    /// [`Log::shutdown`], then, if the store did not become read-only, `then` on the stopped writer before the
    /// writer, and with it the store's lock, is dropped: for work that must finish under the single-writer lock
    /// after the clean shutdown's mark sync (`spec.md` §3 Single writer).
    pub fn shutdown_then<R>(mut self, then: impl FnOnce(&LogWriter) -> R) -> Result<R, Fault> {
        self.shared.shut_down.store(true, Ordering::SeqCst);
        let (r, writer) = self.stop();
        r?;
        Ok(then(
            writer.as_ref().expect("a writer after a clean shutdown"),
        ))
    }

    fn detach(&mut self) {
        lock(&self.shared.maint).stop = true;
        self.shared.notify_maint();
        self.writer = None;
        self.maint = None;
    }

    /// Unwinding must not join (a thread's panic would abort); the threads end on their own and release the store.
    fn signal_stop_detached(&mut self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        lock(&self.shared.front).shutdown = true;
        self.shared.notify_writer();
        self.shared.notify_room();
        self.detach();
    }

    fn stop(&mut self) -> (Result<(), Fault>, Option<LogWriter>) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        {
            lock(&self.shared.front).shutdown = true;
        }
        self.shared.notify_writer();
        self.shared.notify_room();
        // Called on one of the log's own threads (the last owner dropped there), it cannot wait for them: they end
        // on their own and are not joined.
        let me = Some(std::thread::current().id());
        let writer = self.writer.as_ref().map(|h| h.thread().id());
        let maint = self.maint.as_ref().map(|h| h.thread().id());
        if writer == me || maint == me {
            self.detach();
            return (Ok(()), None);
        }
        let w = self.writer.take().map(JoinHandle::join);
        {
            lock(&self.shared.maint).stop = true;
        }
        self.shared.notify_maint();
        let m = self.maint.take().map(JoinHandle::join);
        // Both threads are joined before a panic of either, or of a caller's turn, is passed on.
        let r = match w {
            Some(Ok((r, writer))) => (r, Some(writer)),
            Some(Err(p)) => std::panic::resume_unwind(p),
            None => (Ok(()), None),
        };
        if let Some(Err(p)) = m {
            std::panic::resume_unwind(p);
        }
        if let Some(CallerPanic(p)) = lock(&self.shared.caller_panic).take() {
            std::panic::resume_unwind(p);
        }
        r
    }
}

/// [`Log::stopper`]: stops writes; once the log has stopped it changes nothing.
#[derive(Clone)]
pub struct Stopper(Arc<Shared>);

impl Stopper {
    /// Stops every write as a fault does (`spec.md` §3 Write or sync failure), recording `f` unless a fault is
    /// recorded already; the writer takes a turn to publish it.
    pub fn stop_writes(&self, f: Fault) {
        self.0.halt.set(f);
        self.0.wake_writer();
        self.0.notify_maint();
    }
}

impl std::fmt::Debug for Stopper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Stopper")
    }
}

impl Drop for Log {
    fn drop(&mut self) {
        if self.writer.is_none() {
            return;
        }
        if std::thread::panicking() {
            self.signal_stop_detached();
        } else {
            let _ = self.stop();
        }
    }
}

#[cfg(test)]
mod tests;
