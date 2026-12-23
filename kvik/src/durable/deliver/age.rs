//! The age of a consumer's cursor (`docs/api.md` `ConsumerStats`): now less the commit time of the batch at it, or no
//! answer, never the time of a later batch (Q-13233).

use super::*;

/// Positions read either side of a cursor below a seed: the most entries one call may commit (`spec.md` §3 Write).
const AROUND: u64 = kvik_log::writer::MAX_CALL_ENTRIES as u64;

impl Deliverer {
    /// See the module documentation. Zero while no batch, taken or acknowledged, lies above the cursor.
    pub(super) fn cursor_age(&self, rt: &Rt, ctx: &Ctx<'_>) -> Option<Duration> {
        if rt.dormant {
            return None;
        }
        let untaken = self.stamps.range(next(self.head)..).next().is_some();
        if rt.cursor >= self.head && !untaken {
            return Some(Duration::ZERO);
        }
        let committed = match self.seeded {
            Some(through) if rt.cursor <= through => self.committed_below_seed(rt, through, ctx),
            _ => self.index.commit_time_at(rt.cursor),
        }?;
        // A clock behind the commit clock gives zero.
        let age = ctx.now.saturating_sub(committed);
        Some(Duration::from_nanos(u64::try_from(age).unwrap_or(0)))
    }

    /// The commit time of the batch that holds a cursor at or below a seeded start's seed, read from the log once for
    /// each value of the cursor.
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
        if p == LogPos::default() {
            return None;
        }
        self.slow.set(self.slow.get() + 1);
        let to = through.min(LogPos {
            generation: p.generation,
            sequence: p.sequence.saturating_add(AROUND),
        });
        let mut found = None;
        let span = AROUND.saturating_add(to.sequence.saturating_sub(p.sequence));
        seeded::read_window((ctx.dir, ctx.env), to, span, |events| {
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
