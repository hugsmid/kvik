//! When a checkpoint is due by the positions or the sealed segments above K, how far behind a start keeps its tree, and
//! whether a checkpoint's writes fit on the disk (design 7.1b A2.3 (e), (f), A1.9).

use std::time::Duration;

use kvik_log::reader::ReaderError;
use kvik_log::writer::Position as LogPos;

use super::super::read::{SEGMENTS_MAX, past_stretch};
use super::{Job, RETRY, State};
use crate::durable::lock;

/// A start keeps a root at most this many times the stretch behind the mark (A1.3 change 3).
pub(crate) const SCAN_STRETCHES: u64 = 64;
/// The sealed segments above K that make a checkpoint due: half of what a reader's stretch may hold.
pub(crate) const SEGMENTS_DUE: usize = (SEGMENTS_MAX / 2) as usize;
/// The bytes a planned quarter-hour is estimated to write (A1.9, measured per entry); a part's fixed overhead is not
/// counted (Q-12026, provisional).
pub(crate) const ENTRY_BYTES: u64 = 88;

impl Job {
    /// `SCAN_MAX`: past it a start discards the tree rather than scan the log above K.
    pub(super) fn scan_max(&self) -> u64 {
        self.stretch_max.saturating_mul(SCAN_STRETCHES)
    }

    /// Takes in the end of a segment just sealed.
    pub(crate) fn sealed(&self, last: LogPos) {
        let mut seals = lock(&self.seals);
        seals.insert(last);
        if seals.len() > SEGMENTS_DUE {
            seals.pop_first();
        }
    }

    /// Whether [`SEGMENTS_DUE`] segments sealed by this process end above `k`.
    fn sealed_far(&self, k: LogPos) -> bool {
        let seals = lock(&self.seals);
        seals.len() >= SEGMENTS_DUE
            && seals
                .first()
                .is_some_and(|&s| s.generation == k.generation && s > k)
    }

    /// Brings the due time forward to the soonest allowed once more than half the stretch, in positions, or
    /// [`SEGMENTS_DUE`] sealed segments lie above K.
    pub(super) fn due_by_stretch(&self, st: &mut State, synced: LogPos, now: Duration) {
        // A failed checkpoint keeps its `RETRY` delay.
        if st.failed.is_some() {
            return;
        }
        let Some(files) = st.files.as_ref() else {
            return;
        };
        let k = files.root().checkpoint;
        if !past_stretch(synced, k, self.stretch_max / 2) && !self.sealed_far(k) {
            return;
        }
        let soonest = st.last_ok.map_or(now, |t| t + RETRY).max(now);
        if st.due.is_none_or(|d| d > soonest) {
            st.due = Some(soonest);
        }
    }

    /// Arms the commit path's wake for the K just published or found at the start.
    pub(super) fn arm_wake(&self, k: LogPos) {
        self.dirty.wake_above(k, self.stretch_max / 2);
    }

    /// An error if `quarters` planned quarter-hours are estimated not to fit above the critical mark: the whole job is
    /// refused before any write and the set stays as it is.
    pub(super) fn fits(&self, quarters: usize) -> Result<(), String> {
        let need = u64::try_from(quarters)
            .unwrap_or(u64::MAX)
            .saturating_mul(ENTRY_BYTES);
        let Ok(space) = self.env.fs.space(&self.dir) else {
            return Ok(());
        };
        if space.free.saturating_sub(need) > self.disk_critical {
            Ok(())
        } else {
            Err(format!(
                "tree checkpoint: an estimated {need} B do not fit above the critical mark"
            ))
        }
    }
}

/// Whether a start scan's error means the log above K was released: the tree is discarded, never retried (A2.3 (e)).
pub(crate) fn released(e: &ReaderError) -> bool {
    matches!(e, ReaderError::Released { .. })
}

#[cfg(test)]
thread_local! {
    /// Set by tests: a start scan opened on this thread meets a released segment.
    pub(crate) static RELEASED_AT_SCAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set by tests: a start scan's next piece on this thread meets a released segment.
    pub(crate) static RELEASED_AT_PIECE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(super) fn released_at_scan<T>(opened: Result<T, ReaderError>) -> Result<T, ReaderError> {
    released_if(&RELEASED_AT_SCAN, opened)
}

#[cfg(test)]
pub(super) fn released_at_piece<T>(r: Result<T, ReaderError>) -> Result<T, ReaderError> {
    released_if(&RELEASED_AT_PIECE, r)
}

#[cfg(test)]
fn released_if<T>(
    flag: &'static std::thread::LocalKey<std::cell::Cell<bool>>,
    opened: Result<T, ReaderError>,
) -> Result<T, ReaderError> {
    if flag.get() {
        return Err(ReaderError::Released {
            file_id: 0,
            through: None,
            record: 0,
        });
    }
    opened
}
