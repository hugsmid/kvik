//! The age of a consumer's cursor (`docs/api.md` `ConsumerStats`): now less the commit time of the batch at it, or no
//! answer, never the time of a later batch (Q-13233). Worked out by the call that asks, from what the deliverer's last
//! turn left ([`super::published`]), with a read of the log where the index does not reach.

use std::sync::atomic::Ordering;

use super::hub::{Hub, lock};
use super::*;

/// Positions read either side of a cursor below a seed: the most entries one call may commit (`spec.md` §3 Write).
const AROUND: u64 = kvik_log::writer::MAX_CALL_ENTRIES as u64;

/// The commit time of the batch at a cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Committed {
    /// Of a consumer known and not yet started, or not in the index.
    Unknown,
    At(i64),
    /// At or below the seed of a seeded start: the log tells.
    BelowSeed(LogPos),
}

/// What a cursor's age is worked out from.
#[derive(Clone, Copy, Debug)]
pub(super) struct AgeOf {
    pub(super) cursor: LogPos,
    pub(super) committed: Committed,
    pub(super) dormant: bool,
    /// A batch above the cursor was taken.
    pub(super) passed: bool,
}

impl Deliverer {
    pub(super) fn age_of(&self, rt: &Rt) -> AgeOf {
        let committed = match self.seeded {
            Some(through) if rt.cursor <= through => Committed::BelowSeed(through),
            _ => self
                .index
                .commit_time_at(rt.cursor)
                .map_or(Committed::Unknown, Committed::At),
        };
        AgeOf {
            cursor: rt.cursor,
            committed,
            dormant: rt.dormant,
            passed: rt.cursor < self.head,
        }
    }
}

impl Hub {
    /// See the module documentation. Zero while no batch, taken or not, lies above the cursor.
    pub(super) fn cursor_age(&self, name: &str, of: AgeOf) -> Option<Duration> {
        if of.dormant {
            return None;
        }
        if !of.passed && self.watch().is_none_or(|w| w.durable() <= of.cursor) {
            return Some(Duration::ZERO);
        }
        let committed = match of.committed {
            Committed::Unknown => None,
            Committed::At(t) => Some(t),
            Committed::BelowSeed(through) => self.committed_below_seed(name, of.cursor, through),
        }?;
        // A clock behind the commit clock gives zero.
        let age = self.clocks().now().saturating_sub(committed);
        Some(Duration::from_nanos(u64::try_from(age).unwrap_or(0)))
    }

    /// The commit time of the batch that holds a cursor at or below a seeded start's seed, read from the log once for
    /// each value of the cursor, with no lock held.
    fn committed_below_seed(&self, name: &str, cursor: LogPos, through: LogPos) -> Option<i64> {
        if let Some((p, t)) = lock(&self.age_reads).get(name)
            && *p == cursor
        {
            return *t;
        }
        let t = self.read_commit_time(cursor, through);
        lock(&self.age_reads).insert(name.to_owned(), (cursor, t));
        t
    }

    fn read_commit_time(&self, p: LogPos, through: LogPos) -> Option<i64> {
        if p == LogPos::default() {
            return None;
        }
        self.age_slow.fetch_add(1, Ordering::Relaxed);
        let to = through.min(LogPos {
            generation: p.generation,
            sequence: p.sequence.saturating_add(AROUND),
        });
        let mut found = None;
        let span = AROUND.saturating_add(to.sequence.saturating_sub(p.sequence));
        seeded::read_window((self.dir(), self.env()), to, span, |events| {
            for e in events {
                match e {
                    ReadEvent::Batch(b) if b.first <= p && p <= b.last => {
                        found = Some(b.commit_time);
                    }
                    ReadEvent::Void { above, .. } if *above < p => found = None,
                    _ => {}
                }
            }
        })?;
        found
    }
}

#[cfg(test)]
mod tests;
