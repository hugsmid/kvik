//! The age of a consumer's cursor (`docs/api.md` `ConsumerStats`): the time since the commit of the first batch above
//! it, or no answer, never the time of a later batch (Q-13033, Q-13233, Q-13679).

use super::*;

/// Positions read either side of a cursor below a seed: the most entries one call may commit (`spec.md` §3 Write).
const AROUND: u64 = kvik_log::writer::MAX_CALL_ENTRIES as u64;

impl Deliverer {
    /// See the module documentation. Zero while no batch, taken or acknowledged, lies above the cursor.
    pub(super) fn cursor_age(&self, rt: &Rt, ctx: &Ctx<'_>) -> Option<Duration> {
        if rt.dormant {
            return None;
        }
        let committed = if rt.cursor >= self.head {
            // Not taken yet, so the index lacks it: its acknowledgement stands for its commit.
            let Some((_, untaken)) = self.stamps.range(next(self.head)..).next() else {
                return Some(Duration::ZERO);
            };
            untaken.now
        } else {
            match self.seeded {
                Some(through) if rt.cursor < through => {
                    self.committed_below_seed(rt, through, ctx)?
                }
                _ => self.index.commit_time_after(rt.cursor)?,
            }
        };
        // A clock behind the commit clock gives zero.
        let age = ctx.now.saturating_sub(committed);
        Some(Duration::from_nanos(u64::try_from(age).unwrap_or(0)))
    }

    /// The commit time of the first batch above a cursor below a seeded start's seed, read from the log once for each
    /// value of the cursor.
    fn committed_below_seed(&self, rt: &Rt, through: LogPos, ctx: &Ctx<'_>) -> Option<i64> {
        if let Some((p, t)) = rt.age_read.get()
            && p == rt.cursor
        {
            return t;
        }
        let t = self.read_commit_time(rt.cursor, through, ctx);
        rt.age_read.set(Some((rt.cursor, t)));
        t
    }

    fn read_commit_time(&self, p: LogPos, through: LogPos, ctx: &Ctx<'_>) -> Option<i64> {
        self.slow.set(self.slow.get() + 1);
        let to = through.min(LogPos {
            generation: p.generation,
            sequence: p.sequence.saturating_add(AROUND),
        });
        // Its last position, and its time where it follows the cursor directly.
        let mut found: Option<(LogPos, Option<i64>)> = None;
        let span = AROUND.saturating_add(to.sequence.saturating_sub(p.sequence));
        seeded::read_window((ctx.dir, ctx.env), to, span, |events| {
            for e in events {
                match e {
                    ReadEvent::Batch(b) if found.is_none() && b.last > p => {
                        found = Some((b.last, (b.first <= next(p)).then_some(b.commit_time)));
                    }
                    ReadEvent::Void { above, .. } => found = found.filter(|(l, _)| l <= above),
                    _ => {}
                }
            }
        })?;
        found?.1
    }
}

#[cfg(test)]
mod tests;
