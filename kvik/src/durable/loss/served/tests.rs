use super::*;
use crate::types::Position;

fn p(generation: u32, sequence: u64) -> LogPos {
    LogPos {
        generation,
        sequence,
    }
}

fn through(c: u64) -> impl Fn(u32) -> Option<u64> {
    move |g| (g == 0).then_some(c)
}

#[test]
fn a_range_one_live_file_holds_is_served_whole() {
    let good = [(p(0, 1), p(0, 10))];
    assert_eq!(
        first_unserved(&through(10), &good, &[], p(0, 2), p(0, 4)),
        None
    );
    assert_eq!(
        first_unserved(&through(10), &good, &[], p(0, 1), p(0, 10)),
        None
    );
}

#[test]
fn a_range_two_adjacent_files_hold_is_served_whole() {
    let good = [(p(0, 1), p(0, 5)), (p(0, 6), p(0, 10))];
    assert_eq!(
        first_unserved(&through(10), &good, &[], p(0, 3), p(0, 8)),
        None
    );
}

#[test]
fn a_range_straddling_c_g_is_unserved_from_just_above_it() {
    let good = [(p(0, 1), p(0, 14))];
    assert_eq!(
        first_unserved(&through(10), &good, &[], p(0, 8), p(0, 14)),
        Some(p(0, 11))
    );
}

#[test]
fn a_position_at_or_below_c_g_no_usable_file_holds_is_unserved() {
    let good = [(p(0, 1), p(0, 4)), (p(0, 7), p(0, 10))];
    assert_eq!(
        first_unserved(&through(10), &good, &[], p(0, 2), p(0, 9)),
        Some(p(0, 5))
    );
    assert_eq!(
        first_unserved(&through(10), &[], &[], p(0, 2), p(0, 3)),
        Some(p(0, 2))
    );
}

#[test]
fn a_range_above_c_g_is_unserved_from_its_first_position() {
    let good = [(p(0, 1), p(0, 10))];
    assert_eq!(
        first_unserved(&through(4), &good, &[], p(0, 6), p(0, 8)),
        Some(p(0, 6))
    );
}

#[test]
fn a_withheld_or_unusable_range_inside_a_usable_file_is_unserved_from_its_start() {
    let good = [(p(0, 1), p(0, 10))];
    let bad = [(p(0, 6), p(0, 7))];
    assert_eq!(
        first_unserved(&through(10), &good, &bad, p(0, 2), p(0, 9)),
        Some(p(0, 6))
    );
    assert_eq!(
        first_unserved(&through(10), &good, &bad, p(0, 7), p(0, 9)),
        Some(p(0, 7))
    );
    assert_eq!(
        first_unserved(&through(10), &good, &bad, p(0, 8), p(0, 10)),
        None
    );
    assert_eq!(
        first_unserved(&through(10), &good, &bad, p(0, 2), p(0, 5)),
        None
    );
}

fn lost(first: u64, last: u64) -> LossReport {
    LossReport {
        identity: Position::new(0, first),
        kind: LossKind::DataLost,
        cause: crate::LossCause::Corruption,
        first: Some(Position::new(0, first)),
        last: Some(Position::new(0, last)),
        file_id: None,
        bytes: 0,
        readable_commit_blocks: 0,
        mark_state: crate::MarkState::Readable,
        boot_id: None,
        commit_time_before: Some(crate::Timestamp(5)),
        commit_time_after: None,
        state: None,
        cursors_missing: Vec::new(),
        recorded: true,
        acknowledged: false,
        absorbed: Vec::new(),
    }
}

/// Two files of one run (two days), positions 1..=10, C(g) = 10.
fn two_files() -> Chunks {
    Chunks::of_ranges(
        &[(0, 10)],
        &[(1, (p(0, 1), p(0, 10))), (2, (p(0, 4), p(0, 4)))],
        &[],
    )
}

fn after(chunks: &Chunks, usable: &dyn Fn((u32, u64)) -> bool, r: LossReport) -> Vec<LossReport> {
    let mut v = vec![r];
    unserved(&mut v, chunks, usable);
    v
}

#[test]
fn a_report_served_in_its_lower_part_keeps_its_identity_starts_above_it_and_drops_its_commit_time_before()
 {
    let v = after(&two_files(), &|_| true, lost(8, 12));
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].identity, Position::new(0, 8));
    assert_eq!(v[0].first, Some(Position::new(0, 11)));
    assert_eq!(v[0].commit_time_before, None);
    let v = after(&two_files(), &|_| true, lost(11, 12));
    assert_eq!(
        v[0].commit_time_before,
        Some(crate::Timestamp(5)),
        "untrimmed"
    );
}

#[test]
fn a_position_held_by_an_unusable_file_of_a_run_is_reported_though_a_sibling_spans_it() {
    assert!(after(&two_files(), &|_| true, lost(4, 4)).is_empty());
    let v = after(&two_files(), &|f| f != (0, 2), lost(4, 4));
    assert_eq!(v.len(), 1);
    assert!(after(&two_files(), &|f| f != (0, 2), lost(5, 6)).is_empty());
}

#[test]
fn a_position_in_a_withheld_range_is_reported() {
    let c = Chunks::of_ranges(
        &[(0, 10)],
        &[(1, (p(0, 1), p(0, 10)))],
        &[(p(0, 3), p(0, 5))],
    );
    assert_eq!(after(&c, &|_| true, lost(4, 4)).len(), 1);
    assert!(after(&c, &|_| true, lost(6, 9)).is_empty());
}

/// Q-12878, Q-13862: live files serve the whole range by the time a loss is restored, and may once one was closed.
#[test]
fn a_restored_or_closed_loss_that_is_served_whole_stays_listed_with_its_whole_range() {
    let at = |state, first, last| {
        let l = LossReport {
            state: Some(state),
            ..lost(first, last)
        };
        after(&two_files(), &|_| true, l)
    };
    let restored = LossState::Closed(Closed::Restored { positions: 7 });
    for s in [restored, LossState::Copying] {
        for (first, last) in [(2, 6), (8, 12)] {
            let v = at(s, first, last);
            assert_eq!(v.len(), 1, "{s:?}");
            assert_eq!(v[0].first, Some(Position::new(0, first)), "{s:?}");
            assert_eq!(v[0].commit_time_before, Some(crate::Timestamp(5)));
        }
    }
    for s in [Closed::Operator, Closed::ResendEnded] {
        let v = at(LossState::Closed(s), 2, 6);
        let whole = (Some(Position::new(0, 2)), Some(Position::new(0, 6)));
        assert_eq!((v.len(), (v[0].first, v[0].last)), (1, whole), "{s:?}");
    }
    assert!(at(LossState::AwaitingOperator, 2, 6).is_empty());
}
