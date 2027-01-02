//! The series directory's writes and removals (`format.md` A.18 Series directory, Cadence).

use std::time::Duration;

use super::{Directories, Family, Position, Work, lost_below};
use crate::directory::{self, series::SeriesDirectory};

impl Directories {
    /// Removes the series directories once the hook voids them (Q-952); `false` while a removal failed.
    pub(super) fn remove_void_series(&mut self) -> bool {
        if !self.series_removed && self.call(|h| Some(h.series_void())) == Some(true) {
            self.series_removed = directory::void_series(&*self.fs, &self.dir).is_ok();
            return self.series_removed;
        }
        true
    }

    pub(super) fn write_series(&mut self, synced: Position, now: Duration, wall: i64) -> bool {
        self.write_series_from(Position::default(), synced, now, wall)
    }

    /// Writes nothing while the hook stands short of `least`.
    pub(super) fn write_series_from(
        &mut self,
        least: Position,
        synced: Position,
        now: Duration,
        wall: i64,
    ) -> bool {
        if self.judged.unchecked() || self.backing_off(Work::Series, now) {
            return false;
        }
        let Some(s) = self.call(|h| h.series(synced, wall)) else {
            self.back_off(Work::Series, now);
            return false;
        };
        if s.through > synced || s.through.sequence == 0 {
            self.back_off(Work::Series, now);
            return false;
        }
        if s.through < least {
            self.back_off(Work::Tail, now);
            return false;
        }
        let again = self.kept.is_some() || self.judged.due();
        if self
            .series_through
            .is_some_and(|t| s.through < t || (s.through == t && !again))
        {
            // No progress: the hook is behind the seals; tried again after a wait.
            self.back_off(Work::Series, now);
            return false;
        }
        let d = SeriesDirectory {
            through: s.through,
            lost: lost_below(s.lost.as_deref().unwrap_or(&self.start_lost), s.through),
            stamp: self.start.stamp,
            judged_at: s.judged_at,
            complete: true,
            entries: s.entries,
        };
        let (store_id, entries) = (self.store_id, d.entries.len() as u64);
        if !self.write(
            Family::Series,
            |f| d.encode(f, store_id).unwrap_or_default(),
            now,
            wall,
        ) {
            return false;
        }
        self.series_through = Some(s.through);
        self.series_entries = entries;
        self.backoff.remove(&Work::Tail);
        self.kept = None;
        self.judged.written();
        self.series_at = Some(now);
        self.uncovered.covered(s.through);
        self.series_short = self.uncovered.oldest().is_some_and(|o| o <= synced);
        self.uncovered.newest().is_none_or(|n| n <= s.through)
    }
}
