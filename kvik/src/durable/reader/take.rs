//! The round's read of the log in parts, and the manifest's lost ranges as the round and the seed use them.

use std::collections::BTreeMap;

use kvik_log::directory::logdir::LostEntry;
use kvik_log::manifest::LostRange;
use kvik_log::reader::{LogReader, ReadEvent, ReaderError};
use kvik_log::writer::Position as LogPos;

use crate::durable::loss::{Find, InParts, Latch};
use crate::error::QueryError;

/// Reads what was appended since the last round, up to `upto` if given, in parts of `part` items, handing each part
/// to `apply`, so that a first read of a long log holds one part's batches at a time, and noting each part's finds in
/// `latch` as the query's. A part the log reader discarded because the reset stamp changed while it read is read once
/// more; a second discard in the round is `CutExpired` (Q-850, Q-948).
pub(super) fn take(
    log: &mut LogReader,
    part: usize,
    upto: Option<LogPos>,
    latch: &Latch,
    #[cfg(test)] parts: &mut u64,
    apply: impl FnMut(&[ReadEvent], LogPos) -> Vec<Find>,
) -> Result<Result<(), QueryError>, ReaderError> {
    let mut whole = InParts::default();
    let out = take_parts(
        log,
        part,
        upto,
        latch,
        &mut whole,
        #[cfg(test)]
        parts,
        apply,
    );
    // Also after an error: no later round of the log reader reads those batches again.
    whole.end(latch, log.lost_ranges());
    out
}

fn take_parts(
    log: &mut LogReader,
    part: usize,
    upto: Option<LogPos>,
    latch: &Latch,
    whole: &mut InParts,
    #[cfg(test)] parts: &mut u64,
    mut apply: impl FnMut(&[ReadEvent], LogPos) -> Vec<Find>,
) -> Result<Result<(), QueryError>, ReaderError> {
    let mut discarded = false;
    loop {
        let (update, more) = match upto {
            Some(u) => log.refresh_upto(part, u)?,
            None => log.refresh_some(part)?,
        };
        #[cfg(test)]
        {
            *parts += 1;
        }
        if update.discarded {
            if std::mem::replace(&mut discarded, true) {
                return Ok(Err(QueryError::CutExpired));
            }
            continue;
        }
        latch.note_holes(&update.events);
        let found = apply(&update.events, update.state.durable);
        if !found.is_empty() {
            latch.note(&found);
        }
        whole.take(latch, log.lost_ranges(), &update.events);
        if !more {
            return Ok(Ok(()));
        }
    }
}

/// The manifest's lost ranges merged by identity, as a series directory's `lost` counts them (`format.md` A.18).
pub(super) fn record_pos((generation, sequence): (u32, u64)) -> LogPos {
    LogPos {
        generation,
        sequence,
    }
}

pub(super) fn lost_entries(ranges: &[LostRange]) -> Vec<LostEntry> {
    let at = record_pos;
    let mut by: BTreeMap<(u32, u64), LostEntry> = BTreeMap::new();
    for l in ranges {
        let e = by.entry(l.identity).or_insert(LostEntry {
            first: at(l.first),
            last: at(l.last),
            file_id: l.file_id,
            cause: l.cause as u8,
        });
        e.first = e.first.min(at(l.first));
        e.last = e.last.max(at(l.last));
    }
    by.into_values().collect()
}

#[cfg(test)]
mod tests;
