//! The losses inside the local sealed segments, for a manifest rebuild to record again (`spec.md` §7 step 3,
//! Q-10030): the log's start walks only the segments above the last sealed one, so a loss inside a sealed segment
//! whose own record is corrupt is found nowhere else. Reads each segment whole; never writes.

use std::io;
use std::path::Path;

use kvik_files::desc::kind;
use kvik_files::rebuild::{FoundLoss, LocalFile, Place};
use kvik_log::batch::SegmentIdentity;
use kvik_log::content::BatchContent;
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::header::HEADER_LEN;
use kvik_log::manifest::LossCause;
use kvik_log::name::SegmentName;
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::store::LOG_DIR;

use super::super::compact::read_whole;

/// The positions missing between the batches of each local sealed segment, by the log start's rules for a kept
/// batch (rule 2 gaps and recovery-entry gaps).
pub(crate) fn sealed_losses(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    files: &[LocalFile],
) -> io::Result<Vec<FoundLoss>> {
    let mut out = Vec::new();
    for f in files {
        let d = &f.description;
        let Some(((g, base), _)) = d
            .range
            .filter(|_| d.kind == kind::LOG_SEGMENT && f.place == Place::Hot)
        else {
            continue;
        };
        let name = SegmentName {
            generation: d.generation,
            file_id: d.file_id,
            sealed: true,
        };
        let bytes =
            read_whole(&*fs.open(&dir.join(LOG_DIR).join(name.to_string()), OpenMode::Read)?)?;
        let id = SegmentIdentity {
            store_id,
            file_id: d.file_id,
            generation: d.generation,
        };
        // The local scan verified this file's checksum; a refusal here leaves it to the log's own checks.
        let Ok(report) = scan(&bytes, &id, ScanLimit::End) else {
            continue;
        };
        let kept: Vec<Kept> = report
            .batches
            .iter()
            .map(|b| Kept {
                first: b.commit.first_sequence,
                last: b.commit.last_sequence,
                offset: b.offset,
                end: b.end(),
                commit_time: b.commit.commit_time,
                // A recovery entry is alone in its batch (A.6).
                after: (b.entry_count() == 1)
                    .then(|| BatchContent::decode(b).ok())
                    .flatten()
                    .and_then(|x| x.recovery().map(|r| r.after)),
            })
            .collect();
        out.extend(gaps(base, &kept).into_iter().map(|l| FoundLoss {
            first: (g, l.first),
            last: (g, l.last),
            file_id: d.file_id,
            offset: l.offset,
            length: l.length,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: l.time_before,
            time_after: Some(l.time_after),
            cause: Some(l.cause),
        }));
    }
    Ok(out)
}

/// A batch kept in a segment, as the walk reads it.
#[derive(Clone, Copy, Debug)]
struct Kept {
    first: u64,
    last: u64,
    offset: u64,
    end: u64,
    commit_time: i64,
    /// `after` of the recovery entry the batch holds, if it holds one.
    after: Option<u64>,
}

/// A run of missing positions in one segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Gap {
    first: u64,
    last: u64,
    offset: u64,
    length: u64,
    cause: LossCause,
    time_before: Option<i64>,
    time_after: i64,
}

/// The positions from `base` that `kept` (in file order) does not hold, by the log start's walk.
fn gaps(base: u64, kept: &[Kept]) -> Vec<Gap> {
    let mut out = Vec::new();
    let mut e = base;
    let mut prev: Option<&Kept> = None;
    for b in kept {
        let from = prev.map_or(HEADER_LEN as u64, |p| p.end);
        let time_before = prev.map(|p| p.commit_time);
        let gap = |first, last, offset, length, cause| Gap {
            first,
            last,
            offset,
            length,
            cause,
            time_before,
            time_after: b.commit_time,
        };
        let mut gap_to = b.first;
        if let Some(after) = b.after {
            // Positions between K and F were recorded by the start that wrote the entry.
            if after + 1 < b.first {
                out.push(gap(
                    after + 1,
                    b.first - 1,
                    b.offset,
                    0,
                    LossCause::TruncatedTail,
                ));
            }
            gap_to = after + 1;
        }
        if gap_to > e {
            out.push(gap(
                e,
                gap_to - 1,
                from,
                b.offset - from,
                LossCause::Corruption,
            ));
        }
        e = b.last + 1;
        prev = Some(b);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(first: u64, last: u64, offset: u64, after: Option<u64>) -> Kept {
        Kept {
            first,
            last,
            offset,
            end: offset + 100,
            commit_time: first as i64,
            after,
        }
    }

    #[test]
    fn positions_below_the_first_kept_batch_are_lost_from_the_segment_base() {
        let got = gaps(5, &[batch(7, 8, 300, None)]);
        assert_eq!(
            got,
            [Gap {
                first: 5,
                last: 6,
                offset: HEADER_LEN as u64,
                length: 300 - HEADER_LEN as u64,
                cause: LossCause::Corruption,
                time_before: None,
                time_after: 7,
            }]
        );
    }

    #[test]
    fn a_recovery_entry_over_a_corrupt_gap_splits_it_at_its_after() {
        // Kept 1, then 2 corrupt, 3 voided by the entry at 4 whose `after` is 2.
        let got = gaps(1, &[batch(1, 1, 64, None), batch(4, 4, 600, Some(2))]);
        let spans: Vec<_> = got.iter().map(|g| (g.first, g.last, g.cause)).collect();
        assert_eq!(
            spans,
            [
                (3, 3, LossCause::TruncatedTail),
                (2, 2, LossCause::Corruption)
            ]
        );
        assert_eq!((got[1].offset, got[1].length), (164, 600 - 164));
        assert_eq!((got[0].offset, got[0].length), (600, 0));
    }

    #[test]
    fn contiguous_batches_and_an_entry_that_voids_nothing_lose_nothing() {
        let got = gaps(1, &[batch(1, 2, 64, None), batch(3, 3, 300, Some(2))]);
        assert!(got.is_empty(), "{got:?}");
    }
}
