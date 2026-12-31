//! The commit times of the newest batches an index took, a fixed number of them (Q-13912). Below the lowest held it
//! says so, and the log answers.

use std::collections::BTreeMap;
use std::ops::Bound;

use kvik_log::reader::ReadBatch;
use kvik_log::writer::Position as LogPos;

use super::super::read::pmap::PMap;

/// The newest batches never let go: about 0.4 MiB.
pub(crate) const KEEP: usize = 16_384;

#[cfg(test)]
thread_local! {
    /// Set by tests: [`KEEP`] of an index made on this thread.
    pub(crate) static KEEP_AT_OPEN: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Whether an index of facts holds commit times too, as the tests' oracle of a read as of a time.
    pub(super) static OF_FACTS: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Whether an index of facts holds commit times: none asks it for one.
pub(super) fn of_facts() -> bool {
    #[cfg(test)]
    return OF_FACTS.get();
    #[cfg(not(test))]
    false
}

fn keep() -> usize {
    #[cfg(test)]
    if let Some(n) = KEEP_AT_OPEN.get() {
        return n;
    }
    KEEP
}

/// Every batch taken that ends above `at` is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Floor {
    pub(crate) at: LogPos,
    /// A batch is known to end at `at`.
    pub(crate) ended: bool,
}

/// What the batches held say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Known<T> {
    Held(Option<T>),
    /// The answer rests on batches at or below the floor: only the log can give it.
    Below(Floor),
}

#[cfg(test)]
impl<T> Known<T> {
    /// What batches held say; a panic where they cannot tell.
    pub(crate) fn told(self) -> Option<T> {
        match self {
            Known::Held(x) => x,
            Known::Below(f) => panic!("the answer lies below {f:?}: ask Index::whole"),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Commits {
    /// Each batch's last position and commit time.
    held: PMap<LogPos, i64>,
    /// The first position, by the last, of each batch held that does not follow the one taken before it.
    after_gap: BTreeMap<LogPos, LogPos>,
    /// `None`: every batch taken is held.
    floor: Option<Floor>,
    keep: usize,
}

impl Default for Commits {
    fn default() -> Self {
        Commits {
            held: PMap::default(),
            after_gap: BTreeMap::new(),
            floor: None,
            keep: keep(),
        }
    }
}

impl Commits {
    /// None held of the batches up to `through`, where one ends.
    pub(super) fn above(through: LogPos) -> Self {
        Commits {
            floor: Some(Floor {
                at: through,
                ended: true,
            }),
            ..Commits::default()
        }
    }

    /// None is ever let go.
    #[cfg(test)]
    pub(super) fn whole() -> Self {
        Commits {
            keep: usize::MAX,
            ..Commits::default()
        }
    }

    pub(super) fn batch(&mut self, b: &ReadBatch) {
        let follows = self.held.last().is_some_and(|(p, _)| {
            (p.generation, p.sequence.saturating_add(1)) == (b.first.generation, b.first.sequence)
        });
        if follows {
            self.after_gap.remove(&b.last);
        } else {
            self.after_gap.insert(b.last, b.first);
        }
        self.held.insert(b.last, b.commit_time);
        // In steps: a trim copies what is left, and the nodes are shared with the views.
        if self.held.len() > self.keep.saturating_add(self.keep / 16) {
            self.trim();
        }
    }

    fn trim(&mut self) {
        let gone = self.held.len().saturating_sub(self.keep);
        let Some(at) = gone
            .checked_sub(1)
            .and_then(|n| self.held.iter().nth(n))
            .map(|(p, _)| *p)
        else {
            return;
        };
        let kept = self.held.range(Bound::Excluded(&at), Bound::Unbounded);
        self.held = PMap::from_sorted(kept.map(|(p, t)| (*p, *t)));
        self.after_gap.retain(|p, _| *p > at);
        self.floor = Some(Floor { at, ended: true });
    }

    /// Forgets the batches above `above`; returns whether one was taken there.
    pub(super) fn void(&mut self, above: LogPos) -> bool {
        // With none held, one may have ended up to the floor.
        let last = self.held.last().map(|(p, _)| *p);
        let taken = last.or(self.floor.map(|f| f.at)).is_some_and(|p| p > above);
        self.held.retain(|p, _| *p <= above);
        self.after_gap.retain(|p, _| *p <= above);
        if self.floor.is_some_and(|f| f.at > above) {
            self.floor = Some(Floor {
                at: above,
                ended: false,
            });
        }
        taken
    }

    /// The commit time of the first batch that ends above `p`; none where that one does not follow `p` directly, as one
    /// between is lost, released or not taken (Q-13233).
    pub(super) fn after(&self, p: LogPos) -> Known<i64> {
        if let Some(f) = self.floor.filter(|f| p < f.at) {
            return Known::Below(f);
        }
        let mut above = self.held.range(Bound::Excluded(&p), Bound::Unbounded);
        let Some((last, t)) = above.next() else {
            return Known::Held(None);
        };
        let Some(first) = self.after_gap.get(last) else {
            return Known::Held(Some(*t));
        };
        if *first <= next(p) {
            return Known::Held(Some(*t));
        }
        if !begins_after(p, *first) {
            return Known::Held(None);
        }
        let mut upto = self.held.range(Bound::Unbounded, Bound::Included(&p));
        if upto.next_back().is_some_and(|(q, _)| *q == p) {
            return Known::Held(Some(*t));
        }
        match self.floor.filter(|f| f.at == p) {
            Some(f) if !f.ended => Known::Below(f),
            f => Known::Held(f.map(|_| *t)),
        }
    }

    /// The last position whose batch's commit time is at or before `at` (spec §2.3 As-of time): a clock may go back
    /// between generations, so the newest that qualifies decides.
    pub(super) fn at(&self, at: i64) -> Known<LogPos> {
        let found = self.held.iter().rev().find(|(_, t)| **t <= at);
        match (found, self.floor) {
            (None, Some(f)) => Known::Below(f),
            (found, _) => Known::Held(found.map(|(p, _)| *p)),
        }
    }

    #[cfg(test)]
    pub(super) fn held(&self) -> usize {
        self.held.len().max(self.after_gap.len())
    }

    /// The heap it takes, at most.
    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        // A node of the standard map holds 5 to 11 entries, and up to 12 links.
        let node = 11 * size_of::<(LogPos, LogPos)>() + 14 * size_of::<usize>();
        let gaps = self.after_gap.len();
        self.held.bytes() + gaps.div_ceil(5) * node
    }

    #[cfg(test)]
    pub(super) fn floor(&self) -> Option<Floor> {
        self.floor
    }
}

fn next(p: LogPos) -> LogPos {
    LogPos {
        sequence: p.sequence.saturating_add(1),
        ..p
    }
}

/// Whether `first` begins the generation after `p`'s, whose batch follows one that ends at `p`: a generation in between
/// may have been released or lost whole.
pub(crate) fn begins_after(p: LogPos, first: LogPos) -> bool {
    p.generation.checked_add(1) == Some(first.generation) && first.sequence == 1
}
