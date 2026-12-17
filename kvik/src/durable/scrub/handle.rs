//! What the store reads of the check: statistics, health reasons and the suspect queue (repair design 2.2, 2.6).

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use kvik_files::desc::kind;

use super::{Item, Key};
use crate::durable::lock;
use crate::health::{Reason, ScrubStats};
use crate::time::Timestamp;

/// Shared between the check on the maintenance thread and the writer's callers.
#[derive(Debug, Default)]
pub(crate) struct Handle(pub(super) Mutex<Shared>);

/// A file whose last read failed: tried again after `wait`, doubling to the cap (Q-640).
#[derive(Clone, Copy, Debug)]
pub(super) struct Retry {
    pub(super) item: Item,
    pub(super) wait: Duration,
    /// Monotonic nanoseconds.
    pub(super) at: u64,
}

#[derive(Debug, Default)]
pub(super) struct Shared {
    pub(super) stats: ScrubStats,
    pub(super) due: Option<i64>,
    pub(super) suspects: VecDeque<(u8, u64)>,
    /// Segments found damaged and named by no quarantine record yet, with what they were compared against.
    pub(super) damaged: BTreeMap<u64, Item>,
    pub(super) unreadable: BTreeMap<Key, Retry>,
}

impl Shared {
    pub(super) fn recount(&mut self) {
        self.stats.unreadable = self.unreadable.len() as u64;
    }
}

impl Handle {
    /// Puts a file whose hash one other read found different at the head of the queue; one mismatching device read
    /// then makes the finding. The uploader's local hash check calls it (Q-10247, Q-10386).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn suspect(&self, kind: u8, file_id: u64) {
        let mut s = lock(&self.0);
        if !s.suspects.contains(&(kind, file_id)) {
            s.suspects.push_back((kind, file_id));
        }
    }

    pub(crate) fn stats(&self, now: Timestamp) -> ScrubStats {
        let s = lock(&self.0);
        let mut out = s.stats.clone();
        out.behind = s
            .due
            .and_then(|d| u64::try_from(now.0.saturating_sub(d)).ok())
            .map_or(Duration::ZERO, Duration::from_nanos);
        out
    }

    /// Damaged listed segments no record names yet, and listed segments whose retries reached the cap (Q-10385).
    pub(crate) fn reasons(&self) -> Vec<Reason> {
        let s = lock(&self.0);
        let damaged = s
            .damaged
            .keys()
            .map(|&file_id| Reason::SegmentDamaged { file_id });
        let unreadable = s
            .unreadable
            .iter()
            .filter(|(k, r)| k.kind == kind::LOG_SEGMENT && r.wait >= super::RETRY_MAX)
            .map(|(k, _)| Reason::SegmentUnreadable { file_id: k.file_id });
        damaged.chain(unreadable).collect()
    }
}
