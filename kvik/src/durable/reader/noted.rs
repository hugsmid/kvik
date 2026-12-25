//! What a reader's lookups say of the recorded losses: a range whose facts they return reads whole (Q-13775).

use std::cell::Cell;

use kvik_log::reader::FoundFact;

use super::DurableReader;
use super::take::record_pos;
use crate::durable::read::view::View;

impl DurableReader {
    /// Notes the recorded ranges that `facts`, a whole answer of the log at `v`'s cut, show to read whole: the segment of
    /// each not noted yet is scanned once more, for all its batches (Q-13856). `cleared`: the latch's `held_cleared`
    /// before the lookup. The answer stands whatever that scan meets.
    pub(super) fn note_read(&self, v: &View, facts: &[FoundFact], cleared: u64) {
        let recorded = v.lost_ranges();
        let served = |p| v.chunks().compacted(p);
        for (range, row) in self.latch.unread(recorded, facts, served) {
            let end = range.offset.saturating_add(range.length);
            let met = Cell::new(false);
            let batches = self.with_lookups(v, |r, lost| {
                let (first, last) = (record_pos(range.first), record_pos(range.last));
                r.whole_batches(range.file_id, first, last, &|f, a, z| {
                    met.set(met.get() || (a < end && range.offset < z));
                    lost(f, a, z);
                })
            });
            // A row no batch covers beside a region met there may have been lost since the lookup.
            let row = (!met.get()).then_some(row);
            if let Ok(batches) = batches {
                self.latch
                    .read_range(recorded, &range, &batches, row, cleared);
            }
        }
    }
}
