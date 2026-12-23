//! Where a lookup with a lower bound begins: at the newest sealed segment that ends at or below it (Q-13723).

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

impl LogReader {
    /// The newest of `names`, ascending, that is sealed and ends at or below `above`, and its place there. Only one whose
    /// header agrees with its name and whose trailer reads ends the way down. `None` where file ids are not in the order
    /// of positions: an older generation's above the mark's (Q-268).
    pub(in crate::reader) fn floor_of(
        &self,
        names: &[SegmentName],
        above: Option<Position>,
        mark: &MarkSlot,
    ) -> Result<Option<(usize, Floor)>, ReaderError> {
        let Some(above) = above else {
            return Ok(None);
        };
        if mark.file_id > 0 && names.last().is_some_and(|n| n.file_id > mark.file_id) {
            return Ok(None);
        }
        for (at, &n) in names.iter().enumerate().rev().filter(|(_, n)| n.sealed) {
            let mut n = n;
            let met = self.meet(&mut n, mark.file_id, |n| self.read_seal(n, false))?;
            let Met::Read(Some(Seal {
                base,
                last: Some(sequence),
                ..
            })) = met
            else {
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
}
