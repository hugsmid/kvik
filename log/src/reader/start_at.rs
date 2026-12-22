//! A reader started at a position of any generation the log holds: a restored store keeps segments of several.

use super::{LogReader, ReaderError, View};
use crate::writer::Position;

impl LogReader {
    /// Before the first refresh: [`LogReader::start_after`], for a position of an earlier generation too, whose
    /// segments one listing names. Returns whether the reader starts in the newest readable segment of `after`'s
    /// generation that begins at or below the position after it; if none does, nothing changes and the reader reads
    /// from the log's start.
    pub fn start_from(&mut self, after: Position) -> Result<bool, ReaderError> {
        if self.view.generation.is_some() || self.view.taken != Position::default() {
            return Ok(false);
        }
        let mark = self.read_mark()?;
        if after.generation == mark.generation {
            return self.start_after(after);
        }
        if after.generation > mark.generation || after == Position::default() {
            return Ok(false);
        }
        let mut names = self.segments()?;
        names.retain(|n| n.file_id > 0 && n.generation == after.generation);
        let next = after.sequence.saturating_add(1);
        let (mut lo, mut hi) = (0, names.len());
        let mut holding = None;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            // An unreadable header is passed over downwards: the segment below is read through it, and finds the damage.
            let mut found = None;
            for k in (lo..=mid).rev() {
                if let Some((n, f)) = self.open_segment(names[k])?
                    && let Some(base) = self.segment_base(n, &*f)?
                {
                    found = Some((k, base));
                    break;
                }
            }
            match found {
                Some((k, base)) if base > next => hi = k,
                Some((k, _)) => (holding, lo) = (Some(k), mid + 1),
                None => lo = mid + 1,
            }
        }
        let Some(k) = holding else {
            return Ok(false);
        };
        self.view = View {
            generation: Some(mark.generation),
            file_id: names[k].file_id,
            segment_generation: after.generation,
            taken: after,
            floor: after,
            ..View::default()
        };
        Ok(true)
    }
}
