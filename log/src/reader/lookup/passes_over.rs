use super::Caches;

fn seen(ids: &[u64]) -> Caches {
    let mut c = Caches::default();
    c.see(ids);
    c
}

#[test]
fn a_hole_of_segments_listed_before_and_never_stood_in_is_passed_over() {
    let mut c = seen(&[1, 2, 3, 4]);
    c.stood.insert(1);
    assert!(c.passes_over(1, 4));
}

#[test]
fn a_hole_holding_a_segment_a_fact_was_taken_from_is_not_passed_over() {
    let mut c = seen(&[1, 2, 3]);
    c.stood.insert(2);
    assert!(!c.passes_over(1, 3));
}

#[test]
fn a_hole_holding_a_segment_never_listed_is_not_passed_over() {
    assert!(!seen(&[1, 3]).passes_over(1, 3));
}

#[test]
fn adjacent_segments_are_never_passed_over() {
    assert!(!seen(&[1, 2]).passes_over(1, 2));
}
