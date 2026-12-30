//! The deliverer of a writer with what its calls share, and the `kvik-deliver` thread.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::Waker;
use std::time::{Duration, Instant};

use kvik_log::reader::LogReader;
use kvik_log::writer::{Fault as LogFault, FaultOp, Watch};

use super::cursors::{CursorError, Due, Writes};
use super::owed::Owed;
use super::published::{Emits, Published};
use super::signal::Signal;
use super::{Bound, Ctx, Deliverer, Stamp, StartRead};
use crate::backend::Error;
use crate::consume::{DeliveryId, Start};
use crate::durable::clock::Clocks;
use crate::durable::loss::Latch as LossLatch;
use crate::durable::wfold_tree::TreeSeat;
use crate::env::Env;
use crate::health::{ConsumerStats, DeliveryStats, Reason};
use kvik_log::writer::Position as LogPos;

/// The emits acknowledged since the deliverer last took them.
#[derive(Debug, Default)]
struct Acked {
    noted: Vec<(LogPos, Stamp)>,
    /// The first of those the running turn took that lies above its head.
    taking: Option<(LogPos, Stamp)>,
}

impl Acked {
    fn take(&mut self, head: LogPos) -> Vec<(LogPos, Stamp)> {
        let noted = std::mem::take(&mut self.noted);
        self.taking = noted.iter().copied().filter(|(p, _)| *p > head).min();
        noted
    }

    /// The first above `head`, of those the running turn took and those noted since.
    fn first_above(&self, head: LogPos) -> Option<Stamp> {
        let all = self.taking.iter().chain(&self.noted);
        all.filter(|(p, _)| *p > head).min().map(|(_, s)| *s)
    }
}

/// The deliverer of a writer with what its calls share: the writer's progress, the clocks and a cursor file fault.
/// The `kvik-deliver` thread holds one too, never the writer, so dropping the last `Store` clone stops the store at
/// once, as a crash would.
#[derive(Debug)]
pub(crate) struct Hub {
    deliverer: Mutex<Deliverer>,
    /// What the calls that only ask read, as of the deliverer's last run (Q-13316).
    published: Mutex<Published>,
    watch: Mutex<Option<Watch>>,
    env: Env,
    dir: PathBuf,
    clocks: Arc<Clocks>,
    /// A cursor file write or sync failed: the store is read-only (`spec.md` §3 Write or sync failure).
    pub(crate) fault: Mutex<Option<LogFault>>,
    /// The fault of the start or of a registry file write, or that the store was superseded, from the start on.
    pub(super) own_fault: OnceLock<Arc<Mutex<Option<LogFault>>>>,
    /// Held for the one read of the log a catch-up makes at a time. Taken with no other lock held; the deliverer's is
    /// taken under it.
    pub(super) reading: Mutex<()>,
    pub(crate) closed: AtomicBool,
    /// A consumer is known or being taken; never lowered. Until then an `emit` notes neither its batch nor the timers
    /// due, and the `kvik-deliver` thread alone reads batches back (Q-706). Raised at open when the start found a
    /// consumer only as a precaution: a consumer not taken in this run is neither fed nor evaluated.
    consumers: AtomicBool,
    /// When the timers last ran ([`Deliverer::tick`]), on the process's clock: the `kvik-deliver` thread runs them
    /// only when no call has for a second, so calls that run them (emits, polls, `tick`) keep the order the model
    /// backend gives; and not at all when the environment turns background timers off (`Env::background_timers`).
    last_tick: Mutex<Instant>,
    /// Emits acknowledged since the deliverer last took them, with the clocks at each ([`Hub::acked`]).
    acked: Mutex<Acked>,
    /// Runs of the timers emits noted since the deliverer last took them ([`Hub::owe_timers`]).
    owed: Mutex<Owed>,
    /// The cursor file writes running.
    writes: Writes,
    /// The commit time read from the log for a cursor below those the index holds, by consumer, and the cursor's value
    /// ([`super::age`]).
    pub(super) age_reads: Mutex<BTreeMap<String, (LogPos, Option<i64>)>>,
    /// Reads of the log for an age or a start time, which [`Hub::delivery_stats`] counts among the slow ones.
    pub(super) slow_reads: AtomicU64,
    /// [`IDLE_READ`], which a unit test may lengthen at open.
    idle_read: Duration,
    /// What the `kvik-deliver` thread waits on while no consumer is known (Q-3270).
    signal: Arc<Signal>,
    /// What a caller waits on while another judges its consumer's gates (Q-13449).
    pub(super) starts: super::gate_start::Starts,
}

/// How often the `kvik-deliver` thread reads acknowledged batches back while no consumer is known: it bounds how far
/// behind the delivery reader, its lease and its counts run (Q-1490).
const IDLE_READ: Duration = Duration::from_secs(1);

/// Acknowledgements kept at most between two turns of the deliverer. A batch without one is taken as of the turn that
/// takes it (Q-13317).
const ACKED: usize = 1 << 16;

#[cfg(test)]
thread_local! {
    /// Set by tests: the idle read interval of a store opened on this thread, so that no idle read falls in a burst.
    pub(crate) static IDLE_READ_AT_OPEN: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

fn idle_read() -> Duration {
    #[cfg(test)]
    if let Some(d) = IDLE_READ_AT_OPEN.get() {
        return d;
    }
    IDLE_READ
}

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Hub {
    pub(crate) fn new(d: Deliverer, env: Env, dir: &Path, clocks: Arc<Clocks>) -> Arc<Hub> {
        let mut published = Published::default();
        published.update(&d);
        Arc::new(Hub {
            published: Mutex::new(published),
            consumers: AtomicBool::new(d.has_consumers()),
            deliverer: Mutex::new(d),
            watch: Mutex::new(None),
            env,
            dir: dir.to_path_buf(),
            clocks,
            fault: Mutex::new(None),
            own_fault: OnceLock::new(),
            reading: Mutex::new(()),
            closed: AtomicBool::new(false),
            last_tick: Mutex::new(Instant::now()),
            acked: Mutex::default(),
            owed: Mutex::default(),
            writes: Writes::default(),
            age_reads: Mutex::default(),
            slow_reads: AtomicU64::new(0),
            idle_read: idle_read(),
            signal: Arc::default(),
            starts: super::gate_start::Starts::default(),
        })
    }

    /// Runs `f` on the deliverer with the clocks now, then wakes the consumers waiting if something changed.
    pub(crate) fn run<R>(&self, f: impl FnOnce(&mut Deliverer, &Ctx<'_>) -> R) -> R {
        let r = self.run_quiet(f);
        self.wake();
        r
    }

    /// Wakes the consumers waiting that something changed for since the last call, or all of them once closed.
    pub(crate) fn wake(&self) {
        let closed = self.closed.load(Ordering::SeqCst);
        let wakers = lock(&self.deliverer).take_wakers(closed);
        for w in wakers {
            w.wake();
        }
    }

    /// Notes that an emit whose call ends at `last` was acknowledged now. Its batch is read back by the
    /// `kvik-deliver` thread or the next call that takes batches, off the emit's path, and taken as of this instant.
    pub(crate) fn acked(&self, last: LogPos) {
        let at = self.stamp();
        let mut acked = lock(&self.acked);
        if acked.noted.len() < ACKED {
            acked.noted.push((last, at));
        }
    }

    /// The turn's bound and clocks, with no batch committed between the two: see [`Bound`].
    fn bounded(&self, watch: Option<&Watch>) -> (Option<Bound>, Stamp) {
        let mut bound = watch.map(Bound::of);
        loop {
            #[cfg(test)]
            crate::durable::pause::at(&self.dir, crate::durable::pause::Point::TurnClocks);
            let at = self.stamp();
            let again = watch.map(Bound::of);
            if again == bound {
                return (bound, at);
            }
            bound = again;
        }
    }

    fn stamp(&self) -> Stamp {
        Stamp {
            now: self.clocks.now(),
            wall: self.env.clock.wall().0,
            mono: i64::try_from(self.env.clock.monotonic().0).unwrap_or(i64::MAX),
        }
    }

    /// Notes that the timers are due now, at the last durable position ([`super::owed`]).
    pub(crate) fn owe_timers(&self) {
        // The clocks first ([`Owed::note`]).
        let at = self.stamp();
        if let Some(w) = self.watch() {
            let upto = w.durable();
            lock(&self.owed).note(upto, at);
        }
    }

    /// Raised before a consumer is taken, ahead of the pumps that set it up: every batch acknowledged before an emit
    /// read the flag lowered is then taken before the consumer exists (Q-706).
    /// Wakes the `kvik-deliver` thread before it returns, so that it waits on the writer's progress from then on
    /// (Q-3270).
    pub(crate) fn consumer_coming(&self) {
        self.consumers.store(true, Ordering::SeqCst);
        self.signal.raise();
    }

    /// Closes the deliverer to the `kvik-deliver` thread and wakes it to stop.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.signal.raise();
    }

    /// Notifications of the `kvik-deliver` thread's own condition so far.
    #[cfg(test)]
    pub(crate) fn signal_notified(&self) -> u64 {
        self.signal.notified()
    }

    /// Whether an emit has to note its batch and the timers due (Q-706).
    pub(crate) fn has_consumers(&self) -> bool {
        self.consumers.load(Ordering::SeqCst)
    }

    /// Runs `f` on the deliverer without waking anyone: for a caller that holds a lock a waker might take. What
    /// changed is woken by the next run, the `kvik-deliver` thread's at the latest, which the writer's progress
    /// wakes once a consumer is known (with none, no one waits on the deliverer).
    pub(crate) fn run_quiet<R>(&self, f: impl FnOnce(&mut Deliverer, &Ctx<'_>) -> R) -> R {
        let watch = self.watch();
        let mut d = lock(&self.deliverer);
        // Before the bound, which then has every batch durable before the fault.
        let fault = self.fault();
        // The clocks are read once the deliverer is held: a call that waited for it acts at the time after the wait,
        // never at one from before it (a condition runner created in the past would fire early). The acknowledgements
        // are taken after them.
        let (bound, Stamp { now, wall, mono }) = self.bounded(watch.as_ref());
        let acked = lock(&self.acked).take(d.head);
        // Kept by the deliverer whatever `f` does: a call that takes no batch must not drop an instant (Q-1119).
        d.note_acked(acked);
        let owed = std::mem::take(&mut *lock(&self.owed));
        d.owed.append(owed);
        d.at(mono);
        let ctx = Ctx {
            watch: watch.as_ref(),
            bound,
            fault: fault.as_ref(),
            env: &self.env,
            dir: &self.dir,
            clocks: &self.clocks,
            now,
            wall,
            mono,
        };
        #[cfg(test)]
        crate::durable::pause::at(&self.dir, crate::durable::pause::Point::TurnBegun);
        let r = f(&mut d, &ctx);
        if std::mem::take(&mut d.ticked) {
            *lock(&self.last_tick) = Instant::now();
        }
        lock(&self.published).update(&d);
        // Seen by the calls that ask until the copy has them.
        lock(&self.acked).taking = None;
        r
    }

    /// Counts of what taking the log met.
    pub(crate) fn delivery_stats(&self) -> DeliveryStats {
        let mut s = lock(&self.published).delivery();
        s.slow_path += self.slow_reads.load(Ordering::Relaxed);
        s
    }

    /// Deliveries and evaluations made without data that could not be read, and the reason for a window's deferral that
    /// has lasted.
    pub(crate) fn doubts(&self) -> ((u64, u64), Option<Reason>) {
        lock(&self.published).doubts()
    }

    /// Damaged regions a consumer's read met that no scanning reader of the process has reported to `latch` by now
    /// (Q-929).
    pub(crate) fn regions_unreported(&self, latch: &LossLatch) -> u64 {
        let unread = lock(&self.published).unread();
        unread
            .spans()
            .filter(|&(f, a, z)| !latch.covers(f, a, z))
            .count() as u64
    }

    /// Per-consumer statistics.
    pub(crate) fn consumer_stats(&self, name: &str) -> Option<ConsumerStats> {
        // Held over the look at the copy, so that a turn that ends meanwhile shows its batches in one of the two.
        let acked = lock(&self.acked);
        let (mut stats, age) = lock(&self.published).stats(name)?;
        let age = age.or_noted(|head| acked.first_above(head).map(|s| s.now));
        drop(acked);
        stats.cursor_age = self.cursor_age(name, age);
        Some(stats)
    }

    /// What a consumer bound to a live handle may emit.
    pub(crate) fn emits(&self, name: &str) -> Option<Arc<Emits>> {
        lock(&self.published).emits(name)
    }

    pub(super) fn writes(&self) -> &Writes {
        &self.writes
    }

    pub(super) fn env(&self) -> &Env {
        &self.env
    }

    pub(super) fn clocks(&self) -> &Clocks {
        &self.clocks
    }

    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(super) fn watch(&self) -> Option<Watch> {
        lock(&self.watch).clone()
    }

    /// Takes the batches acknowledged and runs the timers due, then makes the cursor file writes due. One another
    /// thread was making already is waited for, so that on return all those due are made.
    pub(crate) fn tick(&self) {
        self.run(|d, c| {
            d.pump(c);
            d.tick(c);
        });
        let (running, first) =
            self.run_quiet(|d, c| (self.writes.running(), self.next_due(d, None, c)));
        self.write_due(first);
        self.writes.wait_for(&running);
    }

    /// Confirms a delivery and those handed out before it ([`Deliverer::confirm`]), `open` checked first in the same
    /// turn. Returns once a cursor file write due at once is over: whether it was made, or may wait.
    pub(crate) fn confirm(
        &self,
        name: &str,
        id: DeliveryId,
        open: impl FnOnce() -> Result<(), Error>,
    ) -> Result<Result<bool, CursorError>, Error> {
        self.change(name, |d, _| {
            open()?;
            d.confirm(name, id)
        })
    }

    /// Takes a handle for a consumer ([`Deliverer::take`]) after `first` in the same turn, `freed` run between the two.
    /// A start at a time that `read` does not answer for is read with the deliverer free, and the turn made again.
    /// Returns once its cursor file is written, if that is due: whether it was.
    pub(crate) fn take(
        &self,
        name: &str,
        start: Start,
        mut read: Option<StartRead>,
        mut first: impl FnMut(&mut Deliverer, &Ctx<'_>) -> Result<(), Error>,
        mut freed: impl FnMut(&mut Deliverer),
    ) -> Result<Result<bool, CursorError>, Error> {
        loop {
            let mut job = None;
            let written = self.change(name, |d, c| {
                first(d, c)?;
                job = d.start_job(name, start, read.as_ref());
                if job.is_some() {
                    return Ok(None);
                }
                freed(d);
                d.take(name, start, read.as_ref(), c)
            })?;
            match job {
                Some(job) => read = Some(self.read_start(&job)?),
                None => return Ok(written),
            }
        }
    }

    /// Runs `f`, which changes consumer `name`, and makes the cursor file write it leaves due, begun once the wakers
    /// have run.
    fn change(
        &self,
        name: &str,
        f: impl FnOnce(&mut Deliverer, &Ctx<'_>) -> Result<Option<Due>, Error>,
    ) -> Result<Result<bool, CursorError>, Error> {
        let due = self.run(|d, c| {
            let due = f(d, c)?;
            // Spares most confirmations the second turn.
            let rests = due == Some(Due::Timed) && d.consumers[name].rests(c);
            Ok::<_, Error>(due.filter(|_| !rests))
        })?;
        let Some(due) = due else {
            return Ok(Ok(true));
        };
        let first = self.run_quiet(|d, c| self.begin(d, name, due, c));
        let wrote = self.finish(name, first);
        Ok(wrote.map(|w| w || due == Due::Timed))
    }

    /// A log reader for a job that judges a gate's start, passing over what the deliverer's does; none when it cannot
    /// be opened. It lives as long as the job's caller, so that its lease holds no release back for longer.
    pub(super) fn gate_reader(&self, past: Option<(u32, u64)>) -> Option<LogReader> {
        crate::durable::start::log_reader_past(&self.dir, &self.env, past).ok()
    }

    #[cfg(test)]
    pub(super) fn pause(&self, at: crate::durable::pause::Point) {
        crate::durable::pause::at(&self.dir, at);
    }

    /// Holds the deliverer, for a test that makes a call wait for it.
    #[cfg(test)]
    pub(crate) fn hold(&self) -> MutexGuard<'_, Deliverer> {
        lock(&self.deliverer)
    }

    /// When the timers last ran, as the `kvik-deliver` thread sees it.
    #[cfg(test)]
    pub(crate) fn last_tick(&self) -> Instant {
        *lock(&self.last_tick)
    }

    /// Gives the window folds the stored nodes of `seat`.
    pub(crate) fn tree(&self, seat: TreeSeat) {
        lock(&self.deliverer).tree = Some(seat);
    }

    /// Records a cursor file fault. The run that noted it wakes every consumer ([`Deliverer::take_wakers`]).
    pub(crate) fn failed(&self, e: &io::Error) {
        let mut f = lock(&self.fault);
        if f.is_none() {
            *f = Some(LogFault {
                op: FaultOp::Write,
                path: self.dir.join(kvik_log::cursor::CURSORS_DIR),
                kind: e.kind(),
                message: e.to_string(),
            });
        }
        drop(f);
        self.signal.raise();
    }

    /// Starts watching the writer and the `kvik-deliver` thread, which takes acknowledged batches when the writer
    /// progresses, writes the cursor files that are due, runs the timers when no call has for a second, and wakes the
    /// consumers a fault or a failed read concerns: at least once a second. While no
    /// consumer is known it sleeps through commits: only a seal, a fault, a stop, a consumer taken, shutdown or its
    /// timer wakes it (Q-3270).
    pub(crate) fn start(
        self: &Arc<Self>,
        watch: Watch,
        own_fault: Arc<Mutex<Option<LogFault>>>,
    ) -> io::Result<()> {
        let _ = self.own_fault.set(own_fault);
        *lock(&self.watch) = Some(watch.clone());
        // Before the seal count is read below: a seal published in between raises the signal.
        watch.on_change(Waker::from(self.signal.clone()));
        let hub = self.clone();
        let timers = self.env.background_timers;
        // With no consumer and no timers, only the idle read needs the thread back unasked.
        let backstop = if timers {
            Duration::from_secs(1).min(hub.idle_read)
        } else {
            hub.idle_read
        };
        std::thread::Builder::new()
            .name("kvik-deliver".into())
            .spawn(move || {
                let mut seen = 0;
                let mut raised = 0;
                let mut read_at = Instant::now();
                let mut sealed = watch.stats().sealed_segments;
                let mut wait = None;
                let mut faulted = false;
                loop {
                    // The flag is read before waiting and never lowered: a take raises it before the signal, so a
                    // wait that began on the signal is ended by it, and later waits are on progress (Q-3270).
                    if hub.has_consumers() {
                        seen = watch.wait_progress(seen, wait.unwrap_or(Duration::from_secs(1)));
                    } else {
                        raised = hub.signal.wait(raised, wait.unwrap_or(backstop));
                    }
                    if watch.stopped() || hub.closed.load(Ordering::SeqCst) {
                        // The timers have no thread any more. A shutdown wakes the consumers itself, once the store's
                        // lock is free.
                        if watch.stopped() && hub.run_quiet(|d, _| !d.stopping) {
                            hub.wake_all();
                        }
                        break;
                    }
                    #[cfg(test)]
                    crate::durable::pause::at(
                        &hub.dir,
                        crate::durable::pause::Point::DeliverThread,
                    );
                    let due = timers && lock(&hub.last_tick).elapsed() >= Duration::from_secs(1);
                    // With no consumer known the batches have no reader yet: a take pumps before it computes the
                    // consumer's start, so reading them back on each progress is work nobody needs (Q-1490). A seal
                    // still reads at once: the series directory written for it covers what the read-back folded.
                    let now_sealed = watch.stats().sealed_segments;
                    let read = due
                        || hub.has_consumers()
                        || now_sealed != sealed
                        || read_at.elapsed() >= hub.idle_read;
                    if !read {
                        continue;
                    }
                    #[cfg(test)]
                    crate::durable::pause::at(&hub.dir, crate::durable::pause::Point::DeliverRead);
                    read_at = Instant::now();
                    sealed = now_sealed;
                    hub.run(|d, c| {
                        d.pump(c);
                        // Not when the pump made a run an emit owed.
                        if due && !d.ticked {
                            d.tick(c);
                        }
                        d.retry_reads();
                        hub.watch_fault(d, &mut faulted, c);
                    });
                    let (first, next) =
                        hub.run_quiet(|d, c| (hub.next_due(d, None, c), d.gate_wait()));
                    // A gate timer due before the next second wakes the thread for it (spec §6 Gates, Clock).
                    wait = next.filter(|_| timers);
                    hub.write_due(first);
                }
            })?;
        Ok(())
    }
}
