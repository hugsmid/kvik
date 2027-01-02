//! What the nodes of a tree root leave out, as far as this process has read the log (spec §7, Q-13773, Q-13776): the
//! recorded ranges and the losses found, less the batches of them that read whole again, which are folded like any
//! other until they are found lost once more. A range the process has not read counts as lost: at worst one discard.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};

use kvik_log::manifest::LostRange;
use kvik_log::reader::{FoundFact, WholeBatch};
use kvik_log::writer::Position as LogPos;
use kvik_tree::left_out::{LeftOut, Spans};

use super::served::served_spans;
use super::standing::range;
use super::{Find, Latch, State};
use crate::durable::index::log_pos;
use crate::durable::read::chunks::Chunks;
use crate::health::LossReport;

/// The answers [`Latch::left_out`] keeps: for the writer's own list and those of its reader's last views.
const ANSWERS: usize = 4;

type List = Arc<[LostRange]>;

#[derive(Debug, Default)]
pub(super) struct Held {
    /// Positions read whole inside a range recorded or found lost.
    spans: Spans,
    /// Those of `spans` in a batch that reaches a recorded range.
    recorded: Spans,
    /// The positions of each batch read whole inside such a range, by segment and offset; kept once lost.
    batches: BTreeMap<(u64, u64), (LogPos, LogPos)>,
    /// Positions held on the word of a withdrawal, which does not say where their batches lie.
    told: Spans,
    /// Rows held alone, as no batch of their range's segment covers them: a range with one is not read again.
    alone: BTreeSet<LogPos>,
    /// Segments in which a lookup passed over a region of such a range: its reader keeps the region.
    passed: BTreeSet<u64>,
    /// Rises when a find, or a lookup that passes a batch over, takes a span away.
    cleared: u64,
    /// Rises when a lookup returned a fact that may be of a region lost since.
    doubted: u64,
    answers: Answers,
}

/// What [`Latch::left_out`] gave while [`Latch::changes`] was `changes`.
#[derive(Debug, Default)]
struct Answers {
    changes: u64,
    /// With the list of compacted files, where the answer rests on one.
    kept: Vec<(List, Option<Weak<Chunks>>, Arc<LeftOut>)>,
}

/// A range of the log recorded or found lost, and where its bytes lie: anywhere in the segment for one found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LogRange {
    pub(crate) first: LogPos,
    pub(crate) last: LogPos,
    pub(crate) file_id: u64,
    pub(crate) bytes: std::ops::Range<u64>,
}

impl LogRange {
    fn reached(&self, first: LogPos, last: LogPos) -> bool {
        self.first <= last && first <= self.last
    }
}

/// Which of the losses found compacted files serve, so that nodes hold their facts (Q-10445).
#[derive(Clone, Copy, Debug)]
pub(crate) enum Served<'a> {
    By(&'a Arc<Chunks>),
    /// Those served at the cut the tree's job last met the losses at, for one that has no list of the files.
    AsMet,
}

impl Held {
    /// Whether `p` is held in a batch whose place is known.
    fn placed(&self, p: LogPos) -> bool {
        self.spans.reaches(p, p) && !self.told.reaches(p, p)
    }

    /// Notes that the positions of `l`, a loss withdrawn, read whole if they reach a range of the log in `recorded`.
    pub(super) fn read_whole(&mut self, recorded: &[LostRange], l: &LossReport) {
        if let (Some(first), Some(last)) = (l.first.map(log_pos), l.last.map(log_pos))
            && log_ranges(recorded).any(|r| r.reached(first, last))
        {
            self.spans.add(first, last);
            self.recorded.add(first, last);
            self.told.add(first, last);
        }
    }

    /// Takes `first..=last` away, with the whole of each batch it reaches. Whether it changed anything.
    fn remove(&mut self, first: LogPos, last: LogPos) -> bool {
        let reached = |b: &&(LogPos, LogPos)| b.0 <= last && first <= b.1;
        let batches = self.batches.values().filter(reached).copied();
        let lost: Vec<_> = batches.chain([(first, last)]).collect();
        let mut changed = false;
        for (a, z) in lost {
            changed |= self.spans.remove(a, z);
            self.recorded.remove(a, z);
            self.told.remove(a, z);
            self.alone.retain(|p| *p < a || z < *p);
        }
        self.cleared += u64::from(changed);
        changed
    }
}

fn at((generation, sequence): (u32, u64)) -> LogPos {
    LogPos {
        generation,
        sequence,
    }
}

/// The ranges of `recorded` that are of the log, not of a compacted file.
fn log_ranges(recorded: &[LostRange]) -> impl Iterator<Item = LogRange> + '_ {
    let log = recorded.iter().filter(|r| r.positions.is_none());
    log.map(|r| LogRange {
        first: at(r.first),
        last: at(r.last),
        file_id: r.file_id,
        bytes: r.offset..r.offset.saturating_add(r.length),
    })
}

impl State {
    /// The ranges of the log in `recorded`, and those of the losses found that none of them holds.
    fn lost_ranges(&self, recorded: &[LostRange]) -> Vec<LogRange> {
        let mut out: Vec<LogRange> = log_ranges(recorded).collect();
        let records = out.len();
        for l in &self.found {
            if let Some((first, last)) = range(l)
                && !out[..records]
                    .iter()
                    .any(|r| r.first <= first && last <= r.last)
            {
                out.push(LogRange {
                    first,
                    last,
                    // None: no segment has it, so a row of the range is held alone.
                    file_id: l.file_id.unwrap_or(u64::MAX),
                    bytes: 0..u64::MAX,
                });
            }
        }
        out
    }

    /// Notes that the batch `first..=last`, which reaches one of `ranges`, read whole. The lookups that passed one of
    /// these over read its segment again, or their facts and the nodes would differ for good; only for a batch not held
    /// yet, as every scan of a range that stays whole would add one more.
    fn hold_batch(&mut self, recorded: &[LostRange], first: LogPos, last: LogPos) -> bool {
        if !self.held.spans.add(first, last) {
            return false;
        }
        if log_ranges(recorded).any(|r| r.reached(first, last)) {
            self.held.recorded.add(first, last);
        }
        for r in self.lost_ranges(recorded) {
            if r.reached(first, last) && self.held.passed.remove(&r.file_id) {
                self.scan_again.push(r.file_id);
            }
        }
        true
    }

    fn hold_batches(&mut self, recorded: &[LostRange], batches: &[WholeBatch]) -> bool {
        let mut new = false;
        for b in batches {
            let place = ((b.file_id, b.offset), (b.first, b.last));
            self.held.batches.extend([place]);
            new |= self.hold_batch(recorded, b.first, b.last);
        }
        new
    }

    pub(super) fn lose_held(&mut self, first: LogPos, last: LogPos) {
        if self.held.remove(first, last) {
            self.standing.changed();
        }
    }

    /// What is left out of the nodes over `recorded` and the ranges `found`, less those `served`.
    fn left_out_of(
        &self,
        recorded: &[LostRange],
        found: impl IntoIterator<Item = (LogPos, LogPos)>,
        served: &Spans,
    ) -> LeftOut {
        let mut unserved = Spans::default();
        for (first, last) in found {
            unserved.add(first, last);
        }
        for (first, last) in served.iter() {
            unserved.remove(first, last);
        }
        LeftOut::new(recorded, unserved.iter(), &self.held.spans)
    }

    /// The positions of the losses found that the live files of `chunks` serve.
    fn served_by(&self, chunks: &Chunks) -> Spans {
        served_spans(&self.found, chunks, &|f| self.serves(f))
    }
}

impl Latch {
    /// The positions a batch must reach to matter to [`Latch::left_out`] over `recorded`.
    pub(super) fn lost_spans(&self, recorded: &[LostRange]) -> Spans {
        let mut out = Spans::default();
        for r in self.lock().lost_ranges(recorded) {
            out.add(r.first, r.last);
        }
        out
    }

    /// Notes `batches`, which read whole and reach a range lost, in one change; nothing if any hold was taken away since
    /// `cleared` was [`Latch::held_cleared`], before they were read: the range then counts as left out until a lookup
    /// returns one of its facts.
    pub(super) fn hold_whole(&self, recorded: &[LostRange], batches: &[WholeBatch], cleared: u64) {
        let mut s = self.lock();
        if s.held.cleared == cleared && s.hold_batches(recorded, batches) {
            s.standing.changed();
        }
    }

    /// A batch `first..=last` read whole whose place is not told.
    #[cfg(test)]
    pub(crate) fn read_whole(&self, recorded: &[LostRange], first: LogPos, last: LogPos) {
        let mut s = self.lock();
        if log_ranges(recorded).any(|r| r.reached(first, last))
            && s.hold_batch(recorded, first, last)
        {
            s.standing.changed();
        }
    }

    /// The ranges of the log, in `recorded` or found lost, that hold one of `facts`, in log order as a lookup returned
    /// them, whose batch is not held, or is held without its place; each with that position. A fact `served` by a
    /// compacted file says nothing of the log (Q-10445).
    pub(crate) fn unread(
        &self,
        recorded: &[LostRange],
        facts: &[FoundFact],
        served: impl Fn(LogPos) -> bool,
    ) -> Vec<(LogRange, LogPos)> {
        if facts.is_empty() {
            return Vec::new();
        }
        let s = self.lock();
        let mut out = Vec::new();
        for r in s.lost_ranges(recorded) {
            let lo = facts.partition_point(|f| f.position < r.first);
            let inside = facts[lo..].iter().map(|f| f.position);
            let mut inside = inside.take_while(|p| *p <= r.last);
            if r.first <= r.last
                && let Some(p) = inside.find(|&p| !s.held.placed(p) && !served(p))
                && s.held.alone.range(r.first..=r.last).next().is_none()
            {
                out.push((r, p));
            }
        }
        out
    }

    /// Notes `batches`, those of a lost range's segment that read whole and reach it, in one change; nothing if a hold was
    /// taken away since `cleared` was [`Latch::held_cleared`], before the lookup that led to them. `row`, a position the
    /// lookup returned, is held alone if none of them covers it (a segment replaced, or of an older generation), so that
    /// the range is not read again at every query.
    pub(crate) fn read_range(
        &self,
        recorded: &[LostRange],
        batches: &[WholeBatch],
        row: Option<LogPos>,
        cleared: u64,
    ) {
        let mut s = self.lock();
        if s.held.cleared != cleared {
            return;
        }
        let mut new = s.hold_batches(recorded, batches);
        for b in batches {
            s.held.told.remove(b.first, b.last);
        }
        if let Some(p) = row
            && !batches.iter().any(|b| b.first <= p && p <= b.last)
        {
            s.held.alone.insert(p);
            new |= s.hold_batch(recorded, p, p);
        }
        if new {
            s.standing.changed();
        }
    }

    /// A lookup returned a fact of a range lost that nothing read since says is whole.
    pub(crate) fn doubt(&self) {
        self.lock().held.doubted += 1;
    }

    /// Notes that a lookup passed over `start..end` of segment `file_id`, which a range recorded or found lost holds: the
    /// batches read whole that begin there are lost again. The others of that range are not, or a range of which one
    /// batch stays lost would change at every lookup. Nothing if the segment was to be scanned again after the lookup
    /// began ([`Latch::followed_by`] gave `mark`): it goes by a region that a newer read found whole.
    pub(super) fn passed_over(&self, mark: usize, file_id: u64, start: u64, end: u64) {
        let mut s = self.lock();
        let since = s.scan_again.get(mark..).unwrap_or_default();
        if since.contains(&file_id) {
            return;
        }
        s.held.passed.insert(file_id);
        if s.held.spans.is_empty() {
            return;
        }
        let begin = s.held.batches.range((file_id, start)..(file_id, end));
        for (first, last) in begin.map(|(_, b)| *b).collect::<Vec<_>>() {
            s.lose_held(first, last);
        }
    }

    /// Notes finds a lost range of the manifest holds, which are no news to anything but the tree.
    pub(crate) fn read_lost<'a>(&self, found: impl IntoIterator<Item = &'a Find>) {
        let mut s = self.lock();
        for f in found {
            s.lose_held(f.closed.0, f.closed.1);
        }
    }

    /// What nodes written now leave out: `recorded`, the manifest's lost ranges, and the losses found that are not
    /// `served`, less what of the log was read whole (`format-tree.md` T.12). The same `Arc` for the same lists until
    /// [`Latch::changes`] moves.
    pub(crate) fn left_out(&self, recorded: &List, served: Served<'_>) -> Arc<LeftOut> {
        let mut s = self.lock();
        let changes = s.standing.changes();
        if s.held.answers.changes != changes {
            s.held.answers = Answers {
                changes,
                kept: Vec::new(),
            };
        }
        let files = match served {
            Served::By(c) if !s.found.is_empty() => Some(c),
            _ => None,
        };
        let same = |c: &Option<Weak<Chunks>>| match (c, files) {
            (None, None) => true,
            (Some(c), Some(f)) => std::ptr::eq(c.as_ptr(), Arc::as_ptr(f)),
            _ => false,
        };
        let mut kept = s.held.answers.kept.iter();
        if let Some((_, _, out)) = kept.find(|(of, c, _)| Arc::ptr_eq(of, recorded) && same(c)) {
            return out.clone();
        }
        let found = s.found.iter().filter_map(range);
        let out = Arc::new(match files {
            Some(c) => s.left_out_of(recorded, found, &s.served_by(c)),
            None => s.left_out_of(recorded, found, s.standing.served()),
        });
        let kept = &mut s.held.answers.kept;
        if kept.len() == ANSWERS {
            kept.remove(0);
        }
        kept.push((recorded.clone(), files.map(Arc::downgrade), out.clone()));
        out
    }

    /// [`Latch::left_out`] for nodes whose facts are read at a cut with `recorded` and `chunks`, over the `found` ranges
    /// taken before that cut alone: it may hold the facts of a loss found since (Q-2182). What `chunks` serve is kept
    /// for [`Served::AsMet`].
    pub(crate) fn met(
        &self,
        recorded: &[LostRange],
        chunks: &Chunks,
        found: &[(LogPos, LogPos)],
    ) -> LeftOut {
        let mut s = self.lock();
        let served = s.served_by(chunks);
        let found = s.still_found(found.to_vec());
        let out = s.left_out_of(recorded, found, &served);
        if s.standing.serve(served) {
            s.held.answers.kept.clear();
        }
        out
    }

    /// Whether a recorded range was read whole and not found lost since.
    pub(crate) fn holds_any(&self) -> bool {
        !self.lock().held.recorded.is_empty()
    }

    /// How often a find took away what had been read whole: rows read before one may be of the region it lost.
    pub(crate) fn held_cleared(&self) -> u64 {
        self.lock().held.cleared
    }

    /// Rises with [`Latch::held_cleared`] and [`Latch::doubt`]: facts read before it did may enter no root.
    pub(crate) fn reads_doubted(&self) -> u64 {
        let s = self.lock();
        s.held.cleared + s.held.doubted
    }
}

#[cfg(test)]
mod tests;
