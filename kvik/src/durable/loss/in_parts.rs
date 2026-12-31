//! A scan of the log read in parts, for what the nodes of a tree leave out: the batches of one lost range are noted in
//! one change, or a range cut by the end of a part would change the answer, and cost a discard, twice.

use kvik_log::manifest::LostRange;
use kvik_log::reader::{ReadEvent, WholeBatch};
use kvik_log::writer::Position as LogPos;

use super::Latch;

/// The batches of the lost range the scan is in.
#[derive(Debug, Default)]
pub(crate) struct InParts {
    batches: Vec<WholeBatch>,
    /// The last position of the ranges they reach.
    end: LogPos,
    /// [`Latch::held_cleared`] when the first was read.
    cleared: u64,
}

impl InParts {
    /// Takes the events of the scan's next part, in log order, and notes in `latch` the batches of each range of the log,
    /// in `recorded` or found lost, that it has passed: they read whole.
    pub(crate) fn take(&mut self, latch: &Latch, recorded: &[LostRange], events: &[ReadEvent]) {
        if events.is_empty() {
            return;
        }
        let lost = latch.lost_spans(recorded);
        for e in events {
            let ReadEvent::Batch(b) = e else { continue };
            if !self.batches.is_empty() && b.first > self.end {
                self.end(latch, recorded);
            }
            let Some(end) = lost.end_over(b.first, b.last) else {
                continue;
            };
            if self.batches.is_empty() {
                self.cleared = latch.held_cleared();
                self.end = end;
            }
            self.end = self.end.max(end);
            self.batches.push(WholeBatch {
                file_id: b.file_id,
                offset: b.offset,
                first: b.first,
                last: b.last,
            });
            if b.last >= self.end {
                self.end(latch, recorded);
            }
        }
    }

    /// Notes what is left: the scan has ended.
    pub(crate) fn end(&mut self, latch: &Latch, recorded: &[LostRange]) {
        let batches = std::mem::take(&mut self.batches);
        if !batches.is_empty() {
            latch.hold_whole(recorded, &batches, self.cleared);
        }
    }
}

impl Latch {
    /// Notes the batches of `events` that reach a range of the log in `recorded`, the manifest's, or found lost: they
    /// read whole. For a scan whose parts nothing compares nodes between.
    pub(crate) fn read_events(&self, recorded: &[LostRange], events: &[ReadEvent]) {
        let mut scan = InParts::default();
        scan.take(self, recorded, events);
        scan.end(self, recorded);
    }
}

#[cfg(test)]
mod tests;
