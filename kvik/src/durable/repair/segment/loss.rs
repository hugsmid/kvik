//! The positions a damaged sealed segment lost, taken from the batches the scan kept and the catalogue's range,
//! and the examination's half of recording them.

use std::collections::BTreeSet;
use std::sync::Arc;

use kvik_files::desc::FileRef;
use kvik_log::body::IndexRecord;
use kvik_log::header::HEADER_LEN;
use kvik_log::manifest::{LossCause, RecordPosition};
use kvik_log::mark::ResetStamp;
use kvik_log::scan::{LossCause as ScanCause, ScanReport, Tail};

use super::hole::ranges::{Ranges, within};
use crate::durable::repair::driver::SeriesSpans;
use crate::{SeriesId, Timestamp};

/// A segment's description range.
pub(crate) type Range = (RecordPosition, RecordPosition);

/// A run of lost positions of one segment, with the bytes no kept batch holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LostSpan {
    pub(crate) first: u64,
    pub(crate) last: u64,
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) cause: LossCause,
    pub(crate) time_before: Option<i64>,
    pub(crate) time_after: Option<i64>,
}

impl LostSpan {
    /// The parts that `missing` holds, each with its bytes: a record names no position another file holds.
    pub(crate) fn clip(&self, missing: &Ranges) -> Vec<LostSpan> {
        within(missing, &[(self.first, self.last)])
            .into_iter()
            .map(|(first, last)| LostSpan {
                first,
                last,
                ..*self
            })
            .collect()
    }
}

pub(crate) fn positions(spans: &[LostSpan]) -> Ranges {
    spans.iter().map(|s| (s.first, s.last)).collect()
}

/// The spans of `range` that no batch of `report` holds, `len` being the file's length. The trailer bounds bytes,
/// never positions: it may be the damaged part. Missing positions with no bytes between their
/// neighbours are a recovery entry's gap, which the start that wrote it recorded; past the last batch of a file with no
/// seal blocks they are a cut, lost with no bytes (Q-12739).
pub(crate) fn spans(report: &ScanReport<'_>, len: u64, range: Range) -> Vec<LostSpan> {
    let (first, last) = (range.0.1, range.1.1);
    let bytes_end = report.seal.as_ref().map_or(len, |s| s.start);
    let mut out = Vec::new();
    let mut next = first;
    let mut from = HEADER_LEN as u64;
    let mut time_before = None;
    let mut push = |a: u64, z: u64, start: u64, end: u64, before, after: Option<i64>| {
        let cut = report.seal.is_none() && after.is_none();
        if a <= z && (start < end || cut) {
            out.push(LostSpan {
                first: a,
                last: z,
                start,
                end,
                cause: cause(report, start, end),
                time_before: before,
                time_after: after,
            });
        }
    };
    for b in &report.batches {
        let c = &b.commit;
        if let Some(z) = c.first_sequence.checked_sub(1) {
            let after = Some(c.commit_time);
            push(next, z.min(last), from, b.offset, time_before, after);
        }
        next = next.max(c.last_sequence.saturating_add(1));
        from = b.end();
        time_before = Some(c.commit_time);
    }
    // A file cut inside its header ends before `from`.
    push(
        next,
        last,
        from.min(bytes_end),
        bytes_end,
        time_before,
        None,
    );
    out
}

/// Each series of the segment with its span of `t`, from the index of `report` (Q-10258): `None` unless its seal
/// counted every position of `range`, as the index of one sealed over a loss leaves out what was lost already.
pub(crate) fn series(report: &ScanReport<'_>, range: Range) -> Option<SeriesSpans> {
    let seal = report.seal.as_ref()?;
    let index = seal.index.as_ref()?.as_ref()?;
    let t = &seal.trailer;
    let (first, last) = (range.0.1, range.1.1);
    let whole = (t.first_sequence, t.last_sequence) == (first, last)
        && last.checked_sub(first)?.checked_add(1) == Some(t.entry_count);
    let of = |r: &IndexRecord| {
        (
            SeriesId(r.series_id),
            Timestamp(r.min_t),
            Timestamp(r.max_t),
        )
    };
    whole.then(|| Arc::new(index.records.iter().map(of).collect()))
}

/// The cause the scan gave the first damage in `start..end`.
fn cause(report: &ScanReport<'_>, start: u64, end: u64) -> LossCause {
    let region = report
        .regions
        .iter()
        .find(|r| r.start < end && start < r.end)
        .map(|r| r.cause);
    let tail = match &report.tail {
        Some(Tail::Torn {
            start: a, cause, ..
        }) if *a < end => Some(*cause),
        _ => None,
    };
    match region.or(tail) {
        Some(ScanCause::InvalidContent) => LossCause::InvalidContent,
        Some(ScanCause::Corruption) | None => LossCause::Corruption,
    }
}

/// What the catalogue is asked to record of one examined segment.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SegmentLoss<'a> {
    pub(crate) file_id: u64,
    pub(crate) generation: u32,
    pub(crate) range: Option<Range>,
    pub(crate) hash: [u8; 32],
    pub(crate) spans: &'a [LostSpan],
    /// What the segment held, if its index says.
    pub(crate) series: Option<&'a SeriesSpans>,
}

/// What every record of this process run says of the start that wrote it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Recorder {
    pub(crate) boot_id: [u8; 16],
    pub(crate) stamp: Option<ResetStamp>,
}

/// What came of recording a segment's lost spans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LossOutcome {
    /// This many records were appended.
    Recorded(usize),
    /// A copy of the segment (I-9), or of a damaged compacted file that holds its facts, may still come.
    MayCome,
    /// Live compacted files hold every fact of the segment (I-16).
    Covered,
    /// The catalogue no longer lists the segment as examined.
    Conflict,
    /// Every span's positions and bytes are recorded already.
    Nothing,
}

/// The compacted files marked in this process run, which cover nothing.
pub(crate) type Marked = BTreeSet<FileRef>;
