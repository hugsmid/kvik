//! Watching the writer's progress: the condition variable and the wakers each published turn wakes.

use std::sync::{Arc, MutexGuard, PoisonError};
use std::task::Waker;
use std::time::Duration;

use super::super::{Fault, LogStats, Reason};
use super::{Info, Shared, Wakes, Woken, lock};

impl Shared {
    /// Wakes the progress waiters and wakers once `info` names the new turn.
    pub(super) fn progressed(&self) {
        self.progressed_if(true);
    }

    /// [`Shared::progressed`], with the condition notified only if `waiters`, read under `info` as the turn was
    /// named there: a waiter that came later saw the turn before it waited.
    pub(super) fn progressed_if(&self, waiters: bool) {
        if waiters {
            self.wakes.count(Woken::Progress);
            self.progress_cv.notify_all();
        }
        for w in lock(&self.progress_wakers).1.values() {
            self.wakes.count(Woken::Progress);
            w.wake_by_ref();
        }
    }

    /// Wakes the change wakers once `info` names the seal, the fault or the stop.
    pub(super) fn changed(&self) {
        for w in lock(&self.change_wakers).1.values() {
            self.wakes.count(Woken::Changed);
            w.wake_by_ref();
        }
    }

    fn wait_info_while<'a>(
        &self,
        mut i: MutexGuard<'a, Info>,
        timeout: Option<Duration>,
        mut cond: impl FnMut(&mut Info) -> bool,
    ) -> MutexGuard<'a, Info> {
        i.progress_waiters += 1;
        let mut i = match timeout {
            Some(t) => {
                self.progress_cv
                    .wait_timeout_while(i, t, &mut cond)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
            None => self
                .progress_cv
                .wait_while(i, &mut cond)
                .unwrap_or_else(PoisonError::into_inner),
        };
        i.progress_waiters -= 1;
        i
    }
}

/// Watches the writer's progress ([`Log::watch`](super::Log::watch)).
#[derive(Clone, Debug)]
pub struct Watch {
    pub(super) shared: Arc<Shared>,
}

impl Watch {
    /// As [`Log::wait_progress`](super::Log::wait_progress).
    pub fn wait_progress(&self, seen: u64, timeout: Duration) -> u64 {
        let i = lock(&self.shared.info);
        self.shared
            .wait_info_while(i, Some(timeout), |i| i.progress == seen && !i.stopped)
            .progress
    }

    /// The writer's commit clock.
    pub fn commit_clock(&self) -> Arc<super::super::CommitClock> {
        self.shared.commit_clock.clone()
    }

    /// As [`Log::take_sealed`](super::Log::take_sealed): each description is handed out once, to either.
    pub fn take_sealed(&self) -> Vec<crate::segment::SealedFile> {
        std::mem::take(&mut lock(&self.shared.info).sealed)
    }

    /// Whether a description may still reach [`Watch::take_sealed`] without a new seal ([`LogWriter::en_route`]
    /// as last published); read it before `take_sealed` so a description published between is not missed.
    ///
    /// [`LogWriter::en_route`]: super::super::LogWriter::en_route
    pub fn en_route(&self) -> bool {
        lock(&self.shared.info).en_route
    }

    /// [`LogWriter::on_way`](super::super::LogWriter::on_way) as last published.
    pub fn on_way(&self) -> Arc<std::collections::BTreeSet<u64>> {
        lock(&self.shared.info).on_way.clone()
    }

    /// Whether the writer thread has ended.
    pub fn stopped(&self) -> bool {
        lock(&self.shared.info).stopped
    }

    /// Whether a shutdown, once the writer has stopped, has asked the maintenance thread to stop; for tests.
    #[doc(hidden)]
    pub fn maint_stop_asked(&self) -> bool {
        lock(&self.shared.maint).stop
    }

    /// Wakes `waker` at every turn the writer publishes and when it stops, until [`Watch::off_progress`] with the id
    /// returned: one thread can then wake whom a turn concerns, rather than every waiter waking on the condition
    /// variable.
    pub fn on_progress(&self, waker: Waker) -> u64 {
        let mut w = lock(&self.shared.progress_wakers);
        w.0 += 1;
        let id = w.0;
        w.1.insert(id, waker);
        id
    }

    /// Stops waking the waker registered as `id`.
    pub fn off_progress(&self, id: u64) {
        lock(&self.shared.progress_wakers).1.remove(&id);
    }

    /// Wakes `waker` when a published turn sealed a segment or brought a fault, and when the writer stops, until
    /// [`Watch::off_change`]: a thread with nothing to do per commit sleeps through the turns between.
    pub fn on_change(&self, waker: Waker) -> u64 {
        let mut w = lock(&self.shared.change_wakers);
        w.0 += 1;
        let id = w.0;
        w.1.insert(id, waker);
        id
    }

    /// Stops waking the waker registered as `id` with [`Watch::on_change`].
    pub fn off_change(&self, id: u64) {
        lock(&self.shared.change_wakers).1.remove(&id);
    }

    /// The wakes issued since the log started.
    #[doc(hidden)]
    pub fn wakes(&self) -> Wakes {
        self.shared.wakes.get()
    }

    /// As [`Log::stats`](super::Log::stats).
    pub fn stats(&self) -> LogStats {
        lock(&self.shared.info).stats.clone()
    }

    /// The durable position, without copying the rest of the statistics.
    pub fn durable(&self) -> super::super::Position {
        lock(&self.shared.info).stats.durable
    }

    /// The last synced mark, without copying the rest of the statistics.
    pub fn mark_synced(&self) -> super::super::Position {
        lock(&self.shared.info).stats.mark_synced
    }

    /// As [`Log::reasons`](super::Log::reasons).
    pub fn reasons(&self) -> Vec<Reason> {
        lock(&self.shared.info).reasons.clone()
    }

    /// As [`Log::ingest_waited`](super::Log::ingest_waited).
    pub fn ingest_waited(&self) -> Option<Duration> {
        let since = lock(&self.shared.info).waiting_since?;
        Some(self.shared.clock.monotonic().saturating_sub(since))
    }

    /// As [`Log::fault`](super::Log::fault).
    pub fn fault(&self) -> Option<Fault> {
        lock(&self.shared.info).fault.clone()
    }

    /// As [`Log::queue_depth`](super::Log::queue_depth).
    pub fn queue_depth(&self) -> usize {
        lock(&self.shared.front).queue.depth()
    }

    /// Asks the writer to sync the mark now rather than at its timer, and waits until the mark on stable storage
    /// names at least the durable position at the call (`spec.md` §3 Durable mark: a file that would name a
    /// position above the last synced mark waits for the next mark sync or forces one). Returns the last synced
    /// position, or the fault if the store is or becomes read-only; after a shutdown, the last synced position.
    pub fn sync_mark(&self) -> Result<super::super::Position, Fault> {
        let target = lock(&self.shared.info).stats.durable;
        {
            let mut f = lock(&self.shared.front);
            f.mark_sync = true;
            f.wake = true;
        }
        self.shared.notify_writer();
        let i = lock(&self.shared.info);
        let i = self.shared.wait_info_while(i, None, |i| {
            i.fault.is_none() && !i.stopped && i.stats.mark_synced < target
        });
        match &i.fault {
            Some(f) => Err(f.clone()),
            None => Ok(i.stats.mark_synced),
        }
    }
}
