//! The fold judged again when a compacted file is recorded lost while the store runs (`format.md` A.18, Q-13718): the
//! loss counts in a series directory only with entries that owe nothing to the file.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::MutexGuard;

use kvik_log::manifest::LostRange;
use kvik_log::writer::lost_entries;

use super::state::{State, Times};
use super::{LogPos, SeriesFold, lock};

pub(crate) mod left;

/// The series a lost file may have held facts of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LostSeries {
    /// These: its index says.
    These(BTreeSet<u32>),
    /// Any but these: the names its layout gives leave them out.
    Not(BTreeSet<u32>),
}

/// The fold gives no entries while this lives: a directory made between the loss's record and the judging would hold
/// the file's facts. One at a time, under [`SeriesFold::losing`].
#[derive(Debug)]
pub(crate) struct Held<'a>(&'a SeriesFold);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        lock(&self.0.fold).held = false;
    }
}

impl<'a> Held<'a> {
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

    /// Judges `series` without the file of `record`, now recorded. The fold stays held until what is returned goes.
    pub(crate) fn judge(self, series: &LostSeries, record: &LostRange) -> Judged<'a> {
        let fold = self.0;
        let synced = fold.synced.get().map(|f| f());
        let mut guard = lock(&fold.fold);
        let f = &mut *guard;
        f.synced = f.synced.max(synced.unwrap_or_default());
        let limit = f.synced;
        f.drain(limit);
        let mut out = Judged {
            held: self,
            bounds: BTreeMap::new(),
            through: f.applied,
        };
        if f.applied < log_pos_of(record.last) {
            // Facts of the file may still come.
            f.broken = true;
            drop(guard);
            return out;
        }
        let bounds = &mut out.bounds;
        let mut judge = |id: &u32, s: &mut State| {
            #[cfg(test)]
            JUDGED.set(JUDGED.get() + 1);
            let versioned = f.defined.get(id).copied().unwrap_or(false);
            s.judge_lost(f.horizon, versioned);
            bounds.insert(*id, s.take_times());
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
        drop(guard);
        out
    }
}

#[cfg(test)]
thread_local! {
    /// States judged without a lost file on this thread.
    pub(crate) static JUDGED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The fold judged without a lost file, still held: its drop gives each series judged the times found, or the bounds it
/// had, and lets the fold give entries, which count the loss (Q-13850).
#[derive(Debug)]
pub(crate) struct Judged<'a> {
    held: Held<'a>,
    /// Of each series judged, the times of the facts up to `through`: upper bounds until [`Judged::found`].
    bounds: BTreeMap<u32, Times>,
    through: LogPos,
}

impl Judged<'_> {
    pub(super) fn bounds(&self) -> &BTreeMap<u32, Times> {
        &self.bounds
    }

    /// Whether series `id` was judged.
    pub(crate) fn holds(&self, id: u32) -> bool {
        self.bounds.contains_key(&id)
    }

    /// The position the series were judged at.
    pub(super) fn through(&self) -> LogPos {
        self.through
    }

    /// The times of the facts of `id` left up to [`Judged::through`].
    pub(super) fn found(&mut self, id: u32, times: Times) {
        if let Some(b) = self.bounds.get_mut(&id) {
            *b = times;
        }
    }
}

impl Drop for Judged<'_> {
    fn drop(&mut self) {
        let fold = self.held.0;
        {
            let mut f = lock(&fold.fold);
            for (id, times) in &self.bounds {
                if let Some(s) = f.series.get_mut(id) {
                    s.join_times(*times);
                }
            }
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
    /// Lets one call at a time record a file lost.
    pub(crate) fn losing(&self) -> MutexGuard<'_, ()> {
        lock(&self.losing)
    }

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
