//! The age of a consumer's cursor (`docs/api.md` `ConsumerStats`): the time since the commit of the first batch the
//! consumer has not confirmed, or no answer, never the time of a later batch (Q-13033, Q-13233, Q-13679). Worked out by
//! the call that asks, from what the deliverer's last turn left ([`super::published`]), with a read of the log where
//! the index does not reach.

use std::sync::atomic::Ordering;

use super::gate_history::log_pos;
use super::hub::{Hub, lock};
use super::*;
use crate::consume::DeliveryId;

/// Positions read either side of a cursor below a seed: the most entries one call may commit (`spec.md` §3 Write).
const AROUND: u64 = kvik_log::writer::MAX_CALL_ENTRIES as u64;

/// The commit time of the first batch a consumer has not confirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Committed {
    /// Of a consumer known and not yet started, or not in the index.
    Unknown,
    At(i64),
    /// Of the first batch above `from`, below the seed of a seeded start: the log tells.
    BelowSeed {
        from: LogPos,
        through: LogPos,
    },
    /// Every batch taken up to here is confirmed or held nothing for the consumer: a batch acknowledged and not taken
    /// is the first. With the time of the first such the deliverer knew.
    Taken {
        head: LogPos,
        untaken: Option<i64>,
    },
}

impl Committed {
    /// With the acknowledgement `noted` gives above the head, where the deliverer knew of none.
    pub(super) fn or_noted(self, noted: impl FnOnce(LogPos) -> Option<i64>) -> Self {
        match self {
            Committed::Taken {
                head,
                untaken: None,
            } => Committed::Taken {
                head,
                untaken: noted(head),
            },
            c => c,
        }
    }
}

impl Deliverer {
    pub(super) fn age_of(&self, rt: &Rt) -> Committed {
        if rt.dormant {
            return Committed::Unknown;
        }
        let head = self.head;
        let Some(from) = unconfirmed_after(rt).filter(|p| *p < head) else {
            // Not in the index: its acknowledgement stands for its commit.
            let untaken = self.stamps.range(next(head)..).next();
            return Committed::Taken {
                head,
                untaken: untaken.map(|(_, s)| s.now),
            };
        };
        match self.seeded {
            Some(through) if from < through => Committed::BelowSeed { from, through },
            _ => self
                .index
                .commit_time_after(from)
                .map_or(Committed::Unknown, Committed::At),
        }
    }
}

impl Hub {
    /// See the module documentation. Zero with nothing unconfirmed and no batch acknowledged and not yet taken.
    pub(super) fn cursor_age(&self, name: &str, of: Committed) -> Option<Duration> {
        let committed = match of {
            Committed::Unknown => None,
            Committed::At(t) => Some(t),
            Committed::BelowSeed { from, through } => {
                self.committed_below_seed(name, from, through)
            }
            Committed::Taken { untaken: None, .. } => return Some(Duration::ZERO),
            Committed::Taken { untaken, .. } => untaken,
        }?;
        // A clock behind the commit clock gives zero.
        let age = self.clocks().now().saturating_sub(committed);
        Some(Duration::from_nanos(u64::try_from(age).unwrap_or(0)))
    }

    /// The commit time of the first batch above `from`, below a seeded start's seed, read from the log once for each
    /// value of `from`, with no lock held.
    fn committed_below_seed(&self, name: &str, from: LogPos, through: LogPos) -> Option<i64> {
        if let Some((p, t)) = lock(&self.age_reads).get(name)
            && *p == from
        {
            return *t;
        }
        let t = self.read_commit_time(from, through);
        lock(&self.age_reads).insert(name.to_owned(), (from, t));
        t
    }

    fn read_commit_time(&self, p: LogPos, through: LogPos) -> Option<i64> {
        self.age_slow.fetch_add(1, Ordering::Relaxed);
        let to = through.min(LogPos {
            generation: p.generation,
            sequence: p.sequence.saturating_add(AROUND),
        });
        let mut found = None;
        let span = AROUND.saturating_add(to.sequence.saturating_sub(p.sequence));
        seeded::read_window((self.dir(), self.env()), to, span, |events| {
            found = events.iter().fold(found, |f, e| first_above(p, f, e));
        })?;
        found?.1
    }
}

/// The last position of the first batch above a position, and its commit time where it follows that position directly.
type Found = Option<(LogPos, Option<i64>)>;

/// The first batch above `p` after `e`, in log order after its voids.
fn first_above(p: LogPos, found: Found, e: &ReadEvent) -> Found {
    match e {
        ReadEvent::Batch(b) if found.is_none() && b.last > p => {
            Some((b.last, (b.first <= next(p)).then_some(b.commit_time)))
        }
        ReadEvent::Void { above, .. } => found.filter(|(l, _)| l <= above),
        _ => found,
    }
}

/// The position the first unconfirmed batch follows; `None` for a consumer that is live with nothing queued or
/// unconfirmed. What a consumer that catches up will be sent is not known, and a resync stands for every position since
/// the cursor: both count from the cursor.
fn unconfirmed_after(rt: &Rt) -> Option<LogPos> {
    if rt.behind.is_some() {
        return Some(rt.cursor);
    }
    let handed = rt.unconfirmed.first();
    let first = match handed.or(rt.parts.front().map(|(_, o)| o)) {
        Some(o) => match o.id {
            DeliveryId::Resync { .. } | DeliveryId::GenerationChanged => None,
            _ => Some(o.position),
        },
        None => match rt.queue.front()? {
            Pend::Fact { rec, .. } => Some(rec.stored.position),
            Pend::Trigger { position, .. } => Some(*position),
            Pend::Transition { t, .. } => Some(log_pos(t.id.at)),
            Pend::Resync { .. } => None,
        },
    };
    Some(first.map_or(rt.cursor, |p| rt.cursor.max(before(p))))
}

#[cfg(test)]
mod tests;
