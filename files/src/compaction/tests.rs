use std::collections::BTreeSet;

use super::prefix;
use crate::catalogue::Catalogue;
use crate::desc::{FileRef, kind};

fn seg(file_id: u64) -> FileRef {
    FileRef {
        kind: kind::LOG_SEGMENT,
        file_id,
    }
}

fn prefix_of(segs: &[(u64, u64, u64)], named: &[u64]) -> (Option<u64>, Option<u64>) {
    let segs: Vec<_> = segs.iter().map(|&(a, b, id)| (a, b, seg(id))).collect();
    assert!(segs.is_sorted());
    let named: BTreeSet<_> = named.iter().copied().map(seg).collect();
    let p = prefix(&Catalogue::new(), &segs, &named);
    (p.end, p.skipped.map(|f| f.file_id))
}

#[test]
fn a_segment_inside_a_named_one_listed_after_it_at_the_same_start_counts_as_named() {
    assert_eq!(prefix_of(&[(1, 5, 1), (1, 10, 2)], &[2]), (Some(10), None));
    assert_eq!(
        prefix_of(&[(1, 5, 1), (1, 7, 3), (1, 10, 2), (11, 12, 4)], &[2]),
        (Some(10), None)
    );
}

#[test]
fn a_copy_inside_a_named_range_counts_as_named_and_one_past_its_end_does_not() {
    let segs = [(1, 20, 1), (5, 10, 2), (15, 21, 3)];
    assert_eq!(prefix_of(&segs, &[1]), (Some(20), None));
    // The named segment is the one with the furthest end, not the one listed last.
    let segs = [(1, 20, 1), (2, 3, 2), (15, 20, 3), (16, 30, 4)];
    assert_eq!(prefix_of(&segs, &[1, 2]), (Some(20), None));
}

#[test]
fn a_segment_starting_below_the_named_one_that_ends_past_it_is_the_skipped_one() {
    let segs = [(1, 10, 1), (5, 20, 2)];
    assert_eq!(prefix_of(&segs, &[2]), (None, Some(1)));
}

#[test]
fn a_gap_with_a_covered_segment_after_it_ends_the_prefix_at_the_gap() {
    let segs = [(1, 10, 1), (11, 20, 2), (21, 30, 3), (31, 40, 4)];
    assert_eq!(prefix_of(&segs, &[1, 3]), (Some(10), Some(2)));
    // Covered by the named range alone.
    let segs = [(1, 20, 1), (2, 25, 2), (3, 4, 3)];
    assert_eq!(prefix_of(&segs, &[1]), (Some(20), Some(2)));
    assert_eq!(prefix_of(&segs, &[]), (None, None));
}
