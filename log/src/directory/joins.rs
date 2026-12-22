//! Which sealed segments follow one another with none missing between them (`format.md` A.18 Contiguity), judged for a
//! whole root or group in one pass over its lost ranges (Q-13042).

use super::logdir::{Group, LostEntry};
use crate::setaside::RestoredEnd;
use crate::writer::Position;

/// The lost ranges and restored ends of one root, ordered for [`Joins::follow`].
pub(super) struct Joins<'a> {
    /// `(generation, first, last)`, ascending; within a generation no two overlap or touch.
    lost: Vec<(u32, u64, u64)>,
    restored: &'a [RestoredEnd],
    /// Whether `restored` ascends by generation, as a root that was checked has it; if not, all of it is searched.
    ordered: bool,
}

impl<'a> Joins<'a> {
    pub(super) fn new(lost: &[LostEntry], restored: &'a [RestoredEnd]) -> Self {
        let mut ranges: Vec<_> = lost
            .iter()
            .map(|l| (l.first.generation, l.first.sequence, l.last.sequence))
            .filter(|&(_, first, last)| first <= last)
            .collect();
        ranges.sort_unstable();
        let mut merged: Vec<(u32, u64, u64)> = Vec::new();
        for (generation, first, last) in ranges {
            match merged.last_mut() {
                Some(m) if m.0 == generation && first <= m.2.saturating_add(1) => {
                    m.2 = m.2.max(last);
                }
                _ => merged.push((generation, first, last)),
            }
        }
        Joins {
            lost: merged,
            restored,
            ordered: restored.is_sorted_by_key(|r| r.generation),
        }
    }

    /// Whether the lost ranges of `generation` between them cover every sequence from `from` to `to`.
    fn covered(&self, generation: u32, from: u64, to: u64) -> bool {
        if from > to {
            return true;
        }
        let n = self
            .lost
            .partition_point(|&(g, first, _)| (g, first) <= (generation, from));
        n.checked_sub(1)
            .map(|i| self.lost[i])
            .is_some_and(|(g, _, last)| g == generation && last >= to)
    }

    /// The restored ends of the generations above `prev` up to `next`.
    fn restored_between(&self, prev: u32, next: u32) -> impl Iterator<Item = &'a RestoredEnd> {
        let ends = if self.ordered {
            let from = self.restored.partition_point(|r| r.generation <= prev);
            let to = self.restored.partition_point(|r| r.generation <= next);
            &self.restored[from..to]
        } else {
            self.restored
        };
        ends.iter()
            .filter(move |r| r.generation > prev && r.generation <= next)
    }

    /// [`joins`] by these ranges and ends.
    pub(super) fn follow(&self, prev: Position, next: Position) -> bool {
        if next.generation == prev.generation {
            return next.sequence > prev.sequence
                && self.covered(prev.generation, prev.sequence + 1, next.sequence - 1);
        }
        if next.generation < prev.generation || next.sequence == 0 {
            return false;
        }
        let mut end: Option<u64> = None;
        for r in self.restored_between(prev.generation, next.generation) {
            if r.end.0 == prev.generation {
                end = Some(end.map_or(r.end.1, |e| e.min(r.end.1)));
            } else if r.end.0 > prev.generation && r.end.0 < next.generation && r.end.1 > 0 {
                return false;
            }
        }
        end.is_some_and(|e| prev.sequence >= e)
            && self.covered(next.generation, 1, next.sequence - 1)
    }

    /// [`contiguous`] by these ranges and ends.
    pub(super) fn contiguous(&self, g: &Group) -> bool {
        g.segments
            .windows(2)
            .all(|w| self.follow(w[0].last(), w[1].first()))
    }
}

/// Whether a segment starting at `next` follows one ending at `prev` with no sealed segment between (A.18
/// Contiguity). Within a generation, `next` is the position after `prev` or lost ranges cover every position between
/// them. Across generations, `next` starts its generation in the same way from sequence 1, `prev` reaches its
/// generation's restored end, and no generation between them held a position.
pub fn joins(prev: Position, next: Position, lost: &[LostEntry], restored: &[RestoredEnd]) -> bool {
    Joins::new(lost, restored).follow(prev, next)
}

/// Whether a group's records follow one another with no sealed segment between them.
pub fn contiguous(g: &Group, lost: &[LostEntry], restored: &[RestoredEnd]) -> bool {
    Joins::new(lost, restored).contiguous(g)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use proptest::prelude::*;

    use super::*;
    use crate::block::MAX_BODY_LEN;
    use crate::directory::Frame;
    use crate::directory::logdir::{GROUP_SEGMENTS, GroupEntry, RESIDENCE_HOT, Root};

    /// A.18 Contiguity as a scan of every entry at each step.
    mod by_scan {
        use super::*;

        pub fn joins(
            prev: Position,
            next: Position,
            lost: &[LostEntry],
            restored: &[RestoredEnd],
        ) -> bool {
            if next.generation == prev.generation {
                return next.sequence > prev.sequence
                    && covered(prev.generation, prev.sequence + 1, next.sequence - 1, lost);
            }
            if next.generation < prev.generation || next.sequence == 0 {
                return false;
            }
            let between = |r: &&RestoredEnd| {
                r.generation > prev.generation && r.generation <= next.generation
            };
            let end = restored
                .iter()
                .filter(between)
                .filter(|r| r.end.0 == prev.generation)
                .map(|r| r.end.1)
                .min();
            let skipped_held = restored
                .iter()
                .filter(between)
                .any(|r| r.end.0 > prev.generation && r.end.0 < next.generation && r.end.1 > 0);
            end.is_some_and(|e| prev.sequence >= e)
                && !skipped_held
                && covered(next.generation, 1, next.sequence - 1, lost)
        }

        pub fn covered(generation: u32, from: u64, to: u64, lost: &[LostEntry]) -> bool {
            let mut need = from;
            while need <= to {
                let reach = lost
                    .iter()
                    .filter(|l| l.first.generation == generation && l.first.sequence <= need)
                    .map(|l| l.last.sequence)
                    .filter(|&last| last >= need)
                    .max();
                match reach {
                    Some(last) if last >= to => return true,
                    Some(last) => need = last + 1,
                    None => return false,
                }
            }
            true
        }
    }

    fn p(generation: u32, sequence: u64) -> Position {
        Position {
            generation,
            sequence,
        }
    }

    fn lost(generation: u32, first: u64, last: u64) -> LostEntry {
        LostEntry {
            first: p(generation, first),
            last: p(generation, last),
            file_id: 0,
            cause: 1,
        }
    }

    fn end(generation: u32, end: (u32, u64)) -> RestoredEnd {
        RestoredEnd { generation, end }
    }

    #[test]
    fn lost_ranges_join_a_gap_only_when_they_cover_all_of_it_between_them() {
        assert!(joins(p(0, 10), p(0, 31), &[lost(0, 11, 30)], &[]));
        assert!(joins(
            p(0, 10),
            p(0, 31),
            &[lost(0, 21, 30), lost(0, 11, 20)],
            &[]
        ));
        assert!(joins(
            p(0, 10),
            p(0, 31),
            &[lost(0, 5, 25), lost(0, 18, 40)],
            &[]
        ));
        assert!(!joins(p(0, 10), p(0, 31), &[lost(0, 11, 20)], &[]));
        assert!(!joins(p(0, 10), p(0, 31), &[lost(0, 15, 30)], &[]));
        assert!(!joins(
            p(0, 10),
            p(0, 31),
            &[lost(0, 11, 19), lost(0, 21, 30)],
            &[]
        ));
        assert!(!joins(p(0, 10), p(0, 31), &[lost(1, 11, 30)], &[]));
    }

    #[test]
    fn a_later_generation_joins_from_its_first_position_once_the_earlier_reaches_its_restored_end()
    {
        let ends = [end(1, (0, 100))];
        assert!(joins(p(0, 100), p(1, 1), &[], &ends));
        assert!(
            joins(p(0, 120), p(1, 1), &[], &ends),
            "a segment past the end, set aside"
        );
        assert!(!joins(p(0, 100), p(1, 500), &[], &ends));
        assert!(joins(p(0, 100), p(1, 500), &[lost(1, 1, 499)], &ends));
        assert!(
            !joins(p(0, 50), p(1, 1), &[], &ends),
            "51 to 100 restored and not listed"
        );
        assert!(
            !joins(p(0, 100), p(1, 1), &[], &[]),
            "no restore record for the change"
        );
        assert!(!joins(p(1, 1), p(0, 2), &[], &ends));
    }

    #[test]
    fn a_skipped_generation_joins_only_when_it_held_no_position() {
        let empty = [end(1, (0, 100)), end(2, (0, 100))];
        assert!(joins(p(0, 100), p(2, 1), &[], &empty));
        let held = [end(1, (0, 100)), end(2, (1, 40))];
        assert!(!joins(p(0, 100), p(2, 1), &[], &held));
    }

    /// Small sequences that meet often, and the top of the range.
    fn sequence() -> impl Strategy<Value = u64> {
        prop_oneof![9 => 0..24u64, 1 => u64::MAX - 3..=u64::MAX]
    }

    fn a_lost_entry() -> impl Strategy<Value = LostEntry> {
        (0..4u32, sequence(), 0..4u32, 0..6u64, sequence(), 0..4u8).prop_map(
            |(generation, first, last_generation, len, far, shape)| LostEntry {
                first: p(generation, first),
                last: match shape {
                    0 => p(last_generation, far),
                    _ => p(generation, first.saturating_add(len)),
                },
                file_id: 0,
                cause: 1,
            },
        )
    }

    fn some_ends() -> impl Strategy<Value = Vec<RestoredEnd>> {
        let one = (0..5u32, 0..5u32, prop_oneof![Just(0), sequence()])
            .prop_map(|(generation, of, at)| end(generation, (of, at)));
        (prop::collection::vec(one, 0..6), any::<bool>()).prop_map(|(mut v, ordered)| {
            if ordered {
                v.sort_by_key(|r| r.generation);
                v.dedup_by_key(|r| r.generation);
            }
            v
        })
    }

    proptest! {
        #[test]
        fn merged_ranges_answer_as_the_scan_of_every_entry_does(
            lost in prop::collection::vec(a_lost_entry(), 0..12),
            restored in some_ends(),
        ) {
            let merged = Joins::new(&lost, &restored);
            let sequences = || (0..26).chain(u64::MAX - 4..=u64::MAX);
            for generation in 0..4 {
                for from in sequences() {
                    for to in sequences() {
                        prop_assert_eq!(
                            merged.covered(generation, from, to),
                            by_scan::covered(generation, from, to, &lost),
                            "{} from {} to {}", generation, from, to
                        );
                    }
                }
            }
            for (a, b) in (0..5).flat_map(|a| (0..5).map(move |b| (a, b))) {
                for s in sequences() {
                    for t in [0, 1, 2, 9, u64::MAX] {
                        let (prev, next) = (p(a, s), p(b, t));
                        prop_assert_eq!(
                            merged.follow(prev, next),
                            by_scan::joins(prev, next, &lost, &restored),
                            "{:?} to {:?}", prev, next
                        );
                    }
                }
            }
        }
    }

    fn group(number: u32, first: Position) -> GroupEntry {
        GroupEntry {
            number,
            segment_count: GROUP_SEGMENTS as u32,
            first_file_id: 0,
            last_file_id: 0,
            first,
            last: first,
            first_commit_time: 0,
            last_commit_time: 0,
            residence: RESIDENCE_HOT,
            body_crc32c: 0,
        }
    }

    /// Decodes a root of `groups` in a thread of its own, so one judged group times entries fails and does not wait.
    fn is_judged_in_time(
        groups: Vec<GroupEntry>,
        lost: Vec<LostEntry>,
        restored: Vec<RestoredEnd>,
    ) {
        let root = Root {
            epoch: 1,
            manifest_end: 0,
            manifest_crc32c: 0,
            through: groups.last().unwrap().last,
            segment_count: groups.len() as u64 * GROUP_SEGMENTS as u64,
            stamp: None,
            compacted_through: None,
            groups,
            lost,
            quarantined: vec![],
            restored,
        };
        assert!(root.encode_body().len() > MAX_BODY_LEN as usize * 9 / 10);
        let frame = Frame {
            generation: 0,
            file_id: 1,
            written_at: 0,
        };
        let bytes = root.encode(frame, [1; 16]).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(Root::decode(&bytes, &[1; 16]).is_ok()));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(20)),
            Ok(true),
            "the root is not judged in one pass over its entries"
        );
    }

    #[test]
    fn a_root_at_the_body_limit_is_judged_within_the_restart_budget() {
        const GROUPS: u32 = 100_000;
        const GENERATIONS: u32 = 190_000;
        // Each group one position, two lost ranges between it and the next.
        let groups = (0..GROUPS)
            .map(|i| group(i, p(0, u64::from(i) * 5 + 1)))
            .collect();
        let ranges = (0..u64::from(GROUPS))
            .flat_map(|i| [lost(0, i * 5 + 2, i * 5 + 3), lost(0, i * 5 + 4, i * 5 + 5)])
            .collect();
        is_judged_in_time(groups, ranges, vec![]);

        // Each group a generation of its own.
        let groups = (0..GENERATIONS).map(|i| group(i, p(i, 1))).collect();
        let ends = (1..GENERATIONS).map(|i| end(i, (i - 1, 1))).collect();
        is_judged_in_time(groups, vec![], ends);
    }
}
