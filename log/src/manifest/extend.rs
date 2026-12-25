//! The merge of a loss with the recorded losses it overlaps (`spec.md` §3 Order of a start step 4, Q-940, Q-1102).

use std::collections::BTreeSet;

use super::{LostRange, RecordPosition};

/// The record that stands for `l` beside `recorded`: one under the lowest identity it overlaps, spanning every loss it
/// bridges, or `l` itself; and whether that identity's records hold every position of `l` already.
pub fn extend_recorded<'a>(
    recorded: impl IntoIterator<Item = &'a LostRange>,
    l: &LostRange,
) -> (LostRange, bool) {
    let recorded: Vec<&LostRange> = recorded.into_iter().collect();
    // Positions, not bare sequences: a restore records losses of earlier generations here (Q-261).
    let overlapped: BTreeSet<RecordPosition> = recorded
        .iter()
        .filter(|r| r.first <= l.last && l.first <= r.last)
        .map(|r| r.identity)
        .collect();
    let mut rec = l.clone();
    let Some(&lowest) = overlapped.first() else {
        return (rec, false);
    };
    let held = recorded
        .iter()
        .filter(|r| r.identity == lowest)
        .map(|r| (r.first, r.last))
        .reduce(|(a, b), (c, d)| (a.min(c), b.max(d)))
        .is_some_and(|(lo, hi)| lo <= l.first && l.last <= hi);
    // Each end takes the commit time of the range or record that sets it (Q-1102).
    for r in recorded.iter().filter(|r| overlapped.contains(&r.identity)) {
        if r.first < rec.first {
            rec.first = r.first;
            rec.time_before = r.time_before;
        }
        if r.last > rec.last {
            rec.last = r.last;
            rec.time_after = r.time_after;
        }
    }
    rec.identity = lowest;
    rec.extends = true;
    (rec, held)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::LossCause;

    fn lost(identity: u64, first: u64, last: u64, times: (i64, i64)) -> LostRange {
        LostRange {
            identity: (1, identity),
            first: (1, first),
            last: (1, last),
            file_id: identity,
            offset: 64,
            length: 128,
            cause: LossCause::Corruption,
            boot_id: [1; 16],
            id_floor: 0,
            time_before: Some(times.0),
            time_after: Some(times.1),
            extends: false,
            stamp: None,
            positions: None,
        }
    }

    #[test]
    fn a_loss_that_meets_no_record_stands_for_itself() {
        let old = [lost(1, 1, 4, (0, 5)), lost(9, 9, 9, (8, 10))];
        let l = lost(5, 5, 8, (4, 9));
        assert_eq!(extend_recorded(&old, &l), (l, false));
    }

    #[test]
    fn a_loss_bridging_two_is_one_record_under_the_lowest_with_each_ends_time() {
        let old = [lost(8, 8, 12, (70, 130)), lost(2, 2, 5, (10, 60))];
        let l = lost(4, 4, 9, (30, 100));
        let (got, held) = extend_recorded(&old, &l);
        assert!(!held);
        assert_eq!(
            (got.identity, got.first, got.last),
            ((1, 2), (1, 2), (1, 12))
        );
        assert_eq!((got.time_before, got.time_after), (Some(10), Some(130)));
        assert!(got.extends);
        assert_eq!((got.file_id, got.offset, got.length), (4, 64, 128));
    }

    #[test]
    fn an_end_the_loss_itself_sets_keeps_its_own_time() {
        let old = [lost(3, 3, 5, (20, 60))];
        let (got, held) = extend_recorded(&old, &lost(4, 4, 9, (30, 100)));
        assert!(!held);
        assert_eq!((got.first, got.last), ((1, 3), (1, 9)));
        assert_eq!((got.time_before, got.time_after), (Some(20), Some(100)));
    }

    #[test]
    fn a_loss_is_held_only_by_the_records_of_the_lowest_identity_it_meets() {
        let l = lost(4, 4, 6, (30, 70));
        let one = [lost(2, 2, 4, (10, 50)), lost(2, 5, 7, (40, 80))];
        let (got, held) = extend_recorded(&one, &l);
        assert!(held, "two records of one identity");
        assert_eq!((got.first, got.last), ((1, 2), (1, 7)));
        let two = [lost(2, 2, 4, (10, 50)), lost(5, 4, 7, (30, 80))];
        assert!(!extend_recorded(&two, &l).1, "the higher identity holds it");
    }

    #[test]
    fn another_generations_range_with_the_same_sequences_is_not_met() {
        let mut old = lost(4, 4, 9, (30, 100));
        (old.identity.0, old.first.0, old.last.0) = (0, 0, 0);
        let l = lost(4, 4, 9, (31, 101));
        assert_eq!(extend_recorded([&old], &l), (l, false));
    }
}
