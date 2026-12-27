//! How long the window of a funnel has been deferred without a break (Q-12928, Q-13583).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use super::Deliverer;
use crate::durable::tree::job::INTERVAL;
use crate::health::Reason;

/// Checkpoint intervals a deferral may last before it is a health reason: the first checkpoint after a discard ends
/// what a backfill does not, and falls up to one interval and its own work after it (Q-13583).
const INTERVALS: u32 = 2;

/// The first and the latest instant of a run of deferrals.
#[derive(Clone, Copy, Debug)]
struct Run {
    first: i64,
    latest: i64,
}

impl Run {
    /// Not up to now: nothing says that a window is still deferred until it is evaluated again.
    fn lasting(self) -> Duration {
        Duration::from_nanos(u64::try_from(self.latest - self.first).unwrap_or(0))
    }
}

/// The windows whose last evaluation was deferred, by (series, width).
#[derive(Debug, Default)]
pub(super) struct Lasting {
    /// The monotonic clock as the current call of the deliverer began.
    now: i64,
    runs: BTreeMap<(u32, i64), Run>,
}

impl Lasting {
    pub(super) fn evaluated(&mut self, key: (u32, i64), deferred: bool) {
        if !deferred {
            self.runs.remove(&key);
            return;
        }
        let now = self.now;
        self.runs
            .entry(key)
            .or_insert(Run {
                first: now,
                latest: now,
            })
            .latest = now;
    }

    pub(super) fn retain(&mut self, used: &BTreeSet<(u32, i64)>) {
        self.runs.retain(|k, _| used.contains(k));
    }

    fn reason(&self) -> Option<Reason> {
        let over = || {
            self.runs
                .iter()
                .map(|(&(_, width), r)| (r.lasting(), width))
                .filter(|(l, _)| *l > INTERVAL * INTERVALS)
        };
        let (lasting, width) = over().max()?;
        Some(Reason::WindowDeferred {
            windows: u64::try_from(over().count()).unwrap_or(u64::MAX),
            width: Duration::from_nanos(u64::try_from(width).unwrap_or(0)),
            lasting,
        })
    }
}

impl Deliverer {
    /// Sets the instant of the evaluations that follow.
    pub(super) fn at(&mut self, mono: i64) {
        self.lasting.get_mut().now = mono;
    }

    /// The health reason for the deferrals that have lasted, if any has.
    pub(crate) fn lasting_deferral(&self) -> Option<Reason> {
        self.lasting.borrow().reason()
    }
}
