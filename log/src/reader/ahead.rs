//! How many sealed segments lie above a position, judged from the mark and one segment header.

use std::io;
use std::path::Path;

use super::MARK_RETRIES;
use super::files::read_upto;
use crate::fs::{Fs, OpenMode};
use crate::header::{FileHeader, HEADER_LEN, kind};
use crate::mark::{MARK_LEN, MarkSlot, read_mark};
use crate::name::SegmentName;
use crate::store::{LOG_DIR, MARK};
use crate::writer::Position;

/// Whether more than `max` (1 or more) sealed segments below the mark's hold positions above `after`, by file id: an
/// id without a file counts as one (Q-13735). `false` where that cannot be read.
pub fn sealed_past(
    fs: &dyn Fs,
    dir: &Path,
    store_id: &[u8; 16],
    after: Position,
    max: u64,
) -> bool {
    past(fs, &dir.join(LOG_DIR), store_id, after, max).unwrap_or(false)
}

fn past(
    fs: &dyn Fs,
    log: &Path,
    store_id: &[u8; 16],
    after: Position,
    max: u64,
) -> io::Result<bool> {
    let Some(mark) = mark(fs, &log.join(MARK), store_id)? else {
        return Ok(false);
    };
    if mark.generation != after.generation || mark.file_id <= max {
        return Ok(false);
    }
    for file_id in mark.file_id - max..mark.file_id {
        let name = SegmentName {
            generation: mark.generation,
            file_id,
            sealed: true,
        };
        if let Some(base) = base(fs, &log.join(name.to_string()), store_id, name)? {
            // The segment below this one ends just under its base.
            return Ok(base > after.sequence.saturating_add(1));
        }
    }
    Ok(false)
}

/// The mark, read again while neither slot is valid (`format.md` A.10).
fn mark(fs: &dyn Fs, path: &Path, store_id: &[u8; 16]) -> io::Result<Option<MarkSlot>> {
    for _ in 0..=MARK_RETRIES {
        let bytes = read_upto(&*fs.open(path, OpenMode::Read)?, MARK_LEN)?;
        match read_mark(&bytes, store_id) {
            Ok(Some((_, m))) => return Ok(Some(m)),
            Ok(None) => std::thread::yield_now(),
            Err(_) => return Ok(None),
        }
    }
    Ok(None)
}

/// The `base_sequence` of the segment `name`; `None` when it is absent, was never in use or its header is not valid.
fn base(
    fs: &dyn Fs,
    path: &Path,
    store_id: &[u8; 16],
    name: SegmentName,
) -> io::Result<Option<u64>> {
    let file = match fs.open(path, OpenMode::Read) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(FileHeader::decode(&read_upto(&*file, HEADER_LEN)?)
        .filter(|h| {
            h.kind == kind::LOG_SEGMENT
                && h.store_id == *store_id
                && (h.generation, h.file_id) == (name.generation, name.file_id)
                && h.base_sequence > 0
        })
        .map(|h| h.base_sequence))
}

#[cfg(test)]
mod tests;
