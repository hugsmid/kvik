//! Starting past segments that cannot be read or are gone (Q-7645, Q-11333).

use super::{LogReader, ReaderError, View, io_err};
use crate::manifest::listed_segments;
use crate::name::SegmentName;
use crate::writer::Position;

/// Neighbouring segments that are gone, which a reader started past.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GoneRun {
    /// The highest of them; every id from the one asked for up to it is gone.
    pub file_id: u64,
    /// The first position they may have held: after the segment present below them.
    pub first: Position,
    /// The last one: before the segment that follows.
    pub last: Position,
}

impl LogReader {
    /// The store's id, as its descriptor gives it.
    pub fn store_id(&self) -> [u8; 16] {
        self.store_id
    }

    /// Before the first refresh: starts the reader at the segment after sealed segment `file_id` of `generation`,
    /// passing over it and every segment before it, as over a torn prefix (an unreadable segment, Q-7645), for its
    /// lookups too (Q-11700); returns the last position passed over. `None`, changing nothing, when that is not the
    /// mark's generation, there is no later segment, one the manifest lists is absent before it (an id never used is
    /// none) or its header cannot be read.
    pub fn start_past(
        &mut self,
        generation: u32,
        file_id: u64,
    ) -> Result<Option<Position>, ReaderError> {
        let after = self.follow_past(generation, file_id)?;
        if let Some(after) = after {
            self.past = Some((generation, file_id));
            self.past_through = after.sequence;
            self.caches.drop_slots();
        }
        Ok(after)
    }

    /// [`LogReader::start_past`] for the refreshes alone.
    fn follow_past(
        &mut self,
        generation: u32,
        file_id: u64,
    ) -> Result<Option<Position>, ReaderError> {
        if self.view.generation.is_some() || self.view.taken != Position::default() {
            return Ok(None);
        }
        let mark = self.read_mark()?;
        if generation != mark.generation || file_id >= mark.file_id {
            return Ok(None);
        }
        let Some((found, f)) = self.next_present(file_id, &mark)? else {
            return Ok(None);
        };
        let next = found.file_id;
        if next > file_id + 1 {
            let (bytes, m) = self.manifest_now()?;
            let listed = listed_segments(&bytes, &m);
            let absent = (generation, file_id + 1)..(generation, next);
            if listed.range(absent).next().is_some() {
                return Ok(None);
            }
        }
        // An invalid header answers `None` here, as documented, not the search's error (Q-10842).
        let Some(base) = self.segment_base(found, &*f)? else {
            return Ok(None);
        };
        let after = Position {
            generation: mark.generation,
            sequence: base - 1,
        };
        self.view = View {
            generation: Some(mark.generation),
            file_id: next,
            segment_generation: mark.generation,
            taken: after,
            floor: after,
            ..View::default()
        };
        Ok(Some(after))
    }

    /// Starts the refreshes, as [`LogReader::start_past`], past segment `file_id`, which is gone, and every one gone
    /// after it. A lookup still answers from the segments below them, and judges the hole.
    pub fn start_past_gone(
        &mut self,
        generation: u32,
        file_id: u64,
    ) -> Result<Option<GoneRun>, ReaderError> {
        let mark = self.read_mark()?;
        if generation != mark.generation {
            return Ok(None);
        }
        let Some((next, _)) = self.next_present(file_id, &mark)? else {
            return Ok(None);
        };
        let last = next.file_id - 1;
        let Some(through) = self.follow_past(generation, last)? else {
            return Ok(None);
        };
        let first = self.end_below(generation, file_id)?.saturating_add(1);
        Ok(Some(GoneRun {
            file_id: last,
            first: Position {
                generation,
                sequence: first,
            },
            last: through,
        }))
    }

    /// The last position of the highest segment of `generation` present below `file_id`, or the one before its base
    /// where its end does not read; 0 with none.
    fn end_below(&self, generation: u32, file_id: u64) -> Result<u64, ReaderError> {
        let names = self.cfg.fs.read_dir(&self.log_dir);
        let below = names
            .map_err(io_err(&self.log_dir))?
            .into_iter()
            .filter_map(|e| SegmentName::parse(&e.name))
            .filter(|n| n.generation == generation && n.file_id < file_id)
            .max_by_key(|n| n.file_id);
        let Some(n) = below else {
            return Ok(0);
        };
        if let Some(last) = self.sealed_last(n)? {
            return Ok(last);
        }
        let base = self.base_held(n)?;
        Ok(base.map_or(0, |b| b.saturating_sub(1)))
    }
}
