use super::*;

fn p(generation: u32, sequence: u64) -> LogPos {
    LogPos {
        generation,
        sequence,
    }
}

fn through(c: u64) -> impl Fn(LogPos) -> bool {
    move |q: LogPos| q.generation == 0 && q.sequence <= c
}

#[test]
fn a_range_one_live_file_holds_is_served_whole() {
    let ranges = [(p(0, 1), p(0, 10))];
    assert_eq!(
        first_unserved(&through(10), &ranges, p(0, 2), p(0, 4)),
        None
    );
    assert_eq!(
        first_unserved(&through(10), &ranges, p(0, 1), p(0, 10)),
        None
    );
}

#[test]
fn a_range_two_adjacent_files_hold_is_served_whole() {
    let ranges = [(p(0, 1), p(0, 5)), (p(0, 6), p(0, 10))];
    assert_eq!(
        first_unserved(&through(10), &ranges, p(0, 3), p(0, 8)),
        None
    );
}

#[test]
fn a_range_straddling_c_g_is_unserved_from_just_above_it() {
    let ranges = [(p(0, 1), p(0, 10))];
    assert_eq!(
        first_unserved(&through(10), &ranges, p(0, 8), p(0, 14)),
        Some(p(0, 11))
    );
}

#[test]
fn a_position_at_or_below_c_g_no_usable_file_holds_is_unserved() {
    let ranges = [(p(0, 1), p(0, 4)), (p(0, 7), p(0, 10))];
    assert_eq!(
        first_unserved(&through(10), &ranges, p(0, 2), p(0, 9)),
        Some(p(0, 5))
    );
    assert_eq!(
        first_unserved(&through(10), &[], p(0, 2), p(0, 3)),
        Some(p(0, 2))
    );
}

#[test]
fn a_range_above_c_g_is_unserved_from_its_first_position() {
    let ranges = [(p(0, 1), p(0, 10))];
    assert_eq!(
        first_unserved(&through(4), &ranges, p(0, 6), p(0, 8)),
        Some(p(0, 6))
    );
}
