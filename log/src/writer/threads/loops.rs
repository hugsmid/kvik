//! The loops of `kvik-writer` and `kvik-maint`, and what each does if it panics. `kvik-maint` takes one piece of work
//! at a time (segment creation, a seal, a description, a step of the derived files), so a request or a seal never
//! waits behind more than one step of the derived files.

use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;

use super::super::directories::Directories;
use super::super::maint::{describe_sealed_until, directory_record};
use super::super::share::{Background, Governor, Next, Task, Verdict};
use super::super::{
    CallSource, CommitError, Done, Fault, FaultOp, LogWriter, Wait, create_segment,
    seal_segment_described,
};
use super::{CallHandle, MaintWaits, SeriesAt, Shared, SharedSource, lock};

/// Hands requests and seal jobs to `kvik-maint` and takes its results.
fn exchange(s: &Shared, w: &mut LogWriter) {
    let now = s.clock.monotonic();
    let mut m = lock(&s.maint);
    if let Some(r) = m.created.take() {
        w.segment_created(r);
    }
    for (job, r) in m.results.drain(..) {
        w.seal_done(job, r, now);
    }
    if let Some(r) = m.described.take() {
        w.unlisted_done(r, now);
    }
    let mut work = false;
    if let Some(req) = w.segment_request(s.clock.wall()) {
        m.request = Some(req);
        m.requested_at = Some(now);
        work = true;
    }
    let jobs = w.take_seal_jobs(now);
    work |= !jobs.is_empty();
    m.job_times.extend(jobs.iter().map(|_| now));
    m.jobs.extend(jobs);
    if !s.stopping.load(Ordering::SeqCst)
        && let Some(id) = w.take_unlisted(now)
    {
        m.describe = Some((w.log_dir().to_path_buf(), id));
        work = true;
    }
    if work {
        // Before `kvik-maint` can take the work: a seal renames its file into `log/` before it is described.
        lock(&s.info).en_route = true;
    }
    let series = m.series_at.is_some_and(|a| a.reached(w.stats()));
    if series {
        m.series_at = None;
        m.derived_now = true;
    }
    let idle = m.idle;
    drop(m);
    if (work || series) && idle {
        s.notify_maint();
    }
}

fn complete(s: &Shared, done: Vec<Done>) {
    if done.is_empty() {
        return;
    }
    let slots: Vec<_> = {
        let mut f = lock(&s.front);
        done.into_iter()
            .filter_map(|(id, r)| f.slots.remove(&id).map(|slot| (slot, r)))
            .collect()
    };
    for (slot, r) in slots {
        slot.complete(r, &s.wakes);
    }
}

fn publish(s: &Shared, w: &mut LogWriter) {
    let (waiters, changed, faulted) = {
        let mut i = lock(&s.info);
        let before = (i.stats.sealed_segments, i.fault.is_some());
        i.stats = w.stats().clone();
        i.reasons = w.reasons();
        i.waiting_since = w
            .waiting()
            .map(|_| i.waiting_since.unwrap_or_else(|| s.clock.monotonic()));
        i.fault = w.fault().cloned();
        i.progress += 1;
        i.sealed.extend(w.take_sealed());
        i.en_route = w.en_route();
        let on_way = w.on_way();
        if *i.on_way != on_way {
            i.on_way = Arc::new(on_way);
        }
        let changed = before != (i.stats.sealed_segments, i.fault.is_some());
        (
            i.progress_waiters > 0,
            changed,
            before.1 != i.fault.is_some(),
        )
    };
    s.progressed_if(waiters);
    if changed {
        s.changed();
    }
    if faulted {
        // Under its lock, so that `kvik-maint` is not between its look at the halt and its wait.
        drop(lock(&s.maint));
        s.notify_maint();
    }
    let mut f = lock(&s.front);
    f.read_only = w.fault().is_some();
    f.waiting = w.waiting();
}

/// Fails every queued or pending call with [`CommitError::OutcomeUnknown`] after a panic in a turn, turns the store
/// read-only and tells `kvik-maint` to stop. `stopped`: the writer thread's own panic, which stops it.
fn fail_after_panic(s: &Shared, message: &str, stopped: bool) {
    s.halt.set(Fault {
        op: FaultOp::Panic,
        path: Default::default(),
        kind: io::ErrorKind::Other,
        message: message.into(),
    });
    {
        let mut i = lock(&s.info);
        i.fault = s.halt.fault();
        // Under one lock with the fault: `Watch::stopped` never reads a stop without it.
        i.stopped |= stopped;
    }
    if stopped {
        s.progressed();
        s.changed();
    }
    let slots: Vec<_> = {
        let mut f = lock(&s.front);
        f.read_only = true;
        f.queue.drain();
        f.slots.drain().map(|(_, slot)| slot).collect()
    };
    for slot in slots {
        slot.complete(Err(CommitError::OutcomeUnknown), &s.wakes);
    }
    s.notify_room();
    lock(&s.maint).stop = true;
    s.notify_maint();
}

/// If `kvik-writer` panics: the store turns read-only, every queued or pending call fails with
/// [`CommitError::OutcomeUnknown`], and `kvik-maint` is told to stop.
struct PanicGuard<'a>(&'a Shared);

impl Drop for PanicGuard<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        fail_after_panic(self.0, "the writer thread panicked", true);
    }
}

/// A panic in a caller's turn has a writer panic's effect (Q-3207 C-4); `kvik-writer` is woken to find the turn
/// poisoned and stop.
struct CallerGuard<'a>(&'a Shared);

impl Drop for CallerGuard<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let s = self.0;
        fail_after_panic(s, "a commit turn panicked on a calling thread", false);
        s.progressed();
        s.changed();
        s.wake_writer();
    }
}

/// One turn over the writer, on `kvik-writer` or a caller's thread (Q-3207): every file operation of the log
/// is issued here, under the turn lock, in `step`'s order (C-1). Returns when the writer next needs to run.
fn turn(s: &Shared, w: &mut LogWriter) -> Option<Duration> {
    let sync_now = {
        let mut f = lock(&s.front);
        f.wake = false;
        std::mem::take(&mut f.mark_sync)
    };
    if sync_now {
        w.sync_mark_now(s.clock.monotonic());
        // `exchange` wakes `kvik-maint` for the synced mark, which it reads from the published statistics.
        publish(s, w);
    }
    exchange(s, w);
    let step = w.step(
        s.clock.monotonic(),
        s.clock.wall(),
        &mut SharedSource::new(s),
    );
    if s.sync.take_wake() && lock(&s.maint).idle {
        s.notify_maint();
    }
    // A roll or a seal in this step asks for maintenance work at once. Statistics and the read-only state are
    // published before any call of this step completes, so a caller that holds its acknowledgement sees them (C-2).
    exchange(s, w);
    publish(s, w);
    #[cfg(test)]
    let at_acks = (!step.done.is_empty()).then(|| w.batch_held());
    complete(s, step.done);
    w.release_batch();
    #[cfg(test)]
    if let Some(at) = at_acks {
        *lock(&s.held) = Some((at, w.batch_held()));
    }
    step.next
}

/// A caller's turns (Q-3207): while a turn is due, until its own call completes and at most one more. What is left is `kvik-writer`'s, woken only for a deadline earlier than its own (C-3).
pub(super) fn drive_turns(s: &Shared, mut t: MutexGuard<'_, Option<LogWriter>>, call: &CallHandle) {
    let _guard = CallerGuard(s);
    let mut extra = false;
    while let Some(w) = t.as_mut() {
        let next = turn(s, w);
        let mine = call.completed();
        let mut f = lock(&s.front);
        if f.room_waiters > 0 {
            s.notify_room();
        }
        let now = s.clock.monotonic();
        // A turn due now runs here, as `kvik-writer` would run it at once (C-1). `f.wake` is a call queued, or work
        // handed back, since this turn's step last read the queue: its driver found the turn held and returned.
        let due = next.is_some_and(|x| x <= now) || f.wake;
        if due && !f.shutdown && !(mine && extra) {
            extra |= mine;
            continue;
        }
        if f.writer_waiting {
            let earlier = match (next, f.writer_until) {
                (Some(n), Some(u)) => n < u,
                (Some(_), None) => true,
                (None, _) => false,
            };
            // Recorded, so that the callers after this one do not wake it again for the same deadline.
            if earlier {
                f.writer_until = next;
            }
            // A writer not waiting takes the turn next and runs it, so only a waiting one is woken (Q-3300).
            if earlier || f.wake {
                s.notify_writer();
            }
        }
        // Let go under `front`: a call queued after the look above finds the turn free.
        drop(t);
        drop(f);
        return;
    }
}

/// The writer as a turn's panic left it, once the turn lock is found poisoned: no file operation is started.
fn after_caller_panic(
    s: &Shared,
    mut t: MutexGuard<'_, Option<LogWriter>>,
) -> (Result<(), Fault>, LogWriter) {
    let w = t
        .take()
        .expect("the writer is taken only here and at the stop");
    drop(t);
    lock(&s.info).stopped = true;
    s.progressed();
    s.changed();
    (Err(s.halt.fault().expect("set by the caller's guard")), w)
}

pub(super) fn writer_loop(s: &Shared) -> (Result<(), Fault>, LogWriter) {
    let _guard = PanicGuard(s);
    let mut t = match s.turn.lock() {
        Ok(t) => t,
        Err(p) => return after_caller_panic(s, p.into_inner()),
    };
    loop {
        let next = turn(s, t.as_mut().expect("the writer until it stops"));
        let mut f = lock(&s.front);
        // Callers waiting for room re-check the read-only state and the shutdown this turn may have published.
        if f.room_waiters > 0 {
            s.notify_room();
        }
        if f.shutdown {
            let stuck = f
                .waiting
                .is_some_and(|x| matches!(x, Wait::DiskCritical { .. } | Wait::SealBlocked)); // Q-9620
            if f.queue.is_empty() || f.read_only || stuck {
                let rest: Vec<_> = f.queue.drain().into_iter().map(|c| c.id).collect();
                drop(f);
                complete(
                    s,
                    rest.into_iter()
                        .map(|id| (id, Err(CommitError::ShutDown)))
                        .collect(),
                );
                break;
            }
        }
        let now = s.clock.monotonic();
        match next {
            Some(x) if x <= now => continue,
            _ if f.wake => continue,
            until => {
                f.writer_waiting = true;
                f.writer_until = until;
                // Let go under `front`: a caller that queues next finds the turn free, or this thread waiting.
                drop(t);
                let mut f = match until {
                    Some(x) => {
                        s.writer_cv
                            .wait_timeout(f, x - now)
                            .unwrap_or_else(PoisonError::into_inner)
                            .0
                    }
                    None => s.writer_cv.wait(f).unwrap_or_else(PoisonError::into_inner),
                };
                f.writer_waiting = false;
                drop(f);
                t = match s.turn.lock() {
                    Ok(t) => t,
                    Err(p) => return after_caller_panic(s, p.into_inner()),
                };
            }
        }
    }
    let w = t.as_mut().expect("the writer until it stops");
    // Finish the seals under way (a blocked seal is left for the next start), then sync the mark. The turn lock is
    // held to the end, so a caller's `drive` finds it held and then the writer gone.
    #[cfg(test)]
    s.seal_wait.store(true, Ordering::SeqCst);
    // A seal can wait behind a hook step on `kvik-maint` that waits for a mark sync (Q-2720), so mark syncs are
    // still served here.
    while w.fault().is_none() && w.seals_running() {
        let sync_now = {
            let mut f = lock(&s.front);
            f.wake = false;
            std::mem::take(&mut f.mark_sync)
        };
        if sync_now {
            w.sync_mark_now(s.clock.monotonic());
            publish(s, w);
        }
        exchange(s, w);
        let f = lock(&s.front);
        if !f.wake {
            drop(
                s.writer_cv
                    .wait_timeout(f, Duration::from_millis(50))
                    .unwrap_or_else(PoisonError::into_inner),
            );
        }
    }
    let r = w.shutdown(s.clock.monotonic());
    publish(s, w);
    let w = t.take().expect("the writer until it stops");
    drop(t);
    lock(&s.info).stopped = true;
    s.progressed();
    s.changed();
    (r, w)
}

/// If `kvik-maint` panics: the store turns read-only and the writer is woken, so that it stops writing and its
/// shutdown does not wait for a seal that will never finish.
struct MaintGuard<'a>(&'a Shared);

impl Drop for MaintGuard<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.halt.set(Fault {
                op: FaultOp::Panic,
                path: Default::default(),
                kind: io::ErrorKind::Other,
                message: "the maintenance thread panicked".into(),
            });
            self.0.wake_writer();
        }
    }
}

pub(super) fn maint_loop(s: &Shared, mut dirs: Option<Directories>, task: Option<Task>) {
    let _guard = MaintGuard(s);
    let mut dirs_next: Option<Duration> = dirs.as_ref().map(|_| Duration::ZERO);
    let mut task = task.map(|t| Stepper::new(t, s.clock.monotonic()));
    let mut task_next: Option<Duration> = task.as_ref().map(|_| Duration::ZERO);
    let mut halted = false;
    loop {
        let mut m = lock(&s.maint);
        loop {
            // A description dropped at shutdown leaves the thread waiting for the seals the writer still hands out.
            if s.stopping.load(Ordering::SeqCst) {
                m.describe = None;
            }
            if m.request.is_some() || !m.jobs.is_empty() || m.describe.is_some() || m.stop {
                break;
            }
            if s.halt.is_set() && !halted {
                break;
            }
            if std::mem::take(&mut m.derived_now) && dirs_next.is_some() {
                dirs_next = Some(Duration::ZERO);
            }
            let now = s.clock.monotonic();
            let next = match (dirs_next, task_next) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            match next {
                Some(t) if t <= now => break,
                Some(t) => {
                    m.idle = true;
                    m = s
                        .maint_cv
                        .wait_timeout(m, t - now)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                    m.idle = false;
                    // A returning commit sync wakes a task that waits for one.
                    if task.as_ref().is_some_and(|t| t.on_sync) {
                        task_next = task_next.map(|t| t.min(s.clock.monotonic()));
                    }
                }
                None => {
                    m.idle = true;
                    m = s.maint_cv.wait(m).unwrap_or_else(PoisonError::into_inner);
                    m.idle = false;
                }
            }
        }
        // After a fault no file operation starts (`spec.md` §3 Write or sync failure) but the last status file's
        // (Q-13673); dropped work stays as it is.
        if s.halt.is_set() {
            m.request = None;
            m.requested_at = None;
            m.jobs.clear();
            m.job_times.clear();
            m.describe = None;
            let stop = m.stop;
            drop(m);
            halted = true;
            dirs_next = dirs.as_mut().and_then(|d| last_status(s, d, stop));
            task_next = None;
            if stop {
                return;
            }
            continue;
        }
        let now = s.clock.monotonic();
        if let Some(req) = m.request.take() {
            let waited = m.requested_at.take().map(|t| now.saturating_sub(t));
            drop(m);
            if let Some(d) = waited {
                let mut w = lock(&s.waits);
                let w = &mut *w;
                MaintWaits::push(&mut w.creation, &mut w.creation_totals, d);
            }
            let r = create_segment(&*s.fs, &req, &s.halt);
            lock(&s.maint).created = Some(r);
        } else if let Some(job) = m.jobs.pop_front() {
            let waited = m.job_times.pop_front().map(|t| now.saturating_sub(t));
            drop(m);
            if let Some(d) = waited {
                let mut w = lock(&s.waits);
                let w = &mut *w;
                MaintWaits::push(&mut w.seal, &mut w.seal_totals, d);
            }
            let r = seal_segment_described(&*s.fs, &job, &s.halt);
            if let (Some(d), Ok(sealed)) = (dirs.as_mut(), &r) {
                d.sealed(directory_record(&job, sealed, true));
                dirs_next = Some(Duration::ZERO);
            }
            if r.is_ok() && task.is_some() {
                task_next = Some(Duration::ZERO);
            }
            lock(&s.maint).results.push((job, r));
        } else if let Some((dir, id)) = m.describe.take() {
            drop(m);
            let stop = || s.stopping.load(Ordering::SeqCst) || s.halt.is_set();
            if let Some(r) = describe_sealed_until(&*s.fs, &dir, &id, &stop) {
                lock(&s.maint).described = Some(r);
            }
        } else {
            let stop = m.stop;
            drop(m);
            if let Some(d) = dirs.as_mut() {
                if stop {
                    let (synced, stopped) = {
                        let i = lock(&s.info);
                        (i.stats.mark_synced, i.stopped)
                    };
                    d.finish(synced, s.clock.monotonic(), s.clock.wall());
                    // `Log::detach` does not wait for the writer, whose shutdown may still fail.
                    if s.halt.is_set() {
                        last_status(s, d, true);
                    } else if stopped && s.shut_down.load(Ordering::SeqCst) {
                        d.clean_stop(synced, s.clock.monotonic(), s.clock.wall());
                    }
                    return;
                }
                if dirs_next.is_some_and(|t| t <= now) {
                    dirs_next = run_directories(s, d);
                }
            }
            if stop {
                return;
            }
            if let Some(t) = task.as_mut()
                && task_next.is_some_and(|n| n <= now)
            {
                task_next = Some(t.turn(s));
            }
            continue;
        }
        s.wake_writer();
    }
}

/// A background task, its governor and whether it waits for a commit sync to return.
struct Stepper {
    task: Box<dyn Background>,
    governor: Governor,
    on_sync: bool,
}

/// How long an idle task waits before it is asked again, when no seal comes first.
const IDLE_RECHECK: Duration = Duration::from_secs(1);

impl Stepper {
    fn new(t: Task, now: Duration) -> Self {
        Self {
            task: t.task,
            governor: Governor::new(t.share, now),
            on_sync: false,
        }
    }

    /// Runs one step if the share admits it; returns when to come back.
    fn turn(&mut self, s: &Shared) -> Duration {
        let now = s.clock.monotonic();
        let piece = match self.task.next() {
            Next::Idle => {
                self.on_sync = false;
                s.sync.want(false);
                return now + IDLE_RECHECK;
            }
            Next::Cpu => None,
            Next::Device(n) => Some(n),
        };
        let pressure = lock(&s.front).waiting.is_some();
        let state = s.sync.state(pressure);
        match self.governor.admit(now, piece, &state) {
            Verdict::Go => {
                self.on_sync = false;
                s.sync.want(false);
                self.task.step();
                let end = s.clock.monotonic();
                self.governor
                    .worked(now, end, piece, &s.sync.state(pressure));
                lock(&s.waits).steps += 1;
                end
            }
            Verdict::Wait { until, on_sync } => {
                self.on_sync = on_sync;
                s.sync.want(on_sync);
                until
            }
        }
    }
}

/// Tries the last status file of a store that turned read-only; returns when to try again. `halted` is told rather than
/// read from the published fault, which lags the halt.
fn last_status(s: &Shared, d: &mut Directories, stop: bool) -> Option<Duration> {
    let synced = lock(&s.info).stats.mark_synced;
    let (now, wall) = (s.clock.monotonic(), s.clock.wall());
    if stop {
        d.stop_status(true, synced, now, wall);
        return None;
    }
    d.last_status(true, synced, now, wall).map(|t| now + t)
}

/// Runs the derived files' due work; asks the writer for a mark sync when a sealed segment waits for one (`spec.md`
/// §3 Durable mark: a write that would name a position above the last synced mark forces the next mark sync).
fn run_directories(s: &Shared, d: &mut Directories) -> Option<Duration> {
    let (synced, durable) = {
        let i = lock(&s.info);
        (i.stats.mark_synced, i.stats.durable)
    };
    let now = s.clock.monotonic();
    let after = d.run(synced, now, s.clock.wall());
    // Due at the synced mark already: `d.run` gave the wait until its next try.
    let series = d
        .series_due_at()
        .filter(|at| synced.sequence < *at)
        .map(|at| {
            if durable.sequence >= at {
                SeriesAt::Synced(at)
            } else {
                SeriesAt::Durable(at)
            }
        });
    let changed = std::mem::replace(&mut lock(&s.maint).series_at, series) != series;
    let sync = d.waits_for(synced) || matches!(series, Some(SeriesAt::Synced(_)));
    if sync {
        lock(&s.front).mark_sync = true;
    }
    // The writer looks at `series_at` in its turns, and its last may have passed the sequence before it was set.
    if sync || (changed && series.is_some()) {
        s.wake_writer();
    }
    after.map(|a| now + a)
}
