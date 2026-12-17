//! Log damage a live compacted copy serves is no data loss to readers, health or the loss report (Q-10445): the
//! log's lost range stays recorded, and reports leave out the positions the copy holds.

use kvik_log::writer::Position as LogPos;

use super::Latch;
use crate::durable::index::{log_pos, pos};
use crate::durable::read::chunks::Chunks;
use crate::health::{LossKind, LossReport};

/// The first position of `first..=last` that is above C(g) (`compacted` says no) or in none of the live files'
/// position `ranges`, walking up from `first`; `None` when every one is served.
pub(crate) fn first_unserved(
    compacted: &dyn Fn(LogPos) -> bool,
    ranges: &[(LogPos, LogPos)],
    first: LogPos,
    last: LogPos,
) -> Option<LogPos> {
    let mut p = first;
    loop {
        if !compacted(p) {
            return Some(p);
        }
        let Some(top) = ranges
            .iter()
            .filter(|(a, z)| *a <= p && p <= *z)
            .map(|(_, z)| *z)
            .max()
        else {
            return Some(p);
        };
        if top >= last {
            return None;
        }
        p = LogPos {
            generation: top.generation,
            sequence: top.sequence.checked_add(1)?,
        };
    }
}

/// Leaves out of each `data_lost` report the positions a live compacted file serves: one served whole goes, one
/// served in its lower part keeps its identity and starts above it (Q-11121). Only a run without gaps serves: one
/// made over a recorded loss left its positions out (compaction C-1), and where they lie is not known.
pub(crate) fn unserved(
    reports: &mut Vec<LossReport>,
    chunks: &Chunks,
    usable: &dyn Fn((u32, u64)) -> bool,
) {
    if !reports.iter().any(|r| r.kind == LossKind::DataLost) {
        return;
    }
    let ranges: Vec<(LogPos, LogPos)> = chunks
        .files()
        .iter()
        .filter(|f| f.dense && usable((f.generation, f.file_id)))
        .map(|f| f.range)
        .collect();
    let compacted = |p| chunks.compacted(p);
    reports.retain_mut(|r| {
        let (LossKind::DataLost, Some(a), Some(b)) = (r.kind, r.first, r.last) else {
            return true;
        };
        match first_unserved(&compacted, &ranges, log_pos(a), log_pos(b)) {
            None => false,
            Some(p) => {
                r.first = Some(pos(p));
                true
            }
        }
    });
}

impl Latch {
    /// Whether compacted file `file` may serve reads: no check of the process found it damaged, refused it as
    /// unsupported or recorded it lost.
    pub(crate) fn serves(&self, file: (u32, u64)) -> bool {
        let s = self.lock();
        !s.damaged.contains_key(&file) && !s.unsupported.contains(&file) && !s.gone.contains(&file)
    }
}

#[cfg(test)]
mod tests;
