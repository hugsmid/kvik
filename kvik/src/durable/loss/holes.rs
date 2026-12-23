//! The holes that readers met in the log: positions before a segment that no segment holds and nothing explains
//! (Q-7515). None is a loss: the examination decides what each is.

use std::collections::BTreeSet;

use kvik_log::reader::{LookupHole, ReadEvent};
use kvik_log::writer::Position as LogPos;

use super::Latch;

/// Positions `first..=last` of `generation`, missing before segment `next`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Hole {
    pub(crate) generation: u32,
    pub(crate) first: u64,
    pub(crate) last: u64,
    pub(crate) next: u64,
}

impl Hole {
    fn of(next: u64, first: LogPos, last: LogPos) -> Hole {
        Hole {
            generation: first.generation,
            first: first.sequence,
            last: last.sequence,
            next,
        }
    }
}

impl From<LookupHole> for Hole {
    fn from(h: LookupHole) -> Hole {
        Hole::of(h.file_id, h.first, h.last)
    }
}

/// The holes noted and not settled, each once.
#[derive(Debug, Default)]
pub(super) struct Holes(BTreeSet<Hole>);

impl Latch {
    /// Notes a hole a reader met.
    pub(crate) fn note_hole(&self, h: Hole) {
        if h.first <= h.last {
            self.lock().holes.0.insert(h);
        }
    }

    /// Notes the holes in `events`, what a refresh returned, but for one that ends a region before it: the two are one
    /// loss, which [`super::Finder`] has (Q-12742).
    pub(crate) fn note_holes(&self, events: &[ReadEvent]) {
        let mut open = false;
        for e in events {
            match e {
                ReadEvent::Corruption { region, .. } => {
                    open |= region.first_sequence_after.is_none();
                }
                ReadEvent::Batch(_) => open = false,
                ReadEvent::Hole {
                    file_id,
                    first,
                    last,
                } if !std::mem::take(&mut open) => {
                    self.note_hole(Hole::of(*file_id, *first, *last));
                }
                ReadEvent::Hole { .. } | ReadEvent::Void { .. } => {}
            }
        }
    }

    /// The holes noted and not settled, ascending.
    #[cfg_attr(not(test), expect(dead_code, reason = "for the examination of holes"))]
    pub(crate) fn holes(&self) -> Vec<Hole> {
        self.lock().holes.0.iter().copied().collect()
    }

    /// Forgets a hole: it is recorded, served, or was none.
    #[cfg_attr(not(test), expect(dead_code, reason = "for the examination of holes"))]
    pub(crate) fn settle_hole(&self, h: &Hole) {
        self.lock().holes.0.remove(h);
    }
}
