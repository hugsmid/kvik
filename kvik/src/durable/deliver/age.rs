//! The age of a consumer's cursor (`docs/api.md` `ConsumerStats`): the time since the commit of the first batch the
//! consumer has not confirmed, or no answer, never the time of a later batch (Q-13033, Q-13233, Q-13679). Worked out by
//! the call that asks, from what the deliverer's last turn left ([`super::published`]), with a read of the log where
//! the index holds no commit times.

use std::sync::atomic::Ordering;

use super::gate_history::log_pos;
use super::hub::{Hub, lock};
use super::*;
use crate::consume::DeliveryId;
use crate::durable::index::{Known, begins_after};

/// Positions read either side of a cursor: the most entries one call may commit (`spec.md` §3 Write).
const AROUND: u64 = kvik_log::writer::MAX_CALL_ENTRIES as u64;

/// The commit time of the first batch a consumer has not confirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Committed {
    /// Of a consumer known and not yet started, or not in the index.
    Unknown,
    At(i64),
    /// Of the first batch above `from`, up to `through` no longer held: the log tells.
    BelowHeld {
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
        match self.index.commit_time_after(from) {
            Known::Held(t) => t.map_or(Committed::Unknown, Committed::At),
            Known::Below(f) => Committed::BelowHeld {
                from,
                through: f.at,
            },
        }
    }
}

impl Hub {
    /// See the module documentation. Zero with nothing unconfirmed and no batch acknowledged and not yet taken.
    pub(super) fn cursor_age(&self, name: &str, of: Committed) -> Option<Duration> {
        let committed = match of {
            Committed::Unknown => None,
            Committed::At(t) => Some(t),
            Committed::BelowHeld { from, through } => {
                self.committed_below_held(name, from, through)
            }
            Committed::Taken { untaken: None, .. } => return Some(Duration::ZERO),
            Committed::Taken { untaken, .. } => untaken,
        }?;
        // A clock behind the commit clock gives zero.
        let age = self.clocks().now().saturating_sub(committed);
        Some(Duration::from_nanos(u64::try_from(age).unwrap_or(0)))
    }

    /// The commit time of the first batch above `from`, read from the log once for each value of `from`, with no lock
    /// held. A read that failed is made again at the next call.
    fn committed_below_held(&self, name: &str, from: LogPos, through: LogPos) -> Option<i64> {
        if let Some((p, t)) = lock(&self.age_reads).get(name)
            && *p == from
        {
            return *t;
        }
        let t = self.read_commit_time(from, through).ok()?;
        lock(&self.age_reads).insert(name.to_owned(), (from, t));
        t
    }

    /// The log's answer to [`crate::durable::index::Index::commit_time_after`], by the same rule.
    pub(super) fn read_commit_time(
        &self,
        p: LogPos,
        through: LogPos,
    ) -> Result<Option<i64>, ReaderError> {
        self.slow_reads.fetch_add(1, Ordering::Relaxed);
        let mut reader = crate::durable::start::log_reader(self.dir(), self.env())?;
        // From below `p`, so that the batch `p` lies in is met whole; from the log's start where that is released.
        reader.start_from(LogPos {
            generation: p.generation,
            sequence: p.sequence.saturating_sub(AROUND),
        })?;
        let near = LogPos {
            generation: p.generation,
            sequence: p.sequence.saturating_add(AROUND),
        };
        // The next generation's first batch may be the one that follows `p`.
        let ahead = LogPos {
            generation: p.generation.saturating_add(1),
            sequence: AROUND,
        };
        let mut first = FirstAbove::new(p);
        // At the end of a generation a void may leave the floor at `p` itself.
        let beyond = through == p || through.generation > p.generation;
        let mut upto = if beyond { near } else { near.min(through) };
        loop {
            let (u, more) = reader.refresh_upto(opening::LOAD_PART, upto)?;
            u.events.iter().for_each(|e| first.take(e));
            if more && !(upto == ahead && first.found.is_some()) {
                continue;
            }
            if first.found.is_some() || upto == ahead || !beyond {
                break;
            }
            upto = ahead;
        }
        let _ = reader.close();
        Ok(first.time())
    }
}

/// The first batch above `p`, taken from the events of a read in log order.
struct FirstAbove {
    p: LogPos,
    /// A batch ends at `p`.
    ended: bool,
    /// Its last position, and its commit time where it follows `p` directly.
    found: Option<(LogPos, Option<i64>)>,
}

impl FirstAbove {
    fn new(p: LogPos) -> Self {
        FirstAbove {
            p,
            ended: false,
            found: None,
        }
    }

    fn take(&mut self, e: &ReadEvent) {
        match e {
            ReadEvent::Batch(b) if b.last == self.p => self.ended = true,
            ReadEvent::Batch(b) if self.found.is_none() && b.last > self.p => {
                let follows =
                    b.first <= next(self.p) || (self.ended && begins_after(self.p, b.first));
                self.found = Some((b.last, follows.then_some(b.commit_time)));
            }
            ReadEvent::Void { above, .. } => {
                self.found = self.found.filter(|(l, _)| l <= above);
                self.ended &= self.p <= *above;
            }
            _ => {}
        }
    }

    fn time(&self) -> Option<i64> {
        self.found?.1
    }
}

/// The position the first unconfirmed batch follows; `None` for a consumer that is live with nothing queued or
/// unconfirmed. What a consumer that catches up will be sent is not known, and a resync stands for every position since
/// the cursor: both count from the cursor.
pub(super) fn unconfirmed_after(rt: &Rt) -> Option<LogPos> {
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
