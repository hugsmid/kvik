//! The age of a consumer's cursor (`docs/api.md` `ConsumerStats`): the time since the commit of the first batch the
//! consumer has not confirmed, or no answer, never the time of a later batch (Q-13033, Q-13233, Q-13679).

use super::gate_history::log_pos;
use super::*;
use crate::consume::DeliveryId;

/// Positions read either side of a cursor below a seed: the most entries one call may commit (`spec.md` §3 Write).
const AROUND: u64 = kvik_log::writer::MAX_CALL_ENTRIES as u64;

impl Deliverer {
    /// See the module documentation. Zero with nothing unconfirmed and no batch acknowledged and not yet taken.
    pub(super) fn cursor_age(&self, rt: &Rt, ctx: &Ctx<'_>) -> Option<Duration> {
        if rt.dormant {
            return None;
        }
        // Every batch taken after the cursor and up to here held nothing for the consumer.
        let from = unconfirmed_after(rt).unwrap_or(self.head);
        let committed = if from >= self.head {
            // Not taken yet, so the index lacks it: its acknowledgement stands for its commit.
            let Some((_, untaken)) = self.stamps.range(next(self.head)..).next() else {
                return Some(Duration::ZERO);
            };
            untaken.now
        } else {
            match self.seeded {
                Some(through) if from < through => {
                    self.committed_below_seed(rt, from, through, ctx)?
                }
                _ => self.index.commit_time_after(from)?,
            }
        };
        // A clock behind the commit clock gives zero.
        let age = ctx.now.saturating_sub(committed);
        Some(Duration::from_nanos(u64::try_from(age).unwrap_or(0)))
    }

    /// The commit time of the first batch above `from`, below a seeded start's seed, read from the log once for each
    /// value of `from`.
    fn committed_below_seed(
        &self,
        rt: &Rt,
        from: LogPos,
        through: LogPos,
        ctx: &Ctx<'_>,
    ) -> Option<i64> {
        if let Some((p, t)) = rt.age_read.get()
            && p == from
        {
            return t;
        }
        let t = self.read_commit_time(from, through, ctx);
        rt.age_read.set(Some((from, t)));
        t
    }

    fn read_commit_time(&self, p: LogPos, through: LogPos, ctx: &Ctx<'_>) -> Option<i64> {
        self.slow.set(self.slow.get() + 1);
        let to = through.min(LogPos {
            generation: p.generation,
            sequence: p.sequence.saturating_add(AROUND),
        });
        let mut found = None;
        let span = AROUND.saturating_add(to.sequence.saturating_sub(p.sequence));
        seeded::read_window((ctx.dir, ctx.env), to, span, |events| {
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
