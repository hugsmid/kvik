//! The wakes the writer's threads issue, counted by condition: a condition is notified only while a thread waits on
//! it, so a commit with no one else waiting wakes no one else (Q-3240).

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

use super::super::{Ack, CommitError};
use super::lock;

/// Wakes issued since the log started, by what was woken.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Wakes {
    /// `kvik-writer`, for queued calls, a mark sync or a stop.
    pub writer: u64,
    /// Callers waiting for room in the ingest queue.
    pub room: u64,
    /// `kvik-maint`.
    pub maint: u64,
    /// Progress waiters and wakers ([`super::Watch`]).
    pub progress: u64,
    /// Callers waiting for their own acknowledgement, blocked or as a waker.
    pub ack: u64,
    /// Change wakers, at a seal, a fault or the writer's stop ([`super::Watch::on_change`]).
    pub changed: u64,
}

#[derive(Debug, Default)]
pub(super) struct WakeCounters {
    writer: AtomicU64,
    room: AtomicU64,
    maint: AtomicU64,
    progress: AtomicU64,
    ack: AtomicU64,
    changed: AtomicU64,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Woken {
    Writer,
    Room,
    Maint,
    Progress,
    Ack,
    Changed,
}

impl WakeCounters {
    pub(super) fn count(&self, w: Woken) {
        let c = match w {
            Woken::Writer => &self.writer,
            Woken::Room => &self.room,
            Woken::Maint => &self.maint,
            Woken::Progress => &self.progress,
            Woken::Ack => &self.ack,
            Woken::Changed => &self.changed,
        };
        c.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn get(&self) -> Wakes {
        Wakes {
            writer: self.writer.load(Ordering::Relaxed),
            room: self.room.load(Ordering::Relaxed),
            maint: self.maint.load(Ordering::Relaxed),
            progress: self.progress.load(Ordering::Relaxed),
            ack: self.ack.load(Ordering::Relaxed),
            changed: self.changed.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Default)]
struct SlotState {
    result: Option<Result<Ack, CommitError>>,
    /// Set with the result and never cleared, so taking the result does not hide it.
    completed: bool,
    waker: Option<Waker>,
    /// A thread waits in [`Pending::wait`].
    blocked: bool,
}

#[derive(Debug, Default)]
pub(super) struct Slot {
    state: Mutex<SlotState>,
    cv: Condvar,
}

impl Slot {
    pub(super) fn complete(&self, r: Result<Ack, CommitError>, counts: &WakeCounters) {
        let (waker, blocked) = {
            let mut s = lock(&self.state);
            s.result = Some(r);
            s.completed = true;
            (s.waker.take(), s.blocked)
        };
        if blocked {
            counts.count(Woken::Ack);
            self.cv.notify_all();
        }
        // Woken outside the slot's lock, so that the waker may poll the call at once.
        if let Some(w) = waker {
            counts.count(Woken::Ack);
            w.wake();
        }
    }
}

/// A queued call, for [`super::Log::drive`].
#[derive(Clone, Debug)]
pub struct CallHandle(pub(super) Arc<Slot>);

impl CallHandle {
    pub(super) fn completed(&self) -> bool {
        lock(&self.0.state).completed
    }
}

/// A queued call's acknowledgement, completed by the writer thread after the covering sync (and mark sync where
/// required). Await it, or block on [`Pending::wait`]. Dropping it cancels nothing.
#[derive(Debug)]
pub struct Pending {
    pub(super) slot: Arc<Slot>,
}

impl Pending {
    /// A handle on the call for [`super::Log::drive`], which the acknowledgement may outlive.
    pub fn handle(&self) -> CallHandle {
        CallHandle(self.slot.clone())
    }

    /// Blocks until the call is acknowledged or fails.
    pub fn wait(self) -> Result<Ack, CommitError> {
        let mut s = lock(&self.slot.state);
        loop {
            if let Some(r) = s.result.take() {
                return r;
            }
            s.blocked = true;
            s = self.slot.cv.wait(s).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Future for Pending {
    type Output = Result<Ack, CommitError>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut s = lock(&self.slot.state);
        match s.result.take() {
            Some(r) => Poll::Ready(r),
            None => {
                s.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}
