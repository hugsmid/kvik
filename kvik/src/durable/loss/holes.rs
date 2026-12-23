//! The holes that readers met in the log: positions before a segment that no segment holds and nothing explains
//! (Q-7515). None is a loss: the examination decides what each is.

use std::collections::{BTreeMap, BTreeSet};

use kvik_log::reader::{LookupHole, ReadEvent};
use kvik_log::writer::Position as LogPos;

use super::{Find, Latch};
use crate::durable::repair::segment::loss::LostSpan;
use crate::health::{LossCause, LossKind, LossReport, MarkState};
use crate::{Position, Timestamp};

/// Positions `first..=last` of `generation`, missing before segment `next`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Hole {
    pub(crate) generation: u32,
    pub(crate) first: u64,
    pub(crate) last: u64,
    pub(crate) next: u64,
}

impl Hole {
    pub(crate) fn of(next: u64, first: LogPos, last: LogPos) -> Hole {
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

/// The holes noted and not settled, each once, and the segment health names for each thing under examination.
#[derive(Debug, Default)]
pub(super) struct Holes(BTreeSet<Hole>, BTreeMap<(u8, u64, u64), u64>);

impl Latch {
    /// Notes a hole a reader met.
    pub(crate) fn note_hole(&self, h: Hole) {
        if h.first <= h.last {
            self.lock().holes.0.insert(h);
        }
    }

    /// Notes the holes in `events`, what a refresh returned, but for one that ends a region before it: the two are one
    /// loss, which [`super::Finder`] has (Q-12742). One below the segment of the region is noted.
    pub(crate) fn note_holes(&self, events: &[ReadEvent]) {
        let mut open = None;
        for e in events {
            match e {
                ReadEvent::Corruption { file_id, region } => {
                    let at_end = region.first_sequence_after.is_none();
                    open = open.or(at_end.then_some(*file_id));
                }
                ReadEvent::Batch(_) => open = None,
                ReadEvent::Hole {
                    file_id,
                    first,
                    last,
                } if open.is_none_or(|f| f == *file_id) => {
                    self.note_hole(Hole::of(*file_id, *first, *last));
                }
                ReadEvent::Hole { .. } => open = None,
                ReadEvent::Void { .. } => {}
            }
        }
    }

    /// The holes noted and not settled, ascending.
    pub(crate) fn holes(&self) -> Vec<Hole> {
        self.lock().holes.0.iter().copied().collect()
    }

    /// Forgets a hole: it is recorded, served, or was none.
    pub(crate) fn settle_hole(&self, h: &Hole) {
        self.lock().holes.0.remove(h);
    }

    /// Sets the segment health calls unreadable for `subject`, until a record speaks for it or it is found.
    pub(crate) fn name_hole(&self, subject: (u8, u64, u64), file_id: Option<u64>) {
        let names = &mut self.lock().holes.1;
        match file_id {
            Some(f) => names.insert(subject, f),
            None => names.remove(&subject),
        };
    }

    /// The segments health calls unreadable for what is under examination.
    pub(crate) fn unreadable_holes(&self) -> BTreeSet<u64> {
        self.lock().holes.1.values().copied().collect()
    }

    /// Notes the positions of `s` lost in segment `file_id`: their record is about to be appended.
    pub(crate) fn note_lost(&self, generation: u32, file_id: u64, s: &LostSpan) {
        let at = |sequence| Position::new(generation, sequence);
        let report = LossReport {
            identity: at(s.first),
            kind: LossKind::DataLost,
            cause: match s.cause {
                kvik_log::manifest::LossCause::InvalidContent => LossCause::InvalidContent,
                _ => LossCause::Corruption,
            },
            first: Some(at(s.first)),
            last: Some(at(s.last)),
            file_id: Some(file_id),
            bytes: s.end - s.start,
            readable_commit_blocks: 0,
            mark_state: MarkState::Readable,
            boot_id: None,
            commit_time_before: s.time_before.map(Timestamp),
            commit_time_after: s.time_after.map(Timestamp),
            cursors_missing: Vec::new(),
            recorded: false,
            acknowledged: false,
            absorbed: Vec::new(),
            state: None,
        };
        let log = |sequence| LogPos {
            generation,
            sequence,
        };
        self.note(&[Find {
            report,
            file_id,
            span: (s.start, s.end),
            closed: (log(s.first), log(s.last)),
            open: false,
        }]);
    }
}
