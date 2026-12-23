//! The manifest as the examination and the rebuild see it.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileRef, kind};

use super::super::copy::{Attachment, CopyAnswer, CopyOracle, Oracle};
use super::super::driver::RepairDriver;
use super::Listed;
use super::loss::{LossOutcome, Recorder, SegmentLoss};
use crate::durable::loss::Latch;
use crate::durable::manifest::Driver;
use crate::durable::scrub::SlotSource;

/// The catalogue as the examination sees it; `None` while the slot is driven.
pub(crate) trait Segments: Send {
    /// Segment `file_id` if listed, live, sealed and on hot; `Some(None)` if not.
    fn segment(&mut self, file_id: u64) -> Option<Option<Listed>>;
    /// Appends a `0x26` reason 1 naming the segment if it is still listed with `hash` and no uncleared record names
    /// it: whether one was appended, or why the append failed.
    fn quarantine(
        &mut self,
        file_id: u64,
        hash: [u8; 32],
        now: i64,
    ) -> Option<Result<bool, String>>;
    /// Records the lost spans of `l`; `ask_copy` where a copy, if one may come, holds other bytes than the file (I-9).
    fn record_loss(
        &mut self,
        l: &SegmentLoss<'_>,
        ask_copy: bool,
        now: i64,
    ) -> Option<Result<LossOutcome, String>>;
    /// The listed, live segments on hot an uncleared record says are damaged there, and those a loss names.
    fn findings(&mut self) -> Option<Left>;
    /// The manifest, for the rebuild's re-check and record; `None` while the slot is driven.
    fn drive(&mut self) -> Option<Driver>;
    /// Whether a copy of `file_id` may still come from the backup.
    fn may_come(&self, c: &Catalogue, file_id: u64, now: i64) -> bool;
}

/// The segments earlier runs left something of.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Left {
    pub(crate) findings: BTreeSet<u64>,
    pub(crate) losses: BTreeSet<u64>,
}

/// The slot's catalogue plus whether a backup is attached in this run (A1.3 step 1).
#[derive(Clone)]
pub(crate) struct SlotSegments {
    pub(crate) slot: SlotSource,
    pub(crate) attached: Arc<crate::durable::backup::Gauge>,
    pub(crate) latch: Arc<Latch>,
    pub(crate) by: Recorder,
    pub(crate) driver: Arc<RepairDriver>,
}

impl SlotSegments {
    fn oracle(&self, c: &Catalogue) -> Oracle<'_> {
        Oracle {
            attachment: Attachment::of(c, self.attached.attached.load(Ordering::SeqCst)),
            answers: &self.attached.answers,
        }
    }
}

impl Segments for SlotSegments {
    fn segment(&mut self, file_id: u64) -> Option<Option<Listed>> {
        let d = self.drive()?;
        let e = crate::durable::manifest::segment_loss::listed(d.appender().catalogue(), file_id);
        Some(e.map(|e| Listed::of(&e.description)))
    }

    fn quarantine(
        &mut self,
        file_id: u64,
        hash: [u8; 32],
        now: i64,
    ) -> Option<Result<bool, String>> {
        let mut d = self.slot.0.get()?.drive().ok()?;
        Some(
            d.quarantine_segment(file_id, hash, now)
                .map(|e| e.is_some())
                .map_err(|e| e.to_string()),
        )
    }

    fn record_loss(
        &mut self,
        l: &SegmentLoss<'_>,
        ask_copy: bool,
        now: i64,
    ) -> Option<Result<LossOutcome, String>> {
        let mut d = self.slot.0.get()?.drive().ok()?;
        // Asked under the drive of the append (I-9).
        let oracle = self.oracle(d.appender().catalogue());
        let copy = ask_copy.then_some(&oracle as &dyn CopyOracle);
        let marked = crate::durable::compact::job::release_holds(&self.latch);
        let r = d.record_segment_loss(l, copy, marked, self.by, now);
        if let (Ok(LossOutcome::Recorded(_) | LossOutcome::Nothing), Some(s), Some(range)) =
            (&r, l.series, l.range)
        {
            self.driver
                .note_series(d.appender().catalogue(), range, l.spans, s);
        }
        Some(r.map_err(|e| e.to_string()))
    }

    fn findings(&mut self) -> Option<Left> {
        use crate::durable::manifest::{findings, segment_loss::named_by_losses};
        let d = self.drive()?;
        let c = d.appender().catalogue();
        Some(Left {
            findings: findings(c).map(|e| e.description.file_id).collect(),
            losses: named_by_losses(c).map(|e| e.description.file_id).collect(),
        })
    }

    fn drive(&mut self) -> Option<Driver> {
        self.slot.0.get()?.drive().ok()
    }

    fn may_come(&self, c: &Catalogue, file_id: u64, now: i64) -> bool {
        let file = FileRef {
            kind: kind::LOG_SEGMENT,
            file_id,
        };
        self.oracle(c).answer(file, now) == CopyAnswer::MayCome
    }
}
