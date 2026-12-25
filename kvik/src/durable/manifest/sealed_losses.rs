//! The losses inside the local sealed segments, for a manifest rebuild to record again (`spec.md` §7 step 3,
//! Q-10030): the log's start walks only the segments above the last sealed one, so a loss inside a sealed segment
//! whose own record is corrupt is found nowhere else. Reads each segment whole; never writes.

use std::io;
use std::path::Path;

use kvik_files::desc::{FileDescription, kind};
use kvik_files::rebuild::{FoundLoss, LocalFile, Place};
use kvik_log::batch::SegmentIdentity;
use kvik_log::content::BatchContent;
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::header::{FileHeader, HEADER_LEN};
use kvik_log::manifest::LossCause;
use kvik_log::name::SegmentName;
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::store::LOG_DIR;

use super::super::compact::read_whole;
use super::local_scan::QUARANTINE_DIR;

/// The positions missing in and between the local sealed segments, by the log start's walk over a kept batch (rule
/// 2 gaps, segment bases and recovery-entry gaps), carried from one segment to the next as the start carries it.
pub(crate) fn sealed_losses(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    files: &[LocalFile],
) -> io::Result<Vec<FoundLoss>> {
    let mut hot: Vec<&FileDescription> = files
        .iter()
        .filter(|f| f.place == Place::Hot)
        .map(|f| &f.description)
        .filter(|d| d.kind == kind::LOG_SEGMENT && d.range.is_some())
        .collect();
    hot.sort_by_key(|d| (d.generation, d.file_id));
    let named = segment_names(fs, dir)?;
    let mut out = Vec::new();
    let mut walk: Option<(u32, u64, Walk)> = None;
    for d in hot {
        let name = SegmentName {
            generation: d.generation,
            file_id: d.file_id,
            sealed: true,
        };
        let bytes = read_whole(
            &*fs.open(&dir.join(LOG_DIR).join(name.to_string()), OpenMode::Read)?,
            kvik_log::reader::MAX_SEGMENT_FILE,
        )?;
        let id = SegmentIdentity {
            store_id,
            file_id: d.file_id,
            generation: d.generation,
        };
        // The local scan verified this file's checksum; a refusal here leaves it to the log's own checks. The file
        // is still named, so the walk does not carry across it.
        let Ok(report) = scan(&bytes, &id, ScanLimit::End) else {
            continue;
        };
        let base = FileHeader::decode(&bytes)
            .map(|h| h.base_sequence)
            .filter(|&b| b >= 1);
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
        // Released segments are all below the local ones (release item 6), so only a segment file still named
        // between two local ones can hold positions between them (Q-10880).
        let carried = walk
            .filter(|&(g, f, _)| {
                g == d.generation
                    && !named
                        .iter()
                        .any(|n| n.generation == g && (f + 1..d.file_id).contains(&n.file_id))
            })
            .map(|w| w.2);
        let (found, next) = gaps(carried, base, &kept);
        out.extend(found.into_iter().map(|l| restated(d, l)));
        walk = next.map(|w| (d.generation, d.file_id, w));
    }
    Ok(out)
}

/// Every segment named in `log/` or `quarantine/`, sealed or not.
fn segment_names(fs: &dyn Fs, dir: &Path) -> io::Result<Vec<SegmentName>> {
    let mut out = Vec::new();
    for sub in [LOG_DIR, QUARANTINE_DIR] {
        match fs.read_dir(&dir.join(sub)) {
            Ok(e) => out.extend(e.iter().filter_map(|e| SegmentName::parse(&e.name))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// The loss `l` found in segment `d`, as the rebuild records it again (boot id and id floor zero, Q-10060).
fn restated(d: &FileDescription, l: Gap) -> FoundLoss {
    FoundLoss {
        first: (d.generation, l.first),
        last: (d.generation, l.last),
        file_id: d.file_id,
        offset: l.offset,
        length: l.length,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: l.time_before,
        time_after: l.time_after,
        cause: Some(l.cause),
    }
}

/// Where the walk stands after a segment: the next position expected and the last kept batch's commit time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Walk {
    next: u64,
    time: Option<i64>,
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
    time_after: Option<i64>,
}

/// The positions `kept` (in file order) does not hold, from `walk` (the previous segment's) or else the segment's
/// `base`, by the log start's walk (`log/src/writer/recovery.rs` `plan`).
fn gaps(walk: Option<Walk>, base: Option<u64>, kept: &[Kept]) -> (Vec<Gap>, Option<Walk>) {
    let mut out = Vec::new();
    let base = base.or(kept.first().map(|k| k.first));
    let Some(mut e) = walk.map(|w| w.next).or(base) else {
        return (out, walk);
    };
    // A.4, rule 2; a segment that opens with a recovery entry has its gap checked by the entry.
    if let Some(b) = base.filter(|_| kept.first().is_none_or(|k| k.after.is_none())) {
        if b > e {
            out.push(Gap {
                first: e,
                last: b - 1,
                offset: HEADER_LEN as u64,
                length: 0,
                cause: LossCause::Corruption,
                time_before: walk.and_then(|w| w.time),
                time_after: None,
            });
        }
        e = e.max(b);
    }
    // The start's walk knows no batch before a segment's first once the segment below it is sealed (Q-10880).
    let mut time_before = None;
    let mut from = HEADER_LEN as u64;
    for b in kept {
        let gap = |first, last, offset, length, cause| Gap {
            first,
            last,
            offset,
            length,
            cause,
            time_before,
            time_after: Some(b.commit_time),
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
        from = b.end;
        time_before = Some(b.commit_time);
    }
    (
        out,
        Some(Walk {
            next: e,
            time: time_before,
        }),
    )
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
        let (got, _) = gaps(None, Some(5), &[batch(7, 8, 300, None)]);
        assert_eq!(
            got,
            [Gap {
                first: 5,
                last: 6,
                offset: HEADER_LEN as u64,
                length: 300 - HEADER_LEN as u64,
                cause: LossCause::Corruption,
                time_before: None,
                time_after: Some(7),
            }]
        );
    }

    #[test]
    fn a_recovery_entry_over_a_corrupt_gap_splits_it_at_its_after() {
        // Kept 1, then 2 corrupt, 3 voided by the entry at 4 whose `after` is 2.
        let (got, _) = gaps(
            None,
            Some(1),
            &[batch(1, 1, 64, None), batch(4, 4, 600, Some(2))],
        );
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
        let (got, _) = gaps(
            None,
            Some(1),
            &[batch(1, 2, 64, None), batch(3, 3, 300, Some(2))],
        );
        assert!(got.is_empty(), "{got:?}");
    }

    #[test]
    fn positions_between_the_previous_segments_last_batch_and_this_base_are_lost_at_this_header() {
        let walk = Walk {
            next: 3,
            time: Some(2),
        };
        let (got, next) = gaps(Some(walk), Some(4), &[batch(4, 5, 64, None)]);
        assert_eq!(
            got,
            [Gap {
                first: 3,
                last: 3,
                offset: HEADER_LEN as u64,
                length: 0,
                cause: LossCause::Corruption,
                time_before: Some(2),
                time_after: None,
            }]
        );
        assert_eq!(
            next,
            Some(Walk {
                next: 6,
                time: Some(4)
            })
        );
    }

    #[test]
    fn a_segment_opening_with_a_recovery_entry_takes_its_gap_from_the_entry_not_the_base() {
        let walk = Walk {
            next: 3,
            time: Some(2),
        };
        let (got, _) = gaps(Some(walk), Some(6), &[batch(6, 6, 64, Some(4))]);
        let spans: Vec<_> = got.iter().map(|g| (g.first, g.last, g.cause)).collect();
        assert_eq!(
            spans,
            [
                (5, 5, LossCause::TruncatedTail),
                (3, 4, LossCause::Corruption)
            ]
        );
    }

    #[test]
    fn a_restated_loss_keeps_its_segments_generation_and_file() {
        let d = FileDescription {
            kind: kind::LOG_SEGMENT,
            class: kvik_files::desc::FileClass::None,
            generation: 3,
            file_id: 9,
            range: Some(((3, 1), (3, 9))),
            hash: [0; 32],
            inputs: Vec::new(),
        };
        let (got, _) = gaps(None, Some(1), &[batch(4, 4, 300, None)]);
        let l = restated(&d, got[0]);
        assert_eq!((l.first, l.last, l.file_id), ((3, 1), (3, 3), 9));
    }
}
