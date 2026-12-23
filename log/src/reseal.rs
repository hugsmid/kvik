//! The plan that re-seals a sealed segment over its recorded losses (self-repair design, Amendment 2, A2.2): the
//! complete batches the scan verifies stay at their offsets, every other byte past the header up to the last of them
//! becomes zero, and new seal blocks follow it, as a start seals an unsealed segment holding the same batches (IG-7).
//! The plan reads; writing the file is the caller's.

use std::collections::HashMap;

use crate::batch::SegmentIdentity;
use crate::crc::Crc32c;
use crate::entries::IntervalLength;
use crate::error::{EncodeError, FormatError};
use crate::header::HEADER_LEN;
use crate::scan::{HeaderState, nonzero_end, scan_ignoring_seal};
use crate::segment::{SealSummary, encode_seal_streamed};
use crate::writer::seg_index::SealCount;

/// A complete batch the plan keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeptBatch {
    /// File offset of its first block header.
    pub offset: u64,
    /// File offset just past its commit block.
    pub end: u64,
    /// Its first sequence.
    pub first_sequence: u64,
    /// Its last sequence.
    pub last_sequence: u64,
}

/// The re-sealed file of one segment (A2.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// The kept batches, `V`, in offset order.
    pub batches: Vec<KeptBatch>,
    /// Just past the last kept batch: where the seal blocks go.
    pub end: u64,
    /// The spans `[start, end)` past the header and before `end` that lie in no kept batch, written as zeros.
    pub zeroed: Vec<(u64, u64)>,
    /// What the new trailer says.
    pub summary: SealSummary,
    /// The segment index block, the trailer block and the end marker, written at `end`.
    pub seal: Vec<u8>,
}

/// Why a segment has no plan.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PlanError {
    /// The file header is not valid: not rebuilt (Q-10916).
    #[error("the segment's file header is not valid")]
    Header,
    /// No complete batch verifies: not re-sealed under the present format (Q-10912).
    #[error("no complete batch verifies")]
    NoBatch,
    /// A batch the scan kept did not decode (a defence: the scan keeps a batch only once its bodies decoded).
    #[error("the batch at offset {0} did not decode")]
    Content(u64),
    /// The scan refused the file.
    #[error(transparent)]
    Format(#[from] FormatError),
    /// The seal blocks could not be encoded.
    #[error(transparent)]
    Encode(#[from] EncodeError),
}

/// Zeros fed to the checksum a piece at a time.
const ZEROS: [u8; 4096] = [0; 4096];

/// The plan for `bytes`, a sealed segment as read from the device; an interval series' facts reach by `intervals`,
/// any other's by `t` (A.8, Q-10918). Any seal blocks in `bytes` are read as bytes, never as inputs.
pub fn plan(
    bytes: &[u8],
    id: &SegmentIdentity,
    intervals: &HashMap<u32, IntervalLength>,
) -> Result<Plan, PlanError> {
    let (report, contents) = scan_ignoring_seal(bytes, id, nonzero_end(bytes))?;
    if !matches!(report.header, HeaderState::Valid(_)) {
        return Err(PlanError::Header);
    }
    let mut count = SealCount::without_lists();
    let mut batches = Vec::with_capacity(report.batches.len());
    for (b, content) in report.batches.iter().zip(contents) {
        let content = content.ok_or(PlanError::Content(b.offset))?;
        count.add(
            &content,
            b.commit.commit_time,
            b.commit.first_sequence,
            intervals,
        );
        batches.push(KeptBatch {
            offset: b.offset,
            end: b.end(),
            first_sequence: b.commit.first_sequence,
            last_sequence: b.commit.last_sequence,
        });
    }
    let summary = count.summary.ok_or(PlanError::NoBatch)?;
    let end = batches.last().map_or(HEADER_LEN as u64, |b| b.end);
    let mut zeroed = Vec::new();
    let mut at = HEADER_LEN as u64;
    for b in &batches {
        if b.offset > at {
            zeroed.push((at, b.offset));
        }
        at = b.end;
    }
    let mut crc = Crc32c::new();
    let mut from = 0u64;
    for &(z0, z1) in &zeroed {
        crc.update(&bytes[from as usize..z0 as usize]);
        let mut n = z1 - z0;
        while n > 0 {
            let k = n.min(ZEROS.len() as u64);
            crc.update(&ZEROS[..k as usize]);
            n -= k;
        }
        from = z1;
    }
    crc.update(&bytes[from as usize..end as usize]);
    let index = crate::body::SegmentIndex {
        flags: count.index_flags(),
        records: count.index.into_records(),
    };
    let seal = encode_seal_streamed(crc, end, &summary, &index, None)?;
    Ok(Plan {
        batches,
        end,
        zeroed,
        summary,
        seal,
    })
}

impl Plan {
    /// The rebuilt file's length: the end marker's end. It may be shorter than the old file.
    pub fn len(&self) -> u64 {
        self.end + self.seal.len() as u64
    }

    /// Never empty: a plan holds a batch and its seal blocks.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Fills `buf` with the rebuilt file's bytes from offset `at`, taking kept bytes from `old`, the file the plan
    /// was made from; so the file is written in pieces. Returns how many bytes were filled: fewer than `buf.len()`
    /// only at the end.
    pub fn read_at(&self, old: &[u8], at: u64, buf: &mut [u8]) -> usize {
        let len = self.len();
        if at >= len {
            return 0;
        }
        let n = usize::try_from(len - at).map_or(buf.len(), |r| r.min(buf.len()));
        let (body, seal) =
            buf[..n].split_at_mut(self.end.saturating_sub(at).min(n as u64) as usize);
        if !body.is_empty() {
            let to = at + body.len() as u64;
            body.copy_from_slice(&old[at as usize..to as usize]);
            let first = self.zeroed.partition_point(|z| z.1 <= at);
            for &(a, z) in self.zeroed[first..].iter().take_while(|s| s.0 < to) {
                body[(a.max(at) - at) as usize..(z.min(to) - at) as usize].fill(0);
            }
        }
        if !seal.is_empty() {
            let from = (at.max(self.end) - self.end) as usize;
            seal.copy_from_slice(&self.seal[from..from + seal.len()]);
        }
        n
    }

    /// The rebuilt file whole.
    pub fn bytes(&self, old: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; self.len() as usize];
        let mut from = 0u64;
        for &(a, z) in &self.zeroed {
            out[from as usize..a as usize].copy_from_slice(&old[from as usize..a as usize]);
            from = z;
        }
        out[from as usize..self.end as usize]
            .copy_from_slice(&old[from as usize..self.end as usize]);
        out[self.end as usize..].copy_from_slice(&self.seal);
        out
    }
}

#[cfg(test)]
#[path = "reseal_tests.rs"]
mod tests;
