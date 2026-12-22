//! The position rule of the series directory (`format.md` A.18 Cadence, Q-12706): the log a start replays above its
//! seed stays bounded whether or not a segment seals.

use std::time::Duration;

use super::{Directories, Family, Position, RETRY, Work};
use crate::directory::cadence::series_positions;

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
        let bound = series_positions(self.start.series_positions, self.series_entries);
        Some(covered.saturating_add(bound))
    }

    /// Writes the series directory the position rule asks for, once the hook has reached the position it is due at;
    /// the wait until it asks again while it still does.
    pub(super) fn write_tail(
        &mut self,
        synced: Position,
        now: Duration,
        wall: i64,
    ) -> Option<Duration> {
        let due = |d: &Self| d.series_due_at().filter(|at| synced.sequence >= *at);
        let least = Position {
            generation: self.start.generation,
            sequence: due(self)?,
        };
        if !self.backing_off(Work::Tail, now) {
            self.write_series_from(least, synced, now, wall);
        }
        due(self)?;
        let waits = [Work::Series, Work::Tail].map(|w| self.retry_in(w, now));
        Some(waits.into_iter().flatten().max().unwrap_or(RETRY))
    }
}
