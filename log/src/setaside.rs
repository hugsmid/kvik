//! Positions a restore set aside (`spec.md` §8 Restore step 1): the batches of an earlier generation past the end
//! a restore record restored. Readers and the writer's scans skip them.

use crate::manifest::RecordPosition;

/// A restore record's generation and the end it restored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoredEnd {
    /// The generation the restore claimed.
    pub generation: u32,
    /// The last position it restored.
    pub end: RecordPosition,
}

/// The restored ends in force: a position is set aside when it lies past an end, in a generation below that end's
/// restore.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetAside {
    ends: Vec<RestoredEnd>,
}

impl SetAside {
    /// The set of `ends`.
    pub fn new(ends: Vec<RestoredEnd>) -> Self {
        Self { ends }
    }

    /// The ends, as given.
    pub fn ends(&self) -> &[RestoredEnd] {
        &self.ends
    }

    /// Whether `p` is set aside: some end has `p.0 < generation` and `p > end` (`spec.md` §8 Restore step 1).
    pub fn holds(&self, p: RecordPosition) -> bool {
        self.ends.iter().any(|e| p.0 < e.generation && p > e.end)
    }

    /// The last sequence of `generation` not set aside: 0 where all of it is, `None` where no end bounds it.
    pub fn through_of(&self, generation: u32) -> Option<u64> {
        self.ends
            .iter()
            .filter(|e| generation < e.generation && e.end.0 <= generation)
            .map(|e| if e.end.0 == generation { e.end.1 } else { 0 })
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn end(generation: u32, end: RecordPosition) -> RestoredEnd {
        RestoredEnd { generation, end }
    }

    #[test]
    fn nothing_is_set_aside_by_default() {
        let s = SetAside::default();
        assert!(s.ends().is_empty());
        assert!(!s.holds((0, 1)));
        assert!(!s.holds((u32::MAX, u64::MAX)));
    }

    #[test]
    fn positions_past_the_end_below_the_restores_generation_are_set_aside() {
        let s = SetAside::new(vec![end(1, (0, 10))]);
        assert!(!s.holds((0, 9)));
        assert!(!s.holds((0, 10)));
        assert!(s.holds((0, 11)));
        assert!(s.holds((0, u64::MAX)));
    }

    #[test]
    fn the_restores_own_generation_and_later_ones_are_never_set_aside() {
        let s = SetAside::new(vec![end(1, (0, 10))]);
        assert!(!s.holds((1, 1)));
        assert!(!s.holds((1, 11)));
        assert!(!s.holds((2, 0)));
    }

    #[test]
    fn a_carried_end_sets_aside_its_own_older_generation() {
        let s = SetAside::new(vec![end(2, (1, 5)), end(1, (0, 10))]);
        assert!(s.holds((0, 11)));
        assert!(!s.holds((0, 10)));
        assert!(!s.holds((1, 5)));
        assert!(s.holds((1, 6)));
        assert!(!s.holds((2, 6)));
        assert_eq!(s.ends().len(), 2);
    }

    #[test]
    fn a_generation_is_in_force_up_to_the_lowest_end_that_bounds_it() {
        assert_eq!(SetAside::default().through_of(0), None);
        let s = SetAside::new(vec![end(2, (1, 5)), end(1, (0, 10))]);
        assert_eq!(s.through_of(0), Some(10));
        assert_eq!(s.through_of(1), Some(5));
        assert_eq!(s.through_of(2), None);
        // The second restore was made from generation 0 again, below the first one's end.
        let s = SetAside::new(vec![end(2, (0, 7)), end(1, (0, 10))]);
        assert_eq!(s.through_of(0), Some(7));
        assert_eq!(s.through_of(1), Some(0));
        for s in [s, SetAside::new(vec![end(3, (1, 4)), end(1, (0, 2))])] {
            for g in 0..4 {
                for q in 1..12 {
                    let kept = s.through_of(g).is_none_or(|last| q <= last);
                    assert_eq!(s.holds((g, q)), !kept, "{s:?} {g}:{q}");
                }
            }
        }
    }
}
