//! The batches of a segment that read whole now, by position and place, for a caller that keeps which recorded losses
//! read whole again (`spec.md` §5.6, Q-13775).

use super::*;

/// A complete batch of a segment ([`LogReader::whole_batches`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WholeBatch {
    /// The segment.
    pub file_id: u64,
    /// The batch's offset in it.
    pub offset: u64,
    /// The first position.
    pub first: Position,
    /// The last position that stands: a recovery entry of the segment may void those after it.
    pub last: Position,
}

impl LogReader {
    /// The complete batches of segment `file_id`, up to the durable mark, that reach `first..=last`, in file order; none
    /// if the segment is gone or cannot be read. The segment is scanned anew, whatever lookups kept of it, and `met` is
    /// told of each invalid region in it. Fails only when the mark cannot be read.
    pub fn whole_batches(
        &mut self,
        file_id: u64,
        first: Position,
        last: Position,
        met: &dyn Fn(u64, u64, u64),
    ) -> Result<Vec<WholeBatch>, ReaderError> {
        let mark = self.read_mark()?;
        self.caches.keep_maps_under(mark.stamp, mark.generation);
        if file_id > mark.file_id {
            return Ok(Vec::new());
        }
        let limit = if file_id == mark.file_id {
            ScanLimit::Mark(mark.offset)
        } else {
            ScanLimit::End
        };
        let name = SegmentName {
            generation: mark.generation,
            file_id,
            sealed: file_id < mark.file_id,
        };
        let aside = self.cfg.set_aside.clone();
        let query = Query {
            by_series: BySeries::new(BTreeMap::new()),
            ranges: Vec::new(),
            generation: mark.generation,
            last_sequence: mark.last_sequence,
            mark_file: mark.file_id,
            planned_end: None,
            // A region says nothing of the batches beside it.
            lost: &|f, a, z| {
                met(f, a, z);
                true
            },
            budget: &Budget::new(0),
            above: None,
            upto: None,
            aside: &aside,
        };
        self.caches.take_map(file_id);
        let mut out = Vec::new();
        if self
            .lookup_segment(name, limit, &query, &mut Vec::new())
            .whole
        {
            let at = |s: &Span, sequence| Position {
                generation: s.generation,
                sequence,
            };
            out = self
                .caches
                .standing(file_id, &query)
                .map(|(s, kept)| WholeBatch {
                    file_id,
                    offset: s.offset,
                    first: at(s, s.first),
                    last: at(s, kept),
                })
                .filter(|b| b.first <= last && first <= b.last)
                .collect();
        }
        self.caches.trim();
        Ok(out)
    }
}
