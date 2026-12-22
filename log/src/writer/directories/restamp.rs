//! The kept series directory copied under the mark's new reset stamp (`format.md` A.18 Cadence, Q-12707): a reader
//! takes only a directory of the mark's stamp, and would read the whole log until the next one is written.

use std::time::Duration;

use super::{Directories, Family, RETRY, Work};

impl Directories {
    /// [`Directories::copy_kept`] before the thread runs, so that no reader the store gives out is ahead of it: only
    /// after a reset, as finding the kept directory costs the reads of the start's first step. What fails is tried
    /// again on the thread.
    pub(in crate::writer) fn copy_at_open(&mut self, now: Duration) {
        if self.start.reset_after.is_some() && self.opts.hook.is_some() && self.begun() {
            self.copy_kept(now);
        }
    }

    /// Copies the kept series directory under this start's stamp, once; the wait until it is tried again if that
    /// failed. The hook is asked for no entries, since a reset at or above `through` changes none of them.
    pub(super) fn copy_kept(&mut self, now: Duration) -> Option<Duration> {
        self.kept.as_ref()?;
        // Q-952: a void directory is not brought back under a stamp that readers take; without a hook none is written.
        // Neither changes back in a run of the store; a hook that panicked has said nothing.
        let never = self.series_removed || self.opts.hook.is_none();
        if never || self.call(|h| Some(h.series_void()))? {
            self.kept = None;
            return None;
        }
        let (written_at, mut d) = self.kept.take()?;
        d.stamp = self.start.stamp;
        let store_id = self.store_id;
        // The write time stays the kept one's: the candidates are judged at it (A.18), and a fact that has fallen
        // due since is one the entries do not hold.
        let copied = self.write(
            Family::Series,
            |f| d.encode(f, store_id).unwrap_or_default(),
            now,
            written_at,
        );
        if copied {
            return None;
        }
        self.kept = Some((written_at, d));
        Some(self.retry_in(Work::Series, now).unwrap_or(RETRY))
    }
}
