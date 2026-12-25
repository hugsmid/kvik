//! The fold judged again when a compacted file is recorded lost while the store runs (`format.md` A.18, Q-13718): the
//! loss counts in a series directory only with entries that owe nothing to the file.

use std::collections::BTreeSet;

use kvik_log::manifest::LostRange;
use kvik_log::writer::lost_entries;

use super::state::State;
use super::{LogPos, SeriesFold, lock};

/// The series a lost file may have held facts of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LostSeries {
    /// These: its index says.
    These(BTreeSet<u32>),
    /// Any but these: the names its layout gives leave them out.
    Not(BTreeSet<u32>),
}

/// The fold gives no entries while this lives: a directory made between the loss's record and the judging would hold
/// the file's facts. Files are recorded lost one at a time, under the manifest slot.
#[derive(Debug)]
pub(crate) struct Held<'a>(&'a SeriesFold);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        lock(&self.0.fold).held = false;
    }
}

impl Held<'_> {
    /// Whether a directory made from the fold counts position `at` already: a loss that begins there leaves the count
    /// of some directories as it is, so only the void marker takes them out of use (Q-13846).
    pub(crate) fn counts(&self, at: (u32, u64)) -> bool {
        let at = log_pos_of(at);
        let counted = lost_entries(&lock(&self.0.fold).counted);
        counted.iter().any(|l| l.first <= at && at <= l.last)
    }

    /// Nothing was recorded, but the void marker may exist: the directories on disk are removed and one is written.
    pub(crate) fn unrecorded(self) {
        let fold = self.0;
        {
            let mut f = lock(&fold.fold);
            f.held = false;
            f.judged = true;
        }
        fold.wake_maint();
    }

    /// Judges `series` without the file of `record`, now recorded, then lets the fold give entries, which count it.
    pub(crate) fn judge(self, series: &LostSeries, record: &LostRange) {
        let fold = self.0;
        let synced = fold.synced.get().map(|f| f());
        {
            let mut f = lock(&fold.fold);
            f.synced = f.synced.max(synced.unwrap_or_default());
            let limit = f.synced;
            f.drain(limit);
            if f.applied < log_pos_of(record.last) {
                // Facts of the file may still come.
                f.broken = true;
                return;
            }
            let f = &mut *f;
            let judge = |id: &u32, s: &mut State| {
                let versioned = f.defined.get(id).copied().unwrap_or(false);
                s.judge_lost(f.horizon, versioned);
            };
            match series {
                LostSeries::These(ids) => {
                    for id in ids {
                        if let Some(s) = f.series.get_mut(id) {
                            judge(id, s);
                        }
                    }
                }
                LostSeries::Not(ids) => {
                    let held = f.series.iter_mut().filter(|(id, _)| !ids.contains(id));
                    held.for_each(|(id, s)| judge(id, s));
                }
            }
            f.counted.push(record.clone());
            f.held = false;
            f.judged = true;
        }
        fold.wake_maint();
    }
}

fn log_pos_of((generation, sequence): (u32, u64)) -> LogPos {
    LogPos {
        generation,
        sequence,
    }
}

impl SeriesFold {
    /// Holds the entries back until the guard is judged or dropped.
    pub(crate) fn hold(&self) -> Held<'_> {
        lock(&self.fold).held = true;
        Held(self)
    }

    fn wake_maint(&self) {
        if let Some(w) = self.wake.get() {
            w.wake();
        }
    }

    pub(super) fn take_judged(&self) -> bool {
        std::mem::take(&mut lock(&self.fold).judged)
    }
}
