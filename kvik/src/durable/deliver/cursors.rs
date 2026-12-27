//! Cursor file writes (`spec.md` §4 Consumer state; `format.md` A.15), in three parts: what to write is taken under
//! the deliverer's lock, the file is written with no lock held, and the outcome is noted under the lock again. A
//! consumer has at most one write at a time, since a write goes at the offset the one before it ended at.
//!
//! No waker runs on a thread that holds a [`Slot`]: one that polls in place may confirm, and wait for that slot.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use kvik_log::cursor::{self, Checkpoint, CursorState};
use kvik_log::writer::{Fault as LogFault, Position as LogPos, Watch};

use super::hub::{Hub, lock};
use super::{Ctx, Deliverer, Rt, SECOND};
use crate::backend::Error;
use crate::env::Env;

/// When a cursor file write is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Due {
    /// At once.
    Now,
    /// If a second has passed since the last write.
    Timed,
    /// At once, the last write before a clean shutdown: it carries a checkpoint if the gates moved.
    Last,
}

/// Why a cursor file was not written.
#[derive(Debug)]
pub(crate) enum CursorError {
    /// The mark could not be synced: the log's own fault, which says nothing of the cursor files. The change stays
    /// to be written.
    Log(LogFault),
    /// The cursor file: never written again until a restart (`spec.md` §3 Write or sync failure).
    File(io::Error),
}

impl From<CursorError> for Error {
    fn from(e: CursorError) -> Error {
        Error::ReadOnly(match e {
            CursorError::Log(f) => f.to_string(),
            CursorError::File(e) => e.to_string(),
        })
    }
}

/// A consumer's state to write.
#[derive(Debug)]
pub(super) struct Job {
    state: CursorState,
    /// A new checkpoint, or the one the file holds, carried into a file written again.
    checkpoint: Option<Arc<Checkpoint>>,
    fresh: bool,
    file_end: Option<u64>,
    store_id: [u8; 16],
    wall: i64,
    mono: i64,
    /// [`Rt::changes`] when the state was taken.
    changes: u64,
}

/// What a due write comes to.
#[derive(Debug)]
pub(super) enum Step<J> {
    /// Nothing to write now; whether the file holds the consumer's state.
    Done(bool),
    /// Another write of the consumer's file runs.
    Busy,
    Write(J),
}

impl Job {
    /// Writes the file; `None` when the mark could not be synced past what it names. With `watch`, a file naming a
    /// position above the last synced mark forces a mark sync first (`spec.md` §3 Durable mark); a writer that has
    /// stopped syncs no more.
    fn write(
        &self,
        watch: Option<&Watch>,
        env: &Env,
        dir: &Path,
    ) -> Result<Option<u64>, CursorError> {
        let state = self.state.highest();
        let fresh = self.checkpoint.as_ref().filter(|_| self.fresh);
        let highest = fresh.map_or(state, |c| c.highest().max(state));
        if let Some(w) = watch
            && highest > w.mark_synced()
            && w.sync_mark().map_err(CursorError::Log)? < highest
        {
            return Ok(None);
        }
        #[cfg(test)]
        crate::durable::pause::at(dir, crate::durable::pause::Point::CursorWrite);
        let rec = cursor::Record {
            state: &self.state,
            checkpoint: self.checkpoint.as_deref(),
            fresh: self.fresh,
        };
        cursor::append_record(
            &*env.fs,
            dir,
            self.store_id,
            self.state.position.generation,
            self.wall,
            rec,
            self.file_end,
        )
        .map(Some)
        .map_err(CursorError::File)
    }
}

impl Rt {
    /// Notes that the state the cursor file holds changed.
    pub(super) fn touch(&mut self) {
        self.dirty = true;
        self.changes += 1;
    }

    /// Whether the cursor file was written less than a second ago, so that no timed write is due.
    pub(super) fn rests(&self, ctx: &Ctx<'_>) -> bool {
        self.last_write.is_some_and(|t| ctx.mono - t < SECOND)
    }
}

impl Deliverer {
    /// What a write of a consumer's cursor file that is `due` comes to; `busy`: one runs.
    fn cursor_job(
        &mut self,
        name: &str,
        due: Due,
        busy: bool,
        ctx: &Ctx<'_>,
    ) -> Result<Step<Job>, CursorError> {
        if self.closed || (self.stopping && due != Due::Last) {
            return Ok(Step::Done(false));
        }
        if self.failed {
            let e = io::Error::other("a cursor file write failed before");
            return Err(CursorError::File(e));
        }
        let fresh = self.checkpoint_wanted(name, due == Due::Last, ctx.mono);
        let Some(rt) = self.consumers.get(name) else {
            return Ok(Step::Done(false));
        };
        if !rt.dirty && !fresh {
            return Ok(Step::Done(true));
        }
        if due == Due::Timed && (busy || rt.rests(ctx)) {
            return Ok(Step::Done(false));
        }
        if busy {
            return Ok(Step::Busy);
        }
        let new = if fresh {
            self.checkpoint_content(name).map(Arc::new)
        } else {
            None
        };
        let rt = &self.consumers[name];
        let funnels: BTreeMap<u32, LogPos> = self
            .view
            .funnels(name)
            .map(|(id, f)| (id, f.incarnation))
            .collect();
        let state = CursorState {
            consumer: name.to_string(),
            position: rt.cursor,
            latches: rt
                .latches
                .values()
                .filter(|l| funnels.get(&l.funnel) == Some(&l.incarnation))
                .copied()
                .collect(),
            reset: rt.reset,
            gate: match &rt.gates {
                Some(run) => Some(super::gate_resume::cursor_out(run.confirmed)),
                None => rt.gate_saved,
            },
        };
        Ok(Step::Write(Job {
            state,
            fresh: new.is_some(),
            checkpoint: new.or_else(|| rt.checkpoint.clone()),
            file_end: rt.file_end,
            store_id: self.store_id,
            wall: ctx.wall,
            mono: ctx.mono,
            changes: rt.changes,
        }))
    }

    /// Notes what a write came to: whether it was made. A change made since its state was taken stays to be written.
    fn cursor_done(
        &mut self,
        job: Job,
        wrote: Result<Option<u64>, CursorError>,
    ) -> Result<bool, CursorError> {
        let end = match wrote {
            Ok(Some(end)) => end,
            Ok(None) => return Ok(false),
            Err(e) => {
                if matches!(e, CursorError::File(_)) {
                    self.failed = true;
                    self.wake_all = true;
                } else if let Some(rt) = self.consumers.get_mut(&job.state.consumer) {
                    rt.refused = true;
                    self.changed(&job.state.consumer);
                }
                return Err(e);
            }
        };
        let Some(rt) = self.consumers.get_mut(&job.state.consumer) else {
            return Ok(false);
        };
        let covers = rt.changes == job.changes;
        rt.file_end = Some(end);
        rt.last_write = Some(job.mono);
        rt.has_cursor = true;
        rt.dirty &= !covers;
        if job.fresh {
            rt.checkpoint = job.checkpoint;
            rt.checkpoint_at = Some(job.mono);
            rt.gate_dirty &= !covers;
        }
        if rt.closing.is_some_and(|n| n <= job.changes) {
            rt.closing = None;
            rt.paused = false;
            rt.reset_open = false;
            self.changed(&job.state.consumer);
        }
        Ok(true)
    }

    /// Writes every cursor file whose state changed (clean shutdown, after the last mark sync and before the store's
    /// lock is released), under one hold of the deliverer and once no other write runs ([`Hub::cursor_writes_end`]).
    pub(crate) fn flush_all(&mut self, ctx: &Ctx<'_>) -> Result<(), CursorError> {
        let names: Vec<String> = self.consumers.keys().cloned().collect();
        for n in names {
            if let Step::Write(job) = self.cursor_job(&n, Due::Last, false, ctx)? {
                let wrote = job.write(ctx.watch, ctx.env, ctx.dir);
                self.cursor_done(job, wrote)?;
            }
        }
        Ok(())
    }
}

/// How long a write, or a wait for one, lasts before health names it (Q-13319).
const SLOW: Duration = Duration::from_secs(1);

/// The cursor file writes running, by consumer, and the calls waiting for one to end, each with its start. A leaf
/// lock: nothing else is taken under it.
#[derive(Debug, Default)]
pub(super) struct Writes {
    state: Mutex<Running>,
    /// Notified at the end of each write.
    ended: Condvar,
}

#[derive(Debug, Default)]
struct Running {
    writing: BTreeMap<String, Instant>,
    next: u64,
    waiting: BTreeMap<u64, (String, Instant)>,
}

/// A consumer's one write, until dropped, however it ends.
#[derive(Debug)]
pub(super) struct Slot<'a> {
    of: &'a Writes,
    name: String,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        lock(&self.of.state).writing.remove(&self.name);
        self.of.ended.notify_all();
    }
}

/// A call waiting for a consumer's slot, until dropped.
struct Waiter<'a> {
    of: &'a Writes,
    token: u64,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        lock(&self.of.state).waiting.remove(&self.token);
    }
}

impl Writes {
    fn runs(&self, name: &str) -> bool {
        lock(&self.state).writing.contains_key(name)
    }

    /// Whether a write of a consumer's file runs, or a call waits to make one.
    pub(super) fn pending(&self, name: &str) -> bool {
        let s = lock(&self.state);
        s.writing.contains_key(name) || s.waiting.values().any(|(n, _)| n == name)
    }

    /// Takes a consumer's slot: under the deliverer's lock, where [`Writes::runs`] said it was free.
    fn take(&self, name: &str) -> Slot<'_> {
        lock(&self.state)
            .writing
            .insert(name.to_owned(), Instant::now());
        Slot {
            of: self,
            name: name.to_owned(),
        }
    }

    /// The writes running now.
    pub(super) fn running(&self) -> BTreeMap<String, Instant> {
        lock(&self.state).writing.clone()
    }

    /// Waits until each of `these` writes has ended.
    pub(super) fn wait_for(&self, these: &BTreeMap<String, Instant>) {
        self.wait(|s| these.iter().all(|(n, t)| s.writing.get(n) != Some(t)));
    }

    fn waiter(&self, name: &str) -> Waiter<'_> {
        let mut s = lock(&self.state);
        s.next += 1;
        let token = s.next;
        s.waiting.insert(token, (name.to_owned(), Instant::now()));
        Waiter { of: self, token }
    }

    fn wait(&self, ended: impl Fn(&Running) -> bool) {
        drop(
            self.ended
                .wait_while(lock(&self.state), |s| !ended(s))
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }

    /// The consumer whose write, or wait for one, has lasted longest.
    pub(super) fn slowest(&self) -> Option<(String, Duration)> {
        let s = lock(&self.state);
        s.writing
            .iter()
            .chain(s.waiting.values().map(|(n, t)| (n, t)))
            .min_by_key(|(_, t)| **t)
            .map(|(n, t)| (n.clone(), t.elapsed()))
    }
}

/// A write whose slot is taken.
pub(super) type Held<'a> = (Job, Slot<'a>);

impl Hub {
    /// [`Deliverer::cursor_job`] with the consumer's slot taken for a write, in the turn `d` is held for.
    pub(super) fn begin(
        &self,
        d: &mut Deliverer,
        name: &str,
        due: Due,
        ctx: &Ctx<'_>,
    ) -> Result<Step<Held<'_>>, CursorError> {
        Ok(
            match d.cursor_job(name, due, self.writes().runs(name), ctx)? {
                Step::Done(b) => Step::Done(b),
                Step::Busy => Step::Busy,
                Step::Write(job) => Step::Write((job, self.writes().take(name))),
            },
        )
    }

    /// Writes the file with no lock held, notes the outcome, and wakes who that concerns. A failed write is the store's
    /// fault.
    fn write(&self, (job, slot): Held<'_>) -> Result<bool, CursorError> {
        let watch = self.watch();
        let wrote = job.write(watch.as_ref(), self.env(), self.dir());
        let r = self.run_quiet(|d, _| {
            let r = d.cursor_done(job, wrote);
            if let Err(CursorError::File(e)) = &r {
                self.failed(e);
            }
            // In the turn that notes it: a consumer another thread wakes from here on finds no write running, and does
            // not wait for the end of this one.
            drop(slot);
            r
        });
        self.wake();
        r
    }

    /// Carries a write of a consumer's cursor file that `first` began to its end: whether the file holds the state it
    /// had. A write running already is waited for and does not count, as its state was taken before.
    pub(super) fn finish(
        &self,
        name: &str,
        first: Result<Step<Held<'_>>, CursorError>,
    ) -> Result<bool, CursorError> {
        let mut step = first?;
        let mut waiter = None;
        loop {
            match step {
                Step::Done(written) => return Ok(written),
                Step::Write(held) => return self.write(held),
                Step::Busy => {
                    waiter.get_or_insert_with(|| self.writes().waiter(name));
                    self.writes().wait(|s| !s.writing.contains_key(name));
                    step = self.run_quiet(|d, c| self.begin(d, name, Due::Now, c))?;
                }
            }
        }
    }

    /// The first timed write due of a consumer after `after`, by name, but of one the log refused a mark sync.
    pub(super) fn next_due(
        &self,
        d: &mut Deliverer,
        after: Option<&str>,
        ctx: &Ctx<'_>,
    ) -> Option<Held<'_>> {
        let names: Vec<String> = d
            .consumers
            .iter()
            .filter(|(n, rt)| !rt.refused && after.is_none_or(|a| n.as_str() > a))
            .map(|(n, _)| n.clone())
            .collect();
        names.iter().find_map(|n| {
            // A failure is the store's fault already.
            match self.begin(d, n, Due::Timed, ctx) {
                Ok(Step::Write(held)) => Some(held),
                _ => None,
            }
        })
    }

    /// Makes the timed writes due from `first` on, one consumer at a time, each begun once those the one before it
    /// concerns are woken.
    pub(super) fn write_due(&self, first: Option<Held<'_>>) {
        let mut next = first;
        while let Some(held) = next {
            let name = held.1.name.clone();
            // One the log refused concerns that consumer alone; a failed file ends all writes ([`Deliverer::failed`]).
            let _ = self.write(held);
            next = self.run_quiet(|d, c| self.next_due(d, Some(&name), c));
        }
    }

    /// The consumer whose cursor file write, or wait for one, has lasted longest, once that is [`SLOW`].
    pub(crate) fn slow_cursor_write(&self) -> Option<(String, Duration)> {
        self.writes().slowest().filter(|(_, d)| *d >= SLOW)
    }

    /// Waits until no cursor file write runs: once [`Deliverer::stopping`] is set, none begins but the last
    /// (Q-13298).
    pub(crate) fn cursor_writes_end(&self) {
        self.writes().wait(|s| s.writing.is_empty());
    }
}

#[cfg(test)]
mod tests;
