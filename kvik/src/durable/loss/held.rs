//! Which recorded losses the nodes of a tree root leave out, as far as this process has read the log (spec §7,
//! Q-13773): a recorded range whose batches read whole again is folded like any other, so it is not left out until it
//! is found lost once more. A range the process has not read counts as lost: at worst one discard.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use kvik_log::manifest::LostRange;
use kvik_log::reader::{FoundFact, ReadEvent, WholeBatch};
use kvik_log::writer::Position as LogPos;

use super::{Find, Latch, State};
use crate::durable::index::log_pos;
use crate::health::LossReport;

/// The lists [`Latch::left_out`] keeps an answer for: the writer's own and those of its reader's last views.
const LISTS: usize = 4;

type List = Arc<[LostRange]>;

#[derive(Debug, Default)]
pub(super) struct Held {
    /// Positions read whole inside a recorded range, ordered, no two spans overlapping.
    spans: Vec<(LogPos, LogPos)>,
    /// The positions of each batch read whole inside a recorded range, by segment and offset; kept once lost.
    batches: BTreeMap<(u64, u64), (LogPos, LogPos)>,
    /// Spans held on the word of a withdrawal, which does not say where their batches lie.
    told: Vec<(LogPos, LogPos)>,
    /// Rows held alone, as no batch of their range's segment covers them: a range with one is not read again.
    alone: BTreeSet<LogPos>,
    /// Segments in which a lookup passed over a region a recorded range holds: its reader keeps the region.
    passed: BTreeSet<u64>,
    /// Rises when a find, or a lookup that passes a batch over, takes a span away.
    cleared: u64,
    /// What [`Latch::left_out`] gave for each list since `spans` last changed.
    lists: Vec<(List, List)>,
}

impl Held {
    fn over(&self, first: LogPos, last: LogPos) -> std::ops::Range<usize> {
        let lo = self.spans.partition_point(|s| s.1 < first);
        lo..self.spans.partition_point(|s| s.0 <= last).max(lo)
    }

    fn reaches(&self, r: &LostRange) -> bool {
        !self.over(at(r.first), at(r.last)).is_empty()
    }

    /// Whether `p` is held in a batch whose place is known.
    fn placed(&self, p: LogPos) -> bool {
        !self.over(p, p).is_empty() && !self.told.iter().any(|t| t.0 <= p && p <= t.1)
    }

    /// Whether it changed anything.
    fn insert(&mut self, first: LogPos, last: LogPos) -> bool {
        let over = self.over(first, last);
        let met = &self.spans[over.clone()];
        if met.iter().any(|s| s.0 <= first && last <= s.1) {
            return false;
        }
        let first = met.first().map_or(first, |s| s.0.min(first));
        let last = met.last().map_or(last, |s| s.1.max(last));
        self.spans.splice(over, [(first, last)]);
        self.lists.clear();
        true
    }

    /// Notes that the positions of `l`, a loss withdrawn, read whole if they reach a range of the log in `recorded`.
    pub(super) fn read_whole(&mut self, recorded: &[LostRange], l: &LossReport) {
        if let (Some(first), Some(last)) = (l.first.map(log_pos), l.last.map(log_pos))
            && recorded.iter().any(|r| log_range_reached(r, first, last))
        {
            self.insert(first, last);
            self.told.push((first, last));
        }
    }

    /// Whether it changed anything.
    fn remove(&mut self, first: LogPos, last: LogPos) -> bool {
        let over = self.over(first, last);
        if over.is_empty() {
            return false;
        }
        let (a, z) = (self.spans[over.start].0, self.spans[over.end - 1].1);
        self.spans.drain(over);
        self.told.retain(|t| t.1 < a || z < t.0);
        self.alone.retain(|p| *p < a || z < *p);
        self.lists.clear();
        self.cleared += 1;
        true
    }
}

fn at((generation, sequence): (u32, u64)) -> LogPos {
    LogPos {
        generation,
        sequence,
    }
}

/// Whether `r` is of the log, not of a compacted file, and holds a position of `first..=last`.
fn log_range_reached(r: &LostRange, first: LogPos, last: LogPos) -> bool {
    r.positions.is_none() && at(r.first) <= last && first <= at(r.last)
}

/// The positions the ranges of the log in `recorded` hold, ordered, no two spans overlapping.
fn log_spans(recorded: &[LostRange]) -> Vec<(LogPos, LogPos)> {
    let log = recorded.iter().filter(|r| r.positions.is_none());
    let mut all: Vec<_> = log.map(|r| (at(r.first), at(r.last))).collect();
    all.sort_unstable();
    let mut out: Vec<(LogPos, LogPos)> = Vec::with_capacity(all.len());
    for (first, last) in all {
        match out.last_mut() {
            Some(l) if first <= l.1 => l.1 = l.1.max(last),
            _ => out.push((first, last)),
        }
    }
    out
}

impl State {
    /// A batch of a range of the log in `recorded` read whole: the lookups that passed one of these ranges over read
    /// its segment again, or their facts and the nodes would differ for good.
    fn scan_passed_again(&mut self, recorded: &[LostRange], first: LogPos, last: LogPos) {
        for r in recorded
            .iter()
            .filter(|r| log_range_reached(r, first, last))
        {
            if self.held.passed.remove(&r.file_id) {
                self.scan_again.push(r.file_id);
            }
        }
    }

    /// Notes that the batch `first..=last`, which reaches a range of the log in `recorded`, read whole. Only one not held
    /// yet has a segment scanned again: every scan of a range that stays whole would add one more.
    fn hold_batch(&mut self, recorded: &[LostRange], first: LogPos, last: LogPos) -> bool {
        let new = self.held.insert(first, last);
        if new {
            self.scan_passed_again(recorded, first, last);
        }
        new
    }

    pub(super) fn lose_held(&mut self, first: LogPos, last: LogPos) {
        if self.held.remove(first, last) {
            self.standing.changed();
        }
    }
}

impl Latch {
    /// Notes the batches of `events` that reach a range of the log in `recorded`, the manifest's: they read whole.
    pub(crate) fn read_events(&self, recorded: &[LostRange], events: &[ReadEvent]) {
        if recorded.is_empty() || events.is_empty() {
            return;
        }
        let spans = log_spans(recorded);
        for e in events {
            if let ReadEvent::Batch(b) = e
                && b.first <= b.last
                && spans
                    .get(spans.partition_point(|s| s.1 < b.first))
                    .is_some_and(|s| s.0 <= b.last)
            {
                let place = ((b.file_id, b.offset), (b.first, b.last));
                let mut s = self.lock();
                s.held.batches.extend([place]);
                if s.hold_batch(recorded, b.first, b.last) {
                    s.standing.changed();
                }
            }
        }
    }

    /// A batch `first..=last` read whole whose place is not told.
    #[cfg(test)]
    pub(crate) fn read_whole(&self, recorded: &[LostRange], first: LogPos, last: LogPos) {
        let mut s = self.lock();
        if recorded.iter().any(|r| log_range_reached(r, first, last))
            && s.hold_batch(recorded, first, last)
        {
            s.standing.changed();
        }
    }

    /// The ranges of the log in `recorded` that hold one of `facts`, in log order as a lookup returned them, whose batch
    /// is not held, or is held without its place; each with that position. A fact `served` by a compacted file says
    /// nothing of the log (Q-10445).
    pub(crate) fn unread(
        &self,
        recorded: &[LostRange],
        facts: &[FoundFact],
        served: impl Fn(LogPos) -> bool,
    ) -> Vec<(LostRange, LogPos)> {
        if recorded.is_empty() || facts.is_empty() {
            return Vec::new();
        }
        let s = self.lock();
        let mut out = Vec::new();
        for r in recorded.iter().filter(|r| r.positions.is_none()) {
            let (first, last) = (at(r.first), at(r.last));
            let lo = facts.partition_point(|f| f.position < first);
            let inside = facts[lo..].iter().map(|f| f.position);
            let mut inside = inside.take_while(|p| *p <= last);
            if first <= last
                && let Some(p) = inside.find(|&p| !s.held.placed(p) && !served(p))
                && s.held.alone.range(first..=last).next().is_none()
            {
                out.push((r.clone(), p));
            }
        }
        out
    }

    /// Notes `batches`, those of `range`'s segment that read whole and reach it, in one change; nothing if a hold was
    /// taken away since `cleared` was [`Latch::held_cleared`], before the lookup that led to them. `row`, a position the
    /// lookup returned, is held alone if none of them covers it (a segment replaced, or of an older generation), so that
    /// the range is not read again at every query.
    pub(crate) fn read_range(
        &self,
        recorded: &[LostRange],
        range: &LostRange,
        batches: &[WholeBatch],
        row: Option<LogPos>,
        cleared: u64,
    ) {
        let mut s = self.lock();
        if s.held.cleared != cleared {
            return;
        }
        let (first, last) = (at(range.first), at(range.last));
        let mut new = false;
        for b in batches {
            let place = ((b.file_id, b.offset), (b.first, b.last));
            s.held.batches.extend([place]);
            new |= s.hold_batch(recorded, b.first, b.last);
        }
        s.held.told.retain(|t| t.1 < first || last < t.0);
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

    /// Notes that a lookup passed over `start..end` of segment `file_id`, which a recorded range holds: the batches
    /// read whole that begin there are lost again. The others of that range are not, or a range of which one batch
    /// stays lost would change at every lookup. Nothing if the segment was to be scanned again after the lookup began
    /// ([`Latch::followed_by`] gave `mark`): it goes by a region that a newer read found whole.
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

    /// `recorded`, the manifest's lost ranges, less those of the log a batch read whole reaches: the ones a root's
    /// `lost` counts (`format-tree.md` T.12). The same `Arc` for the same list until what was read whole changes.
    pub(crate) fn left_out(&self, recorded: &List) -> List {
        let mut s = self.lock();
        let held = &mut s.held;
        if held.spans.is_empty() {
            return recorded.clone();
        }
        if let Some((_, out)) = held.lists.iter().find(|(of, _)| Arc::ptr_eq(of, recorded)) {
            return out.clone();
        }
        let left = |r: &&LostRange| r.positions.is_some() || !held.reaches(r);
        let kept: Vec<LostRange> = recorded.iter().filter(left).cloned().collect();
        let out = if kept.len() == recorded.len() {
            recorded.clone()
        } else {
            kept.into()
        };
        if held.lists.len() == LISTS {
            held.lists.remove(0);
        }
        held.lists.push((recorded.clone(), out.clone()));
        out
    }

    /// Whether a recorded range was read whole and not found lost since.
    pub(crate) fn holds_any(&self) -> bool {
        !self.lock().held.spans.is_empty()
    }

    /// How often a find took away what had been read whole: rows read before one may be of the region it lost.
    pub(crate) fn held_cleared(&self) -> u64 {
        self.lock().held.cleared
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable::tree::tests::a_find;

    fn p(sequence: u64) -> LogPos {
        at((0, sequence))
    }

    fn range(first: u64, last: u64, positions: Option<u64>) -> LostRange {
        LostRange {
            identity: (0, first),
            first: (0, first),
            last: (0, last),
            file_id: 1,
            offset: 0,
            length: 1,
            cause: kvik_log::manifest::LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
            positions,
        }
    }

    /// A read that takes the batch `first..=last`, which lies at ten times its first position.
    fn read(latch: &Latch, recorded: &[LostRange], first: u64, last: u64) {
        latch.read_events(recorded, &[batch(10 * first, first, last)]);
    }

    fn firsts(l: &List) -> Vec<u64> {
        l.iter().map(|r| r.first.1).collect()
    }

    #[test]
    fn a_batch_inside_a_range_of_a_compacted_file_is_not_held() {
        let latch = Latch::default();
        let recorded: List = [range(10, 19, Some(10)), range(30, 39, None)].into();
        read(&latch, &recorded, 12, 14);
        assert!(!latch.holds_any());
        read(&latch, &recorded, 19, 30);
        assert_eq!(firsts(&latch.left_out(&recorded)), [10], "the log's alone");
    }

    #[test]
    fn a_find_clears_only_the_spans_it_overlaps() {
        for noted in [true, false] {
            let latch = Latch::default();
            let recorded: List = [range(10, 19, None), range(30, 39, None)].into();
            read(&latch, &recorded, 10, 19);
            read(&latch, &recorded, 30, 39);
            assert!(latch.left_out(&recorded).is_empty());
            let lose = |first, last| {
                let f = a_find(0, first, last);
                if noted {
                    latch.note(&[f]);
                } else {
                    latch.read_lost([&f]);
                }
            };
            lose(20, 29);
            assert_eq!(latch.held_cleared(), 0, "beside both");
            lose(39, 45);
            assert_eq!(firsts(&latch.left_out(&recorded)), [30]);
            assert_eq!(latch.held_cleared(), 1);
        }
    }

    #[test]
    fn a_batch_that_extends_a_held_row_is_held_whole() {
        let latch = Latch::default();
        let recorded: List = [range(10, 19, None)].into();
        read(&latch, &recorded, 10, 10);
        read(&latch, &recorded, 10, 14);
        latch.read_lost([&a_find(0, 13, 13)]);
        assert_eq!(firsts(&latch.left_out(&recorded)), [10]);
    }

    fn batch(offset: u64, first: u64, last: u64) -> ReadEvent {
        ReadEvent::Batch(kvik_log::reader::ReadBatch {
            file_id: 1,
            offset,
            first: p(first),
            last: p(last),
            commit_time: 0,
            content: kvik_log::content::BatchContent {
                first_sequence: first,
                received_at: 0,
                items: Vec::new(),
            },
        })
    }

    #[test]
    fn a_lookup_that_passes_a_region_over_clears_the_batches_that_begin_in_it_and_is_a_change() {
        let latch = Latch::default();
        let recorded: List = [range(10, 19, None), range(30, 39, None)].into();
        latch.read_events(
            &recorded,
            &[batch(100, 10, 19), batch(200, 20, 29), batch(300, 30, 39)],
        );
        let changes = latch.changes();
        let pass = |a, z| {
            let mark = scan_again(&latch).len();
            assert!(latch.judge(mark, |_, _, _| true, 1, a, z));
        };
        pass(200, 300);
        pass(101, 200);
        assert_eq!((latch.changes(), latch.held_cleared()), (changes, 0));
        pass(300, 400);
        assert_eq!(firsts(&latch.left_out(&recorded)), [30]);
        assert_eq!(latch.held_cleared(), 1);
        assert!(latch.changes() > changes, "a fold held over nodes goes");
        let changes = latch.changes();
        pass(300, 400);
        assert_eq!(
            (latch.changes(), latch.held_cleared()),
            (changes, 1),
            "once"
        );
        // Read whole once more, as a lookup finds it.
        note(&latch, &recorded, 1, &[(300, 30, 39)], 35);
        assert!(latch.left_out(&recorded).is_empty());
        pass(300, 400);
        assert_eq!(firsts(&latch.left_out(&recorded)), [30]);
    }

    #[test]
    fn the_list_left_out_is_one_arc_until_what_was_read_whole_changes() {
        let latch = Latch::default();
        let recorded: List = [range(10, 19, None), range(30, 39, None)].into();
        let other: List = recorded.to_vec().into();
        assert!(Arc::ptr_eq(&latch.left_out(&recorded), &recorded));
        read(&latch, &recorded, 10, 12);
        let (one, two) = (latch.left_out(&recorded), latch.left_out(&other));
        assert_eq!((firsts(&one), firsts(&two)), (vec![30], vec![30]));
        let changes = latch.changes();
        read(&latch, &recorded, 10, 12);
        assert_eq!(latch.changes(), changes, "nothing new");
        assert!(Arc::ptr_eq(&latch.left_out(&recorded), &one));
        assert!(Arc::ptr_eq(&latch.left_out(&other), &two));
        read(&latch, &recorded, 35, 35);
        assert!(latch.changes() > changes);
        assert!(latch.left_out(&recorded).is_empty());
    }

    #[test]
    fn a_batch_above_every_record_changes_nothing() {
        let latch = Latch::default();
        let recorded: List = [range(10, 19, None)].into();
        read(&latch, &recorded, 20, 29);
        read(&latch, &[], 10, 19);
        assert_eq!((latch.changes(), latch.holds_any()), (0, false));
    }

    fn row(sequence: u64) -> FoundFact {
        FoundFact {
            position: p(sequence),
            received_at: 0,
            row: kvik_log::facts::FactRow {
                series_id: 1,
                t: 0,
                quality: kvik_log::facts::Quality::Good,
                flags: Default::default(),
                value: kvik_log::facts::Value::F64(0),
                changed_at: None,
            },
        }
    }

    /// The first position of each range to read for a lookup that returned `rows`, with the row that asks for it.
    fn unread(latch: &Latch, recorded: &[LostRange], rows: &[u64]) -> Vec<(u64, u64)> {
        let facts: Vec<_> = rows.iter().map(|s| row(*s)).collect();
        let ranges = latch.unread(recorded, &facts, |p| p.sequence >= 90);
        ranges
            .iter()
            .map(|(r, p)| (r.first.1, p.sequence))
            .collect()
    }

    fn whole(batches: &[(u64, u64, u64)]) -> Vec<WholeBatch> {
        let whole = batches.iter().map(|&(offset, first, last)| WholeBatch {
            file_id: 1,
            offset,
            first: p(first),
            last: p(last),
        });
        whole.collect()
    }

    /// What a lookup that returned `row` and began at the latch as it is notes of `recorded[range]`.
    fn note(
        latch: &Latch,
        recorded: &[LostRange],
        range: usize,
        batches: &[(u64, u64, u64)],
        row: u64,
    ) {
        let cleared = latch.held_cleared();
        let row = Some(p(row));
        latch.read_range(recorded, &recorded[range], &whole(batches), row, cleared);
    }

    fn scan_again(latch: &Latch) -> Vec<u64> {
        latch.lock().scan_again.clone()
    }

    #[test]
    fn a_lookup_names_each_range_it_returned_an_unheld_row_of_once_with_that_row() {
        let latch = Latch::default();
        let recorded = [
            range(10, 19, None),
            range(15, 17, None),
            range(30, 39, None),
            range(50, 59, None),
        ];
        assert_eq!(unread(&latch, &recorded, &[]), []);
        assert_eq!(unread(&latch, &[], &[10]), []);
        assert_eq!(unread(&latch, &recorded, &[9, 20, 29, 40, 60]), []);
        let rows = [9, 10, 16, 19, 39, 40];
        assert_eq!(
            unread(&latch, &recorded, &rows),
            [(10, 10), (15, 16), (30, 39)]
        );
        read(&latch, &recorded, 10, 12);
        assert_eq!(unread(&latch, &recorded, &[10, 12]), []);
        assert_eq!(unread(&latch, &recorded, &[12, 13]), [(10, 13)]);
    }

    /// Q-10445.
    #[test]
    fn a_compacted_range_is_never_read() {
        let latch = Latch::default();
        let recorded = [range(10, 19, Some(10)), range(90, 99, None)];
        assert_eq!(
            unread(&latch, &recorded, &[12, 95]),
            [],
            "a file's, one served"
        );
        let recorded = [range(80, 99, None)];
        assert_eq!(unread(&latch, &recorded, &[92, 95]), []);
        assert_eq!(unread(&latch, &recorded, &[85, 95]), [(80, 85)]);
    }

    #[test]
    fn a_range_read_is_one_change_that_holds_each_of_its_batches_with_its_place() {
        let latch = Latch::default();
        let recorded: List = [range(10, 19, None)].into();
        let changes = latch.changes();
        note(&latch, &recorded, 0, &[(100, 10, 12), (130, 13, 15)], 11);
        assert_eq!(latch.changes(), changes + 1);
        assert!(latch.left_out(&recorded).is_empty());
        assert_eq!(unread(&latch, &recorded, &[10, 12, 13, 15]), []);
        note(&latch, &recorded, 0, &[(100, 10, 12), (130, 13, 15)], 11);
        assert_eq!(latch.changes(), changes + 1, "nothing new");
        let pass = |a, z| latch.judge(0, |_, _, _| true, 1, a, z);
        pass(100, 130);
        assert!(latch.left_out(&recorded).is_empty(), "the other stands");
        pass(130, 160);
        assert_eq!(firsts(&latch.left_out(&recorded)), [10]);
    }

    #[test]
    fn a_row_no_batch_covers_is_held_alone() {
        let latch = Latch::default();
        let recorded: List = [range(10, 19, None), range(30, 39, None)].into();
        note(&latch, &recorded, 0, &[(130, 13, 15)], 11);
        note(&latch, &recorded, 1, &[], 33);
        assert!(latch.left_out(&recorded).is_empty());
        assert_eq!(
            unread(&latch, &recorded, &[11, 12, 33, 34]),
            [],
            "not again"
        );
        latch.read_lost([&a_find(0, 33, 33)]);
        assert_eq!(firsts(&latch.left_out(&recorded)), [30]);
        assert_eq!(unread(&latch, &recorded, &[12, 34]), [(30, 34)]);
        let changes = latch.changes();
        let cleared = latch.held_cleared();
        latch.read_range(&recorded, &recorded[1], &[], None, cleared);
        assert_eq!(latch.changes(), changes, "no row to hold");
    }

    #[test]
    fn a_range_read_while_a_hold_was_cleared_is_not_noted() {
        let latch = Latch::default();
        let recorded: List = [range(10, 19, None), range(30, 39, None)].into();
        read(&latch, &recorded, 30, 39);
        let cleared = latch.held_cleared();
        latch.read_lost([&a_find(0, 30, 39)]);
        let batches = whole(&[(100, 10, 19)]);
        let read = |cleared| {
            latch.read_range(&recorded, &recorded[0], &batches, Some(p(10)), cleared);
            firsts(&latch.left_out(&recorded))
        };
        assert_eq!(read(cleared), [10, 30]);
        assert_eq!(read(latch.held_cleared()), [30]);
    }

    /// Two lookup readers: one keeps the region it passed over while a read finds it whole.
    #[test]
    fn a_lookup_begun_before_a_segment_was_to_be_scanned_again_takes_nothing_away() {
        let latch = Latch::default();
        let recorded: List = [range(10, 19, None)].into();
        let pass = |mark, file| assert!(latch.judge(mark, |_, _, _| true, file, 100, 200));
        pass(0, 1);
        read(&latch, &recorded, 10, 19);
        assert_eq!(scan_again(&latch), [1]);
        pass(0, 1);
        assert!(latch.left_out(&recorded).is_empty(), "begun before");
        assert_eq!(latch.held_cleared(), 0);
        pass(1, 1);
        assert_eq!(firsts(&latch.left_out(&recorded)), [10], "begun after");
    }

    #[test]
    fn a_segment_to_be_scanned_again_guards_no_other() {
        let latch = Latch::default();
        let mut recorded = [range(10, 19, None), range(30, 39, None)];
        recorded[1].file_id = 2;
        let recorded: List = recorded.into();
        assert!(latch.judge(0, |_, _, _| true, 2, 300, 400));
        read(&latch, &recorded, 10, 19);
        read(&latch, &recorded, 30, 39);
        assert_eq!(scan_again(&latch), [2]);
        assert!(latch.judge(0, |_, _, _| true, 1, 100, 200));
        assert_eq!(firsts(&latch.left_out(&recorded)), [10]);
    }

    #[test]
    fn a_batch_already_held_adds_no_segment_to_scan_again() {
        let latch = Latch::default();
        let recorded: List = [range(10, 19, None), range(30, 39, None)].into();
        // The other range of the segment stays lost, so each lookup passes it over.
        let pass = || latch.judge(0, |_, _, _| true, 1, 300, 400);
        pass();
        read(&latch, &recorded, 10, 19);
        assert_eq!(scan_again(&latch), [1]);
        for _ in 0..3 {
            pass();
            read(&latch, &recorded, 10, 19);
            note(&latch, &recorded, 0, &[(100, 10, 19)], 10);
        }
        assert_eq!(scan_again(&latch), [1]);
    }

    #[test]
    fn a_range_held_from_a_withdrawal_is_read_once_for_the_places_of_its_batches() {
        let latch = Latch::default();
        let recorded: List = [range(10, 19, None)].into();
        latch.set_recorded(&recorded);
        let find = a_find(0, 10, 19);
        let file_id = find.report.file_id.unwrap();
        latch.note(&[find]);
        latch.withdraw(file_id);
        assert!(latch.left_out(&recorded).is_empty());
        let changes = latch.changes();
        assert_eq!(unread(&latch, &recorded, &[12]), [(10, 12)]);
        note(&latch, &recorded, 0, &[(100, 10, 19)], 12);
        assert_eq!(unread(&latch, &recorded, &[12]), []);
        assert_eq!(latch.changes(), changes, "the answer is the same");
        let mark = scan_again(&latch).len();
        assert!(latch.judge(mark, |_, _, _| true, 1, 100, 200));
        assert_eq!(firsts(&latch.left_out(&recorded)), [10]);
    }
}
