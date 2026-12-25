//! Self-repair's step on the maintenance thread (Q-12045): closes the losses restored from their copies and those whose
//! re-send stage ended, without a call of the store. It holds no writer, only [`Reports`], and never waits for the manifest: the chunk job of the same
//! thread may hold it between two steps.

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use kvik_log::writer::share::{Background, Next};

use crate::Position;
use crate::durable::lock;
use crate::durable::loss::{Reports, StepError};
use crate::durable::manifest::Busy;
use crate::durable::scrub::SlotSource;

/// The wait after a step that closed nothing, doubling to [`WAIT_MAX`] (Q-12752).
pub(crate) const WAIT: Duration = Duration::from_secs(60);
/// See [`WAIT`].
pub(crate) const WAIT_MAX: Duration = Duration::from_secs(3_600);

/// The writer's parts, set at the end of its open.
pub(crate) type ReportsCell = Arc<OnceLock<Arc<Reports>>>;

#[cfg(test)]
thread_local! {
    /// Set by a test that wants the turn: a store opened on this thread has none otherwise, so that a test's own
    /// steps find every loss (Q-12045).
    pub(crate) static REPAIR_TURN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a store opened on this thread gets the turn.
pub(crate) fn runs() -> bool {
    #[cfg(test)]
    return REPAIR_TURN.get();
    #[cfg(not(test))]
    true
}

/// Losses past their wait that a step left open: guarded by a copy, or served by compacted files.
#[derive(Debug)]
struct BackOff {
    due: BTreeSet<Position>,
    wait: Duration,
    /// Monotonic nanoseconds.
    at: u64,
}

/// The turn: see the module documentation.
pub(crate) struct Turn {
    slot: SlotSource,
    reports: ReportsCell,
    /// The due identities [`Background::next`] found last.
    due: BTreeSet<Position>,
    back_off: Option<BackOff>,
    /// The manifest was held at the last step: tried again at the next poll.
    busy: bool,
}

impl Turn {
    pub(crate) fn new(slot: SlotSource, reports: ReportsCell) -> Self {
        Self {
            slot,
            reports,
            due: BTreeSet::new(),
            back_off: None,
            busy: false,
        }
    }

    /// Whether the last step met the manifest held; the next turn is then not put off for it.
    #[cfg(test)]
    pub(crate) fn take_busy(&mut self) -> bool {
        std::mem::take(&mut self.busy)
    }

    /// The identities a step may close now, from the records and `repair_done`'s notes only.
    fn look(&self) -> BTreeSet<Position> {
        let Some(r) = self.reports.get() else {
            return BTreeSet::new();
        };
        if r.stopped() {
            return BTreeSet::new();
        }
        let now = r.env.clock.wall().0;
        lock(&r.acks).due(&r.repair, now, |id| r.driver.noted(id))
    }

    fn mono(&self) -> u64 {
        self.reports.get().map_or(0, |r| r.env.clock.monotonic().0)
    }

    fn put_off(&mut self) {
        let wait = self
            .back_off
            .take()
            .map_or(WAIT, |b| (b.wait * 2).min(WAIT_MAX));
        self.back_off = Some(BackOff {
            due: std::mem::take(&mut self.due),
            wait,
            at: self.mono().saturating_add(wait.as_nanos() as u64),
        });
    }
}

impl Background for Turn {
    fn next(&mut self) -> Next {
        if std::mem::take(&mut self.busy) {
            return Next::Idle;
        }
        self.due = self.look();
        if self.back_off.as_ref().is_some_and(|b| b.due != self.due) {
            self.back_off = None;
        }
        let waits = |b: &BackOff| self.mono() < b.at;
        if self.due.is_empty() || self.back_off.as_ref().is_some_and(waits) {
            return Next::Idle;
        }
        Next::Device(0)
    }

    /// May read more than one block: it catches the loss watch up over the log when nothing else has (Q-12751).
    fn step(&mut self) {
        let (Some(reports), Some(slot)) = (self.reports.get().cloned(), self.slot.0.get()) else {
            return;
        };
        #[cfg(test)]
        crate::durable::pause::at(&reports.dir, crate::durable::pause::Point::RepairTurn);
        match reports.close_step(|| slot.drive()) {
            Ok(n) if n > 0 => self.back_off = None,
            Err(StepError::Busy(Busy::Driven)) => self.busy = true,
            Err(StepError::Busy(Busy::Closed)) => {}
            Ok(_) | Err(StepError::Refused(_)) => self.put_off(),
        }
    }
}
