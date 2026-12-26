//! Where a lookup with a lower bound begins: at the newest sealed segment that ends at or below it (Q-13723).

use std::collections::HashMap;

use super::seal::Seal;
use super::*;
use crate::mark::MarkSlot;
use crate::reader::named::Met;

/// The sealed segment a floored list of segments begins with. Every position below it is at or below `last`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::reader) struct Floor {
    pub(in crate::reader) file_id: u64,
    pub(in crate::reader) last: Position,
}

impl Floor {
    /// Whether a call for the positions above `above` may need a segment below the floor.
    pub(super) fn hides_from(&self, above: Option<Position>) -> bool {
        above.is_none_or(|a| a < self.last)
    }
}

/// The segments read on the way down to a floor, by the file id asked for: each as it is rightly named, its index left in
/// the caches.
pub(super) type Seals = HashMap<u64, (SegmentName, Seal)>;

/// What the way down to a floor is for, and so what it keeps of the segments it opens.
#[derive(Debug)]
pub(super) enum Descent<'a> {
    /// A build, which gives each of them a slot.
    Build(&'a mut Seals),
    /// A walk, which goes on to their indexes: one it finds held is read under the name the listing gave.
    Walk,
    /// The names alone.
    Names,
}

#[cfg(test)]
impl LogReader {
    pub(in crate::reader) fn floor_at(
        &mut self,
        names: &[SegmentName],
        above: Option<Position>,
        mark: &MarkSlot,
    ) -> Option<usize> {
        let found = self.floor_of(names, above, mark, Descent::Names);
        found.unwrap().map(|(at, _)| at)
    }
}

impl LogReader {
    /// The newest of `names`, ascending, that is sealed and ends at or below `above`, and its place there. Only one whose
    /// header agrees with its name and whose trailer reads ends the way down. `None` where file ids are not in the order
    /// of positions: an older generation's above the mark's (Q-268). Opens only those whose ends are not known.
    pub(super) fn floor_of(
        &mut self,
        names: &[SegmentName],
        above: Option<Position>,
        mark: &MarkSlot,
        mut descent: Descent<'_>,
    ) -> Result<Option<(usize, Floor)>, ReaderError> {
        let Some(above) = above else {
            return Ok(None);
        };
        if mark.file_id > 0 && names.last().is_some_and(|n| n.file_id > mark.file_id) {
            return Ok(None);
        }
        for (at, &n) in names.iter().enumerate().rev().filter(|(_, n)| n.sealed) {
            let mut n = n;
            let Some((base, sequence)) = self.ends_of(&mut n, mark.file_id, &mut descent)? else {
                continue;
            };
            let last = Position {
                generation: n.generation,
                sequence,
            };
            // The trailer of a segment without batches gives a last sequence below its base.
            if base > 0 && sequence >= base && last <= above {
                let file_id = n.file_id;
                return Ok(Some((at, Floor { file_id, last })));
            }
        }
        Ok(None)
    }

    /// Whether the end held of the segment of `names` that `above` lies in is no longer where that ends: replaced by a
    /// shorter one, it may be the floor. The end held is forgotten then. Asked only where a lookup would otherwise be
    /// incomplete, as it opens the segment.
    pub(super) fn end_across_moved(
        &mut self,
        names: &[SegmentName],
        above: Option<Position>,
    ) -> bool {
        let held = |n: &SegmentName| {
            let (key, above) = ((n.generation, n.file_id), above?);
            let (base, last) = (self.verified.base(key)?, self.verified.last(key)?);
            let across = n.generation == above.generation && base <= above.sequence;
            (n.sealed && across && above.sequence < last).then_some((*n, last))
        };
        let Some((n, last)) = names.iter().rev().find_map(held) else {
            return false;
        };
        let moved = !matches!(self.trailer_last(n), Ok(Some(now)) if now == last);
        if moved {
            self.end_moved(n);
        }
        moved
    }

    /// The base, 0 if its header gives none, and the last sequence of the sealed segment `n`, which `n` then names
    /// rightly ([`LogReader::meet`]); `None` if they do not read.
    fn ends_of(
        &mut self,
        n: &mut SegmentName,
        mark_file: u64,
        descent: &mut Descent<'_>,
    ) -> Result<Option<(u64, u64)>, ReaderError> {
        let key = (n.generation, n.file_id);
        if let (Some(base), Some(last)) = (self.verified.base(key), self.verified.last(key)) {
            return Ok(Some((base, last)));
        }
        let asked = *n;
        let whole = match descent {
            Descent::Build(_) => true,
            Descent::Walk => !self.caches.index.contains_key(&asked.file_id),
            Descent::Names => false,
        };
        let met = self.meet(n, mark_file, |n| self.read_seal(n, whole))?;
        let Met::Read(Some(mut seal)) = met else {
            return Ok(None);
        };
        let ends = seal.last.map(|last| (seal.base, last));
        if whole && (*n == asked || matches!(descent, Descent::Build(_))) {
            self.caches.put_index(n.file_id, seal.index.take());
        }
        if let Descent::Build(seals) = descent {
            seals.insert(asked.file_id, (*n, seal));
        } else if let Some((base, last)) = ends.filter(|e| e.0 > 0) {
            let key = (n.generation, n.file_id);
            self.verified.set_base(key, base);
            self.verified.set_last(key, last);
        }
        Ok(ends)
    }
}
