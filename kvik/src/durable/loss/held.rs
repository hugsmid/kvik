//! Which recorded losses the nodes of a tree root leave out, as far as this process has read the log (spec §7,
//! Q-13773): a recorded range whose batches read whole again is folded like any other, so it is not left out until it
//! is found lost once more. A range the process has not read counts as lost: at worst one discard.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use kvik_log::manifest::LostRange;
use kvik_log::reader::ReadEvent;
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
    /// The positions of each batch a scan read whole inside a recorded range, by segment and offset; kept once lost.
    batches: BTreeMap<(u64, u64), (LogPos, LogPos)>,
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
        }
    }

    /// Whether it changed anything.
    fn remove(&mut self, first: LogPos, last: LogPos) -> bool {
        let over = self.over(first, last);
        if over.is_empty() {
            return false;
        }
        self.spans.drain(over);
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

    pub(super) fn lose_held(&mut self, first: LogPos, last: LogPos) {
        if self.held.remove(first, last) {
            self.standing.changed();
        }
    }
}

impl Latch {
    /// Notes that the batch `first..=last` read whole, if it reaches a range of the log in `recorded`, the manifest's.
    pub(crate) fn read_whole(&self, recorded: &[LostRange], first: LogPos, last: LogPos) {
        if last < first || !recorded.iter().any(|r| log_range_reached(r, first, last)) {
            return;
        }
        let mut s = self.lock();
        s.scan_passed_again(recorded, first, last);
        if s.held.insert(first, last) {
            s.standing.changed();
        }
    }

    /// [`Latch::read_whole`] of each batch of `events`: each is compared with every range of `recorded`, few in a store.
    pub(crate) fn read_events(&self, recorded: &[LostRange], events: &[ReadEvent]) {
        if recorded.is_empty() {
            return;
        }
        for e in events {
            if let ReadEvent::Batch(b) = e
                && recorded
                    .iter()
                    .any(|r| log_range_reached(r, b.first, b.last))
            {
                let place = ((b.file_id, b.offset), (b.first, b.last));
                self.lock().held.batches.extend([place]);
                self.read_whole(recorded, b.first, b.last);
            }
        }
    }

    /// Notes that a lookup passed over `start..end` of segment `file_id`, which a recorded range holds: the batches
    /// read whole that begin there are lost again. The others of that range are not, or a range of which one batch
    /// stays lost would change at every lookup.
    pub(super) fn passed_over(&self, file_id: u64, start: u64, end: u64) {
        let mut s = self.lock();
        s.held.passed.insert(file_id);
        if s.held.spans.is_empty() {
            return;
        }
        let begin = s.held.batches.range((file_id, start)..(file_id, end));
        for (first, last) in begin.map(|(_, b)| *b).collect::<Vec<_>>() {
            s.lose_held(first, last);
        }
    }

    /// [`Latch::read_whole`] of facts looked up at `rows`, all read from the log: one is noted for each range that no
    /// batch read whole reaches yet.
    pub(crate) fn read_rows(
        &self,
        recorded: &[LostRange],
        rows: impl Iterator<Item = LogPos> + Clone,
    ) {
        for r in recorded {
            if let Some(p) = rows.clone().find(|&p| log_range_reached(r, p, p))
                && !self.lock().held.reaches(r)
            {
                self.read_whole(std::slice::from_ref(r), p, p);
            }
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

    fn firsts(l: &List) -> Vec<u64> {
        l.iter().map(|r| r.first.1).collect()
    }

    #[test]
    fn a_batch_inside_a_range_of_a_compacted_file_is_not_held() {
        let latch = Latch::default();
        let recorded: List = [range(10, 19, Some(10)), range(30, 39, None)].into();
        latch.read_whole(&recorded, p(12), p(14));
        assert!(!latch.holds_any());
        latch.read_whole(&recorded, p(19), p(30));
        assert_eq!(firsts(&latch.left_out(&recorded)), [10], "the log's alone");
    }

    #[test]
    fn a_find_clears_only_the_spans_it_overlaps() {
        for noted in [true, false] {
            let latch = Latch::default();
            let recorded: List = [range(10, 19, None), range(30, 39, None)].into();
            latch.read_whole(&recorded, p(10), p(19));
            latch.read_whole(&recorded, p(30), p(39));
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
        latch.read_whole(&recorded, p(10), p(10));
        latch.read_whole(&recorded, p(10), p(14));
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
        let pass = |a, z| assert!(latch.judge(|_, _, _| true, 1, a, z));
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
        // A row looked up again does not say where its batch lies; the scan did.
        latch.read_rows(&recorded, [p(35)].into_iter());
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
        latch.read_whole(&recorded, p(10), p(12));
        let (one, two) = (latch.left_out(&recorded), latch.left_out(&other));
        assert_eq!((firsts(&one), firsts(&two)), (vec![30], vec![30]));
        let changes = latch.changes();
        latch.read_whole(&recorded, p(10), p(12));
        assert_eq!(latch.changes(), changes, "nothing new");
        assert!(Arc::ptr_eq(&latch.left_out(&recorded), &one));
        assert!(Arc::ptr_eq(&latch.left_out(&other), &two));
        latch.read_whole(&recorded, p(35), p(35));
        assert!(latch.changes() > changes);
        assert!(latch.left_out(&recorded).is_empty());
    }

    #[test]
    fn a_batch_above_every_record_changes_nothing() {
        let latch = Latch::default();
        let recorded: List = [range(10, 19, None)].into();
        latch.read_whole(&recorded, p(20), p(29));
        latch.read_whole(&[], p(10), p(19));
        assert_eq!((latch.changes(), latch.holds_any()), (0, false));
    }

    #[test]
    fn rows_hold_a_range_once_and_none_a_batch_already_reaches() {
        let latch = Latch::default();
        let recorded: List = [range(10, 19, None), range(30, 39, None)].into();
        latch.read_whole(&recorded, p(10), p(12));
        let changes = latch.changes();
        latch.read_rows(&recorded, [p(15), p(25)].into_iter());
        assert_eq!(latch.changes(), changes);
        latch.read_rows(&recorded, [p(25), p(33), p(34)].into_iter());
        assert_eq!(latch.changes(), changes + 1);
        assert!(latch.left_out(&recorded).is_empty());
    }
}
