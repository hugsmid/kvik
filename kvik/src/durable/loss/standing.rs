//! What the process's losses mean for a tree root (spec §5.6, Q-13287): which found ones a discard has answered, and the
//! ranges the manifest records as the writer's process knows them.

use std::sync::Arc;

use kvik_log::manifest::LostRange;
use kvik_log::writer::Position as LogPos;

use super::{Latch, State, unserved};
use crate::durable::derived::lost_since;
use crate::durable::index::log_pos;
use crate::durable::read::chunks::Chunks;
use crate::health::LossReport;

#[derive(Debug, Default)]
pub(super) struct Standing {
    /// The ranges the last discard answered, and those a checkpoint since has.
    answered: Vec<(LogPos, LogPos)>,
    /// The global floor of the root that discard published: only nodes at or above it leave the ranges out.
    floor: u64,
    recorded: Arc<[LostRange]>,
    /// Rises with every change to the losses found or recorded and to the marks of compacted files.
    changes: u64,
}

impl Standing {
    pub(super) fn changed(&mut self) {
        self.changes += 1;
    }

    /// A withdrawn loss that is found again was readable in between, so nodes may have taken its facts back.
    pub(super) fn withdrawn(&mut self, l: &LossReport) {
        if let Some((first, last)) = range(l) {
            self.answered.retain(|&(a, z)| last < a || z < first);
        }
    }

    fn answers(&self, l: &LossReport, floor: u64) -> bool {
        self.floor <= floor
            && range(l).is_some_and(|(first, last)| {
                self.answered.iter().any(|r| r.0 <= first && last <= r.1)
            })
    }
}

fn range(l: &LossReport) -> Option<(LogPos, LogPos)> {
    Some((log_pos(l.first?), log_pos(l.last?)))
}

impl State {
    fn unanswered(&self, floor: u64) -> impl Iterator<Item = &LossReport> {
        self.found
            .iter()
            .filter(move |l| !self.standing.answers(l, floor))
    }
}

impl Latch {
    /// Takes the manifest's lost ranges as the writer's open read them.
    pub(crate) fn set_recorded(&self, lost: &[LostRange]) {
        let mut s = self.lock();
        s.standing.recorded = lost.into();
        s.standing.changed();
    }

    /// Adds a lost range the writer has just recorded.
    pub(crate) fn push_recorded(&self, lost: LostRange) {
        let mut s = self.lock();
        s.standing.recorded = s.standing.recorded.iter().cloned().chain([lost]).collect();
        s.standing.changed();
    }

    /// The manifest's lost ranges; empty in a reader process, which has them in its views.
    pub(crate) fn recorded(&self) -> Arc<[LostRange]> {
        self.lock().standing.recorded.clone()
    }

    /// A count that differs once the losses found or recorded, or the marks of compacted files, have changed.
    pub(crate) fn changes(&self) -> u64 {
        self.lock().standing.changes
    }

    /// The ranges of the losses found so far, for [`Latch::answer`].
    pub(crate) fn found_ranges(&self) -> Vec<(LogPos, LogPos)> {
        self.lock().found.iter().filter_map(range).collect()
    }

    /// Notes that nodes from tree floor `floor` on leave out the facts of `ranges`: a discard has published it, and
    /// `ranges` were taken before any fact its nodes are folded from was read (Q-2182).
    pub(crate) fn answer(&self, ranges: Vec<(LogPos, LogPos)>, floor: u64) {
        let mut s = self.lock();
        s.standing.answered = ranges;
        s.standing.floor = floor;
    }

    /// Notes that no node holds a fact of those of `ranges` above `k`, the K of the root a checkpoint starts from:
    /// `ranges` were taken before the checkpoint's cut. A discard then need not follow once K has passed them.
    pub(crate) fn answer_above(&self, ranges: Vec<(LogPos, LogPos)>, k: LogPos) {
        let answered = &mut self.lock().standing.answered;
        for r in ranges {
            if r.0 > k && !answered.contains(&r) {
                answered.push(r);
            }
        }
    }

    /// Whether a loss found begins at or below `k` that no range of `recorded` holds and no discard has answered for
    /// nodes of tree floor `floor`.
    pub(crate) fn unanswered_below(&self, recorded: &[LostRange], k: LogPos, floor: u64) -> bool {
        lost_since(self.lock().unanswered(floor), recorded, k)
    }

    /// [`Latch::unanswered_below`], less the positions the live compacted files of `chunks` serve (Q-10445).
    pub(crate) fn unserved_below(
        &self,
        recorded: &[LostRange],
        k: LogPos,
        floor: u64,
        chunks: &Chunks,
    ) -> bool {
        let mut left: Vec<LossReport> = self.lock().unanswered(floor).cloned().collect();
        unserved(&mut left, chunks, &|f| self.serves(f));
        lost_since(&left, recorded, k)
    }
}

#[cfg(test)]
mod tests;
