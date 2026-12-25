//! The series directory after a loss recorded while the store runs (`format.md` A.18 Cadence, Voided series
//! directories, Q-13718): one judged without the lost file is due at once, at the last one's `through` too.

use std::time::Duration;

use super::{Directories, Family, Position, RETRY, Work};
use crate::directory;

/// What the last [`super::SealHook::series_judged`] still asks for.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Judged {
    /// The directories on disk may be marked void: none is written before they are removed.
    unchecked: bool,
    /// No directory was written since.
    due: bool,
}

impl Judged {
    pub(super) fn unchecked(self) -> bool {
        self.unchecked
    }

    pub(super) fn due(self) -> bool {
        self.due
    }

    pub(super) fn written(&mut self) {
        self.due = false;
    }
}

impl Directories {
    pub(super) fn take_judged(&mut self) {
        if self.call(|h| Some(h.series_judged())) == Some(true) {
            self.judged = Judged {
                unchecked: true,
                due: true,
            };
        }
    }

    /// Writes the series directory a judged loss asks for; the wait until it is tried again if it is still owed.
    pub(super) fn write_judged(
        &mut self,
        synced: Position,
        now: Duration,
        wall: i64,
    ) -> Option<Duration> {
        if !(self.judged.unchecked || self.judged.due) || !self.series_read() {
            return None;
        }
        if self.judged.unchecked {
            // Its entries are from before the loss, and a loss under positions already lost leaves its count valid.
            self.kept = None;
            if directory::series_voided(&*self.fs, &self.dir)
                && directory::void_series(&*self.fs, &self.dir).is_err()
            {
                return Some(RETRY);
            }
            self.judged.unchecked = false;
            self.backoff.remove(&Work::Series);
            self.backoff.remove(&Work::Tail);
        }
        // A hook that voids the directories gives no more entries in this run.
        if self.refused.contains(&Family::Series)
            || self.call(|h| Some(h.series_void())) == Some(true)
        {
            self.judged.due = false;
            return None;
        }
        self.write_series(synced, now, wall);
        self.judged
            .due
            .then(|| self.retry_in(Work::Series, now).unwrap_or(RETRY))
    }
}
