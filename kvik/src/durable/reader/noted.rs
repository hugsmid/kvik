//! What a reader's lookups say of the losses recorded or found: a range whose facts they return reads whole (Q-13775).

use std::cell::Cell;

use kvik_log::reader::FoundFact;

use super::DurableReader;
use crate::durable::read::view::View;

impl DurableReader {
    /// Notes the lost ranges that `facts`, a whole answer of the log at `v`'s cut, show to read whole: the segment of
    /// each not noted yet is scanned once more, for all its batches (Q-13856). `cleared`: the latch's `held_cleared`
    /// before the lookup. The answer stands whatever that scan meets, but a fact it does not show to read whole is
    /// doubted, so that no root of the tree job holds it.
    pub(super) fn note_read(&self, v: &View, facts: &[FoundFact], cleared: u64) {
        let recorded = v.lost_ranges();
        let served = |p| v.chunks().compacted(p);
        for (range, row) in self.latch.unread(recorded, facts, served) {
            let met = Cell::new(false);
            let batches = self.with_lookups(v, |r, lost| {
                r.whole_batches(range.file_id, range.first, range.last, &|f, a, z| {
                    met.set(met.get() || (a < range.bytes.end && range.bytes.start < z));
                    lost(f, a, z);
                })
            });
            let Ok(batches) = batches else {
                self.latch.doubt();
                continue;
            };
            // A fact no batch covers beside a region met there may have been lost since the lookup.
            let row = (!met.get()).then_some(row);
            self.latch
                .read_range(recorded, &range, &batches, row, cleared);
            let inside = |p| range.first <= p && p <= range.last && !served(p);
            let covered = |p| batches.iter().any(|b| b.first <= p && p <= b.last);
            let mut facts = facts.iter().map(|f| f.position);
            if met.get() && facts.any(|p| inside(p) && !covered(p)) {
                self.latch.doubt();
            }
        }
    }
}
