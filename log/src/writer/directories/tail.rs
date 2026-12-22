//! The position rule of the series directory (`format.md` A.18 Cadence, Q-12706): the log a start replays above its
//! seed stays bounded whether or not a segment seals.

use std::time::Duration;

use super::{Directories, Family, Position, RETRY, Work};

impl Directories {
    /// The sequence at which the position rule next asks for a series directory; `None` while none is written.
    pub fn series_due_at(&self) -> Option<u64> {
        if self.opts.hook.is_none() || self.refused.contains(&Family::Series) || !self.series_read()
        {
            return None;
        }
        let covered = self
            .series_through
            .filter(|t| t.generation == self.start.generation)
            .map_or(0, |t| t.sequence);
        Some(covered.saturating_add(self.start.series_positions))
    }

    pub(super) fn tail_due(&self, synced: Position) -> bool {
        self.series_due_at().is_some_and(|at| synced.sequence >= at)
    }

    /// Writes the series directory the position rule asks for; the wait until it asks again while it still does. A
    /// hook further behind the mark than the bound is asked at most once every [`RETRY`].
    pub(super) fn write_tail(
        &mut self,
        synced: Position,
        now: Duration,
        wall: i64,
    ) -> Option<Duration> {
        if !self.tail_due(synced) {
            return None;
        }
        let since = self.series_at.map(|t| now.saturating_sub(t));
        if since.is_none_or(|d| d >= RETRY) {
            self.write_series(synced, now, wall);
        }
        self.tail_due(synced).then(|| {
            self.retry_in(Work::Series, now)
                .map_or(RETRY, |d| d.max(RETRY))
        })
    }
}
