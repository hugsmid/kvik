//! Holes that a read of ranges meets: positions before a segment that no segment present holds and nothing explains
//! (RC-8), a segment's end taken from a scan where its trailer does not read (Q-7517).

use super::continuity::{Judged, passed_over};
use super::{LogReader, ReaderError};
use crate::header::HEADER_LEN;
use crate::name::SegmentName;
use crate::writer::Position;

/// Positions a lookup found in no segment and explained by no record (RC-8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LookupHole {
    /// The segment after the hole.
    pub file_id: u64,
    /// The first position missing.
    pub first: Position,
    /// The last position missing.
    pub last: Position,
}

/// The end of a segment without a trailer, as a scan to its end found it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Scanned {
    /// The last sequence of its good batches, or the one below its base if it has none.
    pub(super) last: u64,
    /// The caller of that lookup held what follows them lost.
    pub(super) held_lost: bool,
}

/// A hole that stands.
#[derive(Clone, Copy, Debug)]
pub(super) struct Standing {
    pub(super) hole: LookupHole,
    /// A listed segment of it that is gone.
    pub(super) missing: Option<u64>,
    /// The caller holds a region beside it lost, and the hole's positions with it: it is to be told, and leaves its
    /// ranges complete (Q-951).
    pub(super) held_lost: bool,
}

/// What the positions between two segments, or below the lowest, are.
pub(super) enum Between {
    /// The caller serves them (Q-11662).
    Served,
    Explained(Judged),
    Stands(Standing),
}

impl LogReader {
    /// The first hole beside the segments of `names`, consecutive and sorted by file id: between two of them and, with
    /// `bottom`, below the first of each generation; a range read over it is incomplete (RC-8). Else the first that the
    /// caller holds lost. One that ends at or below `above` is none (Q-13724).
    pub(super) fn range_hole(
        &self,
        names: &[SegmentName],
        bottom: bool,
        above: Option<Position>,
        lost: &dyn Fn(u64, u64, u64) -> bool,
    ) -> Result<Option<Standing>, ReaderError> {
        let mut held = None;
        for (i, &n) in names.iter().enumerate() {
            let below = i.checked_sub(1).map(|k| names[k]);
            let found = match below.filter(|p| p.generation == n.generation) {
                Some(p) => self.pair_hole(p, n, above, lost)?,
                None if bottom && names[..i].iter().all(|b| b.generation != n.generation) => {
                    self.bottom_hole(n, above, lost)?
                }
                _ => None,
            };
            match found {
                Some(s) if s.held_lost => held = held.or(found),
                Some(_) => return Ok(found),
                None => {}
            }
        }
        Ok(held)
    }

    fn pair_hole(
        &self,
        p: SegmentName,
        n: SegmentName,
        above: Option<Position>,
        lost: &dyn Fn(u64, u64, u64) -> bool,
    ) -> Result<Option<Standing>, ReaderError> {
        let key = (n.generation, n.file_id);
        let scanned = self.verified.scanned((p.generation, p.file_id)).is_some();
        if !(p.sealed || scanned) {
            return Ok(None);
        }
        let (Some(base), Some(last)) = (self.base_held(n)?, self.sealed_last(p)?) else {
            return Ok(None);
        };
        // Nothing in force lies above a restored end: what a damaged segment held there is not lost (Q-13337).
        let restored = self.cfg.set_aside.through_of(p.generation);
        let end = match restored.filter(|_| scanned) {
            Some(r) => r.min(base.saturating_sub(1)),
            None => base.saturating_sub(1),
        };
        // First: `base` is read from a file.
        if end <= last
            || passed_over(n.generation, end, above)
            || self.verified.is_covered(key, last + 1)
        {
            return Ok(None);
        }
        match self.judge_between(Some(p.file_id), n, (last + 1, end), lost)? {
            Between::Stands(s) => return Ok(Some(s)),
            Between::Explained(Judged::Covered) => self.verified.set_covered(key, last + 1),
            Between::Served | Between::Explained(_) => {}
        }
        Ok(None)
    }

    /// The hole below `n`, the lowest segment of its generation: from the end of the released prefix, or from where the
    /// reader starts. `None` in a generation whose first position is not known (Q-7004).
    fn bottom_hole(
        &self,
        n: SegmentName,
        above: Option<Position>,
        lost: &dyn Fn(u64, u64, u64) -> bool,
    ) -> Result<Option<Standing>, ReaderError> {
        let key = (n.generation, n.file_id);
        let past = self.past.filter(|p| p.0 == n.generation);
        let first = match past {
            Some(_) => self.past_through.saturating_add(1),
            None if self.begins_at_one(n.generation) => 1,
            None => return Ok(None),
        };
        if self.verified.is_bottom(key) {
            return Ok(None);
        }
        let Some(base) = self
            .base_held(n)?
            .filter(|&b| b > first && !passed_over(n.generation, b - 1, above))
        else {
            return Ok(None);
        };
        match self.judge_between(past.map(|p| p.1), n, (first, base - 1), lost)? {
            Between::Stands(s) => return Ok(Some(s)),
            Between::Explained(_) => self.verified.set_bottom(key),
            Between::Served => {}
        }
        Ok(None)
    }

    /// The base of `n`, read from its header once.
    pub(super) fn base_held(&self, n: SegmentName) -> Result<Option<u64>, ReaderError> {
        if let Some(b) = self.verified.base((n.generation, n.file_id)) {
            return Ok(Some(b));
        }
        match self.probe(n.file_id, n.generation)? {
            Some((found, f)) => self.segment_base(found, &*f),
            None => Ok(None),
        }
    }

    /// Judges `first..=last`, missing between segment `prev` and segment `n`, or below `n` with none.
    pub(super) fn judge_between(
        &self,
        prev: Option<u64>,
        n: SegmentName,
        (first, last): (u64, u64),
        lost: &dyn Fn(u64, u64, u64) -> bool,
    ) -> Result<Between, ReaderError> {
        let served = self.served.get(&n.generation).copied().unwrap_or(0);
        if last <= served {
            return Ok(Between::Served);
        }
        let first = first.max(served + 1);
        let (first, last, missing) = match self.judge_with(prev, n, (first, last), prev.is_none()) {
            Ok(Judged::Hole { first, last } | Judged::Absent { first, last, .. }) => {
                (first, last, None)
            }
            Ok(explained) => return Ok(Between::Explained(explained)),
            Err(ReaderError::SegmentMissing { file_id }) => (first, last, Some(file_id)),
            Err(e) => return Err(e),
        };
        // A region at either side that the caller takes as lost starts or ends at the missing positions.
        let head = HEADER_LEN as u64;
        let end = prev.and_then(|p| self.verified.scanned((n.generation, p)));
        let held_lost = lost(n.file_id, head, head + 1) || end.is_some_and(|s| s.held_lost);
        let at = |sequence| Position {
            generation: n.generation,
            sequence,
        };
        Ok(Between::Stands(Standing {
            hole: LookupHole {
                file_id: n.file_id,
                first: at(first),
                last: at(last),
            },
            missing,
            held_lost,
        }))
    }

    /// [`LogReader::trailer_end`], or where no trailer reads the end the last scan of the segment found.
    pub(super) fn sealed_last(&self, n: SegmentName) -> Result<Option<u64>, ReaderError> {
        let scanned = self.verified.scanned((n.generation, n.file_id));
        Ok(self.trailer_end(n)?.or(scanned.map(|s| s.last)))
    }
}
