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
use super::local_scan::QUARANTINE_DIR;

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
        let sub = match f.place {
            Place::Hot => LOG_DIR,
            Place::Quarantine => QUARANTINE_DIR,
            _ => continue,
        };
        let Some(((g, base), _)) = d.range.filter(|_| d.kind == kind::LOG_SEGMENT) else {
            continue;
        };
        let name = SegmentName {
            generation: d.generation,
            file_id: d.file_id,
            sealed: true,
        };
        let bytes = read_whole(&*fs.open(&dir.join(sub).join(name.to_string()), OpenMode::Read)?)?;
        let id = SegmentIdentity {
            store_id,
            file_id: d.file_id,
            generation: d.generation,
        };
        // The local scan verified this file's checksum; a refusal here leaves it to the log's own checks.
        let Ok(report) = scan(&bytes, &id, ScanLimit::End) else {
            continue;
        };
        let lost =
            |first: u64, last: u64, offset, length, cause, times: (Option<i64>, i64)| FoundLoss {
                first: (g, first),
                last: (g, last),
                file_id: d.file_id,
                offset,
                length,
                boot_id: [0; 16],
                id_floor: 0,
                time_before: times.0,
                time_after: Some(times.1),
                cause: Some(cause),
            };
        let mut e = base;
        let mut prev: Option<(u64, i64)> = None;
        for b in &report.batches {
            let c = &b.commit;
            let from = prev.map_or(HEADER_LEN as u64, |p| p.0);
            let times = (prev.map(|p| p.1), c.commit_time);
            let mut gap_to = c.first_sequence;
            if c.first_sequence > e
                && let Some(r) = BatchContent::decode(b)
                    .ok()
                    .and_then(|x| x.recovery().cloned())
            {
                // Positions between K and F were recorded by the start that wrote the entry.
                if r.after + 1 < c.first_sequence {
                    out.push(lost(
                        r.after + 1,
                        c.first_sequence - 1,
                        b.offset,
                        0,
                        LossCause::TruncatedTail,
                        times,
                    ));
                }
                gap_to = r.after + 1;
            }
            if gap_to > e {
                out.push(lost(
                    e,
                    gap_to - 1,
                    from,
                    b.offset - from,
                    LossCause::Corruption,
                    times,
                ));
            }
            e = e.max(c.last_sequence + 1);
            prev = Some((b.end(), c.commit_time));
        }
    }
    Ok(out)
}
