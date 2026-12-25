//! The sealed segments no manifest record lists, as the lister last saw them, for health and the backup's queue
//! (Q-13026, Q-13029).

use std::collections::{BTreeMap, BTreeSet};

use kvik_log::writer::Reason as LogReason;

use crate::health::Reason;

/// The sealed segments no record lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Unlisted {
    /// By generation and `file_id`.
    pub(crate) files: BTreeSet<(u32, u64)>,
    /// In each generation, the first with no description and how many unlisted ones lie above it.
    pub(crate) first: BTreeMap<u32, (u64, u64)>,
}

/// Files that wait, and their bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub(crate) files: u64,
    pub(crate) bytes: u64,
}

/// The segments `log` reports as failing their checks or unreadable: all sealed, and none listed (Q-221, Q-640).
fn failing(log: &[LogReason]) -> BTreeSet<u64> {
    log.iter()
        .filter_map(|r| match r {
            LogReason::SegmentDamaged { file_id } | LogReason::SegmentUnreadable { file_id } => {
                Some(*file_id)
            }
            _ => None,
        })
        .collect()
}

impl Unlisted {
    pub(crate) fn of(
        sealed: &BTreeSet<(u32, u64)>,
        listed: impl Fn(u64) -> bool,
        described: impl Fn(u32, u64) -> bool,
    ) -> Self {
        let mut out = Self::default();
        for &(g, id) in sealed.iter().filter(|(_, id)| !listed(*id)) {
            out.files.insert((g, id));
            if let Some((_, waiting)) = out.first.get_mut(&g) {
                *waiting += 1;
            } else if !described(g, id) {
                out.first.insert(g, (id, 0));
            }
        }
        out
    }

    /// `ListingBlocked` for each generation whose first segment without a description has failed for good with
    /// others behind it; one still to be described raises nothing (Q-13229).
    pub(crate) fn blocked(&self, log: &[LogReason]) -> Vec<Reason> {
        let failing = failing(log);
        self.first
            .values()
            .filter(|(id, waiting)| *waiting > 0 && failing.contains(id))
            .map(|&(file_id, waiting)| Reason::ListingBlocked { file_id, waiting })
            .collect()
    }

    /// The segments only `log` names: the lister does not look while it has nothing to list.
    fn named_alone(&self, log: &[LogReason]) -> BTreeSet<u64> {
        let mut alone = failing(log);
        for (_, id) in &self.files {
            alone.remove(id);
        }
        alone
    }

    /// How many segments the backup cannot queue yet, each once, the failing ones included (Q-13230).
    pub(crate) fn count(&self, log: &[LogReason]) -> u64 {
        (self.files.len() + self.named_alone(log).len()) as u64
    }

    /// [`Unlisted::count`] with their bytes; `lens` gives the length of every sealed segment, asked only while
    /// something waits.
    pub(crate) fn waiting(
        &self,
        log: &[LogReason],
        lens: impl FnOnce() -> BTreeMap<u64, u64>,
    ) -> Waiting {
        let alone = self.named_alone(log);
        let files = (self.files.len() + alone.len()) as u64;
        if files == 0 {
            return Waiting::default();
        }
        let lens = lens();
        let ids = self.files.iter().map(|(_, id)| id).chain(&alone);
        let bytes = ids
            .filter_map(|id| lens.get(id))
            .fold(0u64, |a, n| a.saturating_add(*n));
        Waiting { files, bytes }
    }
}
