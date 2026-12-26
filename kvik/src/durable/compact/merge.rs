//! A merge (`spec.md` §7): compacted files of one period, each key re-ranked across them, written as the run writes
//! at a higher level and verified against its inputs by the run's check. [`super::task::RunTask`] makes it a step at
//! a time; [`merge`] and [`merge_capped`] drive one to its end.

use std::ops::Range;

use kvik_chunk::file::Level;

#[cfg(test)]
use super::run::{MINIMAL_MEMORY, RunInput};
#[cfg(test)]
use super::task::RunTask;
#[cfg(test)]
use super::{Output, RunError};

/// The compacted kind of a description's inputs (`files` crate, `kind::COMPACTED`).
pub(crate) const KIND_COMPACTED: u8 = 2;

/// The size cap on one output (Q-12867).
pub(crate) const SIZE_CAP: u64 = 256 << 20;

/// A merge input; it must lie under its final name in `data/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct MergeInput {
    pub(crate) generation: u32,
    pub(crate) file_id: u64,
}

/// A merge to make: `files`, each inside `period`, into outputs at `level`, cut on series names above `cap` bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Merge {
    pub(crate) files: Vec<MergeInput>,
    pub(crate) level: Level,
    pub(crate) period: (i64, i64),
    pub(crate) cap: Option<u64>,
}

/// The parts of a period: `sizes` are its series' chunk bytes in the inputs, in name order. A part takes series
/// until the next would pass `cap`; a larger series is a part of its own (Q-12867).
pub(super) fn cut(sizes: &[u64], cap: Option<u64>) -> Vec<Range<usize>> {
    let mut parts = Vec::new();
    let mut part = 0..0;
    let mut held = 0u64;
    for (i, n) in sizes.iter().enumerate() {
        let with = held.saturating_add(*n);
        if part.end > part.start && cap.is_some_and(|c| with > c) {
            parts.push(part.clone());
            part = i..i;
            held = 0;
        }
        part.end = i + 1;
        held = held.saturating_add(*n);
    }
    parts.push(part);
    parts
}

/// Merges `files`, each inside the period `period`, into verified, unpublished outputs at `level`; on any failure the
/// outputs are removed and the inputs stay as they are.
#[cfg(test)]
pub(crate) fn merge(
    input: &RunInput<'_>,
    files: &[MergeInput],
    level: Level,
    period: (i64, i64),
) -> Result<Vec<Output>, RunError> {
    merge_capped(input, files, level, period, None)
}

/// [`merge`], cutting any output above `cap` bytes on series-name ranges.
#[cfg(test)]
pub(crate) fn merge_capped(
    input: &RunInput<'_>,
    files: &[MergeInput],
    level: Level,
    period: (i64, i64),
    cap: Option<u64>,
) -> Result<Vec<Output>, RunError> {
    let merge = Merge {
        files: files.to_vec(),
        level,
        period,
        cap,
    };
    let mut task = RunTask::merging(*input, merge, MINIMAL_MEMORY);
    while !task.step_run() {}
    task.outcome().expect("ended")
}
