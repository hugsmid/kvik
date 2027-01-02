//! Log damage a live compacted copy serves is no data loss to readers, health or the loss report (Q-10445): a
//! recorded lost range stays recorded, and reports leave out the positions the copy holds.

use kvik_log::writer::Position as LogPos;
use kvik_tree::left_out::Spans;

use super::standing::range;
use super::{Latch, State};
use crate::durable::index::{log_pos, pos};
use crate::durable::read::chunks::Chunks;
use crate::health::{Closed, LossKind, LossReport, LossState};

/// The first position of `first..=last` live compacted files do not serve, walking up from `first`; `None` when
/// every one is served. Served (Q-11330): at or below C(g) (`through`), in a usable file's range (`good`) and in no
/// range the catalogue withholds or an unusable file holds (`bad`). No run count is read, so merges keep it.
fn first_unserved(
    through: &dyn Fn(u32) -> Option<u64>,
    good: &[(LogPos, LogPos)],
    bad: &[(LogPos, LogPos)],
    first: LogPos,
    last: LogPos,
) -> Option<LogPos> {
    let mut p = first;
    loop {
        let Some(c) = through(p.generation).filter(|&c| p.sequence <= c) else {
            return Some(p);
        };
        if bad.iter().any(|&(a, z)| a <= p && p <= z) {
            return Some(p);
        }
        let Some(top) = good
            .iter()
            .filter(|&&(a, z)| a <= p && p <= z)
            .map(|&(_, z)| z)
            .max()
        else {
            return Some(p);
        };
        let end = top.min(LogPos {
            generation: p.generation,
            sequence: c,
        });
        if let Some(b) = bad
            .iter()
            .map(|&(a, _)| a)
            .filter(|&a| p < a && a <= end.min(last))
            .min()
        {
            return Some(b);
        }
        if end >= last {
            return None;
        }
        let Some(sequence) = end.sequence.checked_add(1) else {
            return Some(p);
        };
        p = LogPos {
            generation: end.generation,
            sequence,
        };
    }
}

/// What the live compacted files of a catalogue serve.
pub(crate) struct ServedRanges<'a> {
    chunks: &'a Chunks,
    good: Vec<(LogPos, LogPos)>,
    bad: Vec<(LogPos, LogPos)>,
}

impl<'a> ServedRanges<'a> {
    pub(crate) fn new(chunks: &'a Chunks, usable: &dyn Fn((u32, u64)) -> bool) -> Self {
        let (good, unusable): (Vec<_>, Vec<_>) = chunks
            .files()
            .iter()
            .partition(|f| usable((f.generation, f.file_id)));
        ServedRanges {
            chunks,
            good: good.iter().map(|f| f.range).collect(),
            bad: unusable
                .iter()
                .map(|f| f.range)
                .chain(chunks.withheld().iter().copied())
                .collect(),
        }
    }

    /// The first position of `first..=last` they do not serve, `None` when they serve every one.
    pub(crate) fn first_unserved(&self, first: LogPos, last: LogPos) -> Option<LogPos> {
        let through = |g| self.chunks.through_of(g);
        first_unserved(&through, &self.good, &self.bad, first, last)
    }
}

/// Leaves out of each `data_lost` report the positions live compacted files serve: one served whole goes, one
/// served in its lower part keeps its identity, starts above it and drops the commit time below its old first
/// (Q-11121). One restored from its copies stays whole, also before its closing record, since live files serve it by
/// then (Q-12878); so `state` is set before this runs. Any other closed one served whole stays too (Q-13862).
pub(crate) fn unserved(
    reports: &mut Vec<LossReport>,
    chunks: &Chunks,
    usable: &dyn Fn((u32, u64)) -> bool,
) {
    if !reports.iter().any(|r| r.kind == LossKind::DataLost) {
        return;
    }
    let served = ServedRanges::new(chunks, usable);
    reports.retain_mut(|r| {
        let (LossKind::DataLost, Some(a), Some(b)) = (r.kind, r.first, r.last) else {
            return true;
        };
        if matches!(
            r.state,
            Some(LossState::Copying | LossState::Closed(Closed::Restored { .. }))
        ) {
            return true;
        }
        let closed = matches!(r.state, Some(LossState::Closed(_)));
        let Some(p) = served.first_unserved(log_pos(a), log_pos(b)) else {
            return closed;
        };
        if p != log_pos(a) {
            r.first = Some(pos(p));
            r.commit_time_before = None;
        }
        true
    });
}

/// The positions of `found`, no two overlapping, that [`unserved`] leaves out.
pub(super) fn served_spans(
    found: &[LossReport],
    chunks: &Chunks,
    usable: &dyn Fn((u32, u64)) -> bool,
) -> Spans {
    let mut served = Spans::default();
    if found.is_empty() {
        return served;
    }
    let mut left = found.to_vec();
    unserved(&mut left, chunks, usable);
    for (first, last) in found.iter().filter_map(range) {
        served.add(first, last);
    }
    for (first, last) in left.iter().filter_map(range) {
        served.remove(first, last);
    }
    served
}

impl State {
    pub(super) fn serves(&self, file: (u32, u64)) -> bool {
        !self.damaged.contains_key(&file)
            && !self.unsupported.contains(&file)
            && !self.gone.contains(&file)
    }
}

impl Latch {
    /// Whether compacted file `file` may serve reads: no check of the process found it damaged, refused it as
    /// unsupported or recorded it lost.
    pub(crate) fn serves(&self, file: (u32, u64)) -> bool {
        self.lock().serves(file)
    }
}

#[cfg(test)]
mod tests;
