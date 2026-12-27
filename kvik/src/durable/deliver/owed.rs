//! Timer runs owed by emits (`spec.md` §4 Timers; Q-13317). An emit runs the timers due before it is decided, as the
//! model backend does (Q-1119); it notes the run here and returns, and whoever takes the batches next makes the run
//! where the emit would have: after the last batch durable at the emit, before the first one above it.

use std::collections::VecDeque;

use super::{Ctx, Deliverer, Stamp};
use kvik_log::writer::Position as LogPos;

/// Runs kept at most. At the bound one that sorts last replaces the last, by which a timer due earlier is due too; any
/// other is dropped.
const OWED: usize = 1_024;

/// A run of the timers at an instant, once every batch up to a position is taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Tick {
    upto: LogPos,
    at: Stamp,
}

/// The runs owed, by position, those at one position in the order they were noted.
#[derive(Debug, Default)]
pub(super) struct Owed(VecDeque<Tick>);

impl Owed {
    /// Notes a run. `at` is read before `upto`, so that every batch above `upto` is acknowledged after it.
    pub(super) fn note(&mut self, upto: LogPos, at: Stamp) {
        let t = Tick { upto, at };
        let i = self.0.partition_point(|o| o.upto <= upto);
        if i.checked_sub(1).is_some_and(|i| self.0[i] == t) {
            return;
        }
        if self.0.len() < OWED {
            self.0.insert(i, t);
        } else if let Some(last) = self.0.back_mut()
            && i == OWED
        {
            *last = t;
        }
    }

    pub(super) fn append(&mut self, other: Owed) {
        for t in other.0 {
            self.note(t.upto, t.at);
        }
    }

    /// The next run whose position `due` accepts.
    fn next(&mut self, due: impl Fn(LogPos) -> bool) -> Option<Stamp> {
        self.0.pop_front_if(|t| due(t.upto)).map(|t| t.at)
    }
}

impl Deliverer {
    /// Makes the runs owed at the positions `due` accepts, at the last position taken.
    pub(super) fn run_owed(&mut self, ctx: &Ctx<'_>, due: impl Fn(LogPos) -> bool) {
        while let Some(at) = self.owed.next(&due) {
            // Instants never go back, neither behind a batch nor behind a run made since the emit.
            let at = at.max(self.stamped).max(self.ticked_at);
            self.tick(&Ctx {
                now: at.now,
                wall: at.wall,
                mono: at.mono,
                ..*ctx
            });
        }
    }
}

#[cfg(test)]
mod tests;
