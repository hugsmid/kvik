//! The one way past a segment whose file is gone, for every reader of the log (Q-951, Q-11333, Q-11596).

use std::path::Path;

use kvik_log::name::SegmentName;
use kvik_log::reader::{GoneRun, LogReader, ReaderError};
use kvik_log::writer::Position as LogPos;

use super::loss::{Hole, Latch};
use super::read::chunks::Chunks;
use crate::env::Env;

/// Gone segments a reader was started past.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Passed {
    pub(crate) run: GoneRun,
    /// The live compacted files hold their positions.
    pub(crate) served: bool,
}

/// The catalogue as it stands now; without one that reads, nothing is served.
pub(crate) fn chunks_now(dir: &Path, env: &Env, reader: &LogReader) -> Chunks {
    Chunks::try_read(&*env.fs, dir, &reader.store_id(), u64::MAX).unwrap_or_default()
}

/// Starts `reader`, which has read nothing since it was opened or restarted, past segment `file_id`, which is gone, and
/// every one gone after it, and notes their positions as a hole where `chunks` do not serve them, from after `read`, the
/// last position read below them, where it is known: damage at the end of the segment before them is part of it. `None`
/// when it cannot start after them.
pub(crate) fn pass_missing(
    reader: &mut LogReader,
    file_id: u64,
    chunks: &Chunks,
    latch: &Latch,
    read: Option<LogPos>,
) -> Result<Option<Passed>, ReaderError> {
    let generation = reader.state().generation;
    let Some(run) = reader.start_past_gone(generation, file_id)? else {
        return Ok(None);
    };
    let served = chunks.compacted(run.last);
    if !served {
        let after = read.filter(|r| r.generation == generation).map(|r| LogPos {
            sequence: r.sequence.saturating_add(1),
            ..r
        });
        let first = after.map_or(run.first, |a| a.min(run.first));
        latch.note_hole(Hole::of(run.file_id + 1, first, run.last));
    }
    Ok(Some(Passed { run, served }))
}

/// The segment whose reading `e` says failed.
pub(crate) fn file_of(e: &ReaderError) -> Option<u64> {
    match e {
        ReaderError::SegmentMissing { file_id } | ReaderError::Released { file_id, .. } => {
            Some(*file_id)
        }
        ReaderError::Io { path, .. } => {
            SegmentName::parse(path.file_name()?.to_str()?).map(|n| n.file_id)
        }
        _ => None,
    }
}
