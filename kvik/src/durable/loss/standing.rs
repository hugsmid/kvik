//! What the process's losses mean for a tree root (spec §5.6, Q-13287): which found ones a discard has answered, and the
//! ranges the manifest records as the writer's process knows them.

use std::sync::Arc;

use kvik_log::manifest::LostRange;
use kvik_log::writer::Position as LogPos;
use kvik_tree::left_out::Spans;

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
    /// The losses that stood while the tree's job read facts since that discard: nodes may leave them out unanswered.
    folded: Vec<(LogPos, LogPos)>,
    /// Losses withdrawn whose facts nodes may leave out though they read whole again (Q-13582, Q-13777), each with the
    /// floor of the root the next discard published; none yet: `u64::MAX`. One entry per withdrawal of an answered loss,
    /// so no more than those of a run.
    returned: Vec<(LossReport, u64)>,
    recorded: Arc<[LostRange]>,
    /// The positions of the losses found that compacted files served when the tree's job last met the losses.
    served: Spans,
    /// Rises with every change to the losses found or recorded and to the marks of compacted files.
    changes: u64,
}

impl Standing {
    pub(super) fn changed(&mut self) {
        self.changes += 1;
    }

    /// A withdrawn loss that is found again was readable in between, so nodes may have taken its facts back. One that
    /// was neither answered nor folded without needs nothing: no node leaves its facts out.
    pub(super) fn withdrawn(&mut self, l: &LossReport) {
        let Some((first, last)) = range(l) else {
            return;
        };
        let nodes = self.answered.len() + self.folded.len();
        let apart = |&(a, z): &(LogPos, LogPos)| last < a || z < first;
        self.answered.retain(apart);
        self.folded.retain(apart);
        if self.answered.len() + self.folded.len() < nodes {
            self.returned
                .retain(|(r, _)| !(l.first <= r.first && r.last <= l.last));
            self.returned.push((l.clone(), u64::MAX));
        }
    }

    pub(super) fn recorded(&self) -> &Arc<[LostRange]> {
        &self.recorded
    }

    pub(super) fn changes(&self) -> u64 {
        self.changes
    }

    pub(super) fn served(&self) -> &Spans {
        &self.served
    }

    /// Whether `served` is not what it was.
    pub(super) fn serve(&mut self, served: Spans) -> bool {
        let new = self.served != served;
        self.served = served;
        new
    }

    fn answers(&self, l: &LossReport, floor: u64) -> bool {
        self.floor <= floor
            && range(l).is_some_and(|(first, last)| {
                self.answered.iter().any(|r| r.0 <= first && last <= r.1)
            })
    }
}

pub(super) fn range(l: &LossReport) -> Option<(LogPos, LogPos)> {
    Some((log_pos(l.first?), log_pos(l.last?)))
}

impl State {
    /// `ranges` less those withdrawn since they were taken, whose facts are read again.
    pub(super) fn still_found(&self, mut ranges: Vec<(LogPos, LogPos)>) -> Vec<(LogPos, LogPos)> {
        ranges.retain(|&(first, last)| {
            let mut found = self.found.iter().filter_map(range);
            found.any(|(a, z)| a <= first && last <= z)
        });
        ranges
    }

    /// The losses that nodes of tree floor `floor` may differ from the facts in: those found that no discard has
    /// answered for it, and those withdrawn that none has since.
    fn unanswered(&self, floor: u64) -> impl Iterator<Item = &LossReport> {
        let returned = self.standing.returned.iter();
        self.found
            .iter()
            .filter(move |l| !self.standing.answers(l, floor))
            .chain(returned.filter(move |r| floor < r.1).map(|r| &r.0))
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
        s.standing.answered = s.still_found(ranges);
        s.standing.folded.clear();
        s.standing.floor = floor;
        for r in &mut s.standing.returned {
            r.1 = r.1.min(floor);
        }
    }

    /// Notes that no node holds a fact of those of `ranges` above `k`, the K of the root a checkpoint starts from:
    /// `ranges` were taken before the checkpoint's cut. A discard then need not follow once K has passed them.
    pub(crate) fn answer_above(&self, ranges: Vec<(LogPos, LogPos)>, k: LogPos) {
        let mut s = self.lock();
        for r in s.still_found(ranges) {
            if r.0 > k && !s.standing.answered.contains(&r) {
                s.standing.answered.push(r);
            }
        }
    }

    /// Notes that the tree's job reads facts, which leave out every loss found by now: called on both sides of the
    /// read, as one may be found or withdrawn during it.
    pub(crate) fn folds(&self) {
        let mut s = self.lock();
        let s = &mut *s;
        for r in s.found.iter().filter_map(range) {
            if !s.standing.folded.contains(&r) {
                s.standing.folded.push(r);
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
