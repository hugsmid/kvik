//! Bounded folds: what one evaluation may read as readings, and when it is deferred (Q-12926).

use super::*;

/// A bounded fold's first evaluation, over readings every `step`.
fn seeded(width: Nanos, now: Nanos, step: Nanos, mask: Mask) -> (Fold, Noded, Evaluated) {
    let p = gauge();
    let mut src = Noded::new(&p, mask);
    every(step, now - width - HOUR, now, &mut src.store);
    let mut f = Fold::new(1, p, width).bounded();
    let e = f.node(now, &mut src);
    (f, src, e)
}

#[test]
fn a_wide_seed_without_nodes_reads_nothing_and_is_deferred() {
    let now = hm(20, 20) + 17 * SECOND;
    for width in [25 * HOUR, 30 * DAY, WIDEST] {
        let (f, mut src, e) = seeded(width, now, HOUR, Mask::Never);
        assert!(e.deferred && !e.complete, "{width}");
        assert_eq!((e.reopened, e.nodes), (0, 0));
        assert_eq!(e.node, kt::Node::empty(kt::Kind::Gauge, now - width, now));
        assert_eq!(src.store.calls, 0);
        let asked = src.asked().len();
        assert!(asked <= 97 * 5 / 4 + 1, "{asked} calls for a node");
        assert_eq!(f.seed_peak(), crate::wfold::SeedPeak::default());
        assert_eq!(f.units_held(), 0);
        assert!(!f.partial);
    }
}

#[test]
fn a_wide_seed_with_gaps_of_exactly_the_bound_is_read_and_one_quarter_more_is_deferred() {
    let now = hm(20, 20) + 17 * SECOND;
    let from = hm(0, 0) - 10 * DAY;
    for width in [30 * DAY, WIDEST] {
        let (f, src, e) = seeded(
            width,
            now,
            5 * MINUTE,
            Mask::Gap(from, from + SEED_READ_MAX),
        );
        assert!(!e.deferred && e.complete);
        assert_eq!(e.node, oracle(&gauge(), &src.store.all(), width, now));
        let peak = f.seed_peak();
        // An hour's readings twice over, and a unit for each minute of the gap beside the hours.
        assert!(peak.readings <= 2 * 12 + 2, "{peak:?}");
        let hours = usize::try_from(width / HOUR).unwrap();
        assert!(peak.units <= hours + 24 * 60 + 2 * 60, "{peak:?}");

        let more = Mask::Gap(from, from + SEED_READ_MAX + QUARTER);
        let (_, mut src, e) = seeded(width, now, 5 * MINUTE, more);
        assert!(e.deferred);
        assert!(src.asked().iter().all(|a| !matches!(a, Ask::Read(..))));
    }
}

#[test]
fn the_minutes_and_part_quarters_at_the_edges_do_not_count_towards_the_bound() {
    // 24 h of whole quarters, and nearly a quarter at each edge.
    let (start, now) = (hm(0, 1), hm(24, 15) + 14 * MINUTE);
    let (_, src, e) = seeded(now - start, now, MINUTE, Mask::Never);
    assert!(!e.deferred && e.complete);
    assert_eq!(e.node, oracle(&gauge(), &src.store.all(), now - start, now));
}

#[test]
fn a_deferred_fold_seeds_by_itself_once_nodes_are_answered() {
    let (p, width, mut now) = (gauge(), 30 * DAY, hm(20, 20));
    let (mut f, mut src, e) = seeded(width, now, 5 * MINUTE, Mask::Never);
    assert!(e.deferred);
    // A fact while it waits is the seed's to read.
    src.put(&mut f, now - 3 * DAY + 1, g(1000.0));
    now += SECOND;
    assert!(f.node(now, &mut src).deferred);
    src.mask = Mask::Always;
    now += SECOND;
    let e = f.node(now, &mut src);
    assert!(e.complete && !e.deferred);
    assert_eq!(e.node, oracle(&p, &src.store.all(), width, now));
    src.asked();
    let e = f.node(now + 1, &mut src);
    assert!(e.complete && src.asked().is_empty(), "it is held");
}

#[test]
fn a_storm_over_a_held_wide_fold_defers_before_reading_and_keeps_its_units() {
    let (p, width, mut now) = (gauge(), 30 * DAY, hm(20, 20));
    let (mut f, mut src, e) = seeded(width, now, 5 * MINUTE, Mask::Always);
    assert!(!e.deferred);
    let held = f.spans();
    // Late facts in every hour of three days, one of which the source still answers.
    let from = hm(0, 0) - 10 * DAY;
    src.mask = Mask::Gap(from + DAY, from + 3 * DAY);
    for h in 0..72 {
        src.put(&mut f, from + h * HOUR + 1, g(1000.0));
    }
    src.asked();
    let e = f.node(now, &mut src);
    assert!(e.deferred && !e.complete);
    assert_eq!(
        (e.reopened, e.nodes),
        (0, 24),
        "the nodes answered are kept"
    );
    assert_eq!(f.spans(), held);
    // Hours pass: the minutes entered meanwhile are folded, and the unanswered hours asked for again.
    for _ in 0..180 {
        now += MINUTE;
        src.put(&mut f, now - SECOND, g(3.0));
        src.asked();
        let e = f.node(now, &mut src);
        assert!(e.deferred && e.reopened == 0);
        assert!(src.asked().len() <= 48);
    }
    let raw = crate::wfold::units::raw_readings(&f.units);
    assert!(raw <= 3, "{raw} readings held raw");
    assert!(f.units_held() <= held.len() + 40, "{}", f.units_held());
    src.mask = Mask::Always;
    src.asked();
    let e = f.node(now, &mut src);
    assert!(e.complete && !e.deferred);
    assert_eq!(e.nodes, 48);
    assert!(e.reopened <= 1, "the head only: {}", e.reopened);
    assert_eq!(e.node, oracle(&p, &src.store.all(), width, now));
}

#[test]
fn a_bounded_fold_left_for_longer_than_the_bound_seeds_again() {
    let (p, width) = (gauge(), 30 * DAY);
    for (gap, again) in [
        (SEED_READ_MAX - MINUTE, false),
        (SEED_READ_MAX + MINUTE, true),
    ] {
        let now = hm(20, 20);
        let (mut f, mut src, _) = seeded(width, now, 5 * MINUTE, Mask::Always);
        let later = now + gap;
        for i in 0..3 {
            src.put(&mut f, now + (i + 1) * HOUR, g(i as f64));
        }
        src.asked();
        let e = f.node(later, &mut src);
        assert_eq!(e.node, oracle(&p, &src.store.all(), width, later));
        assert_eq!(e.nodes > 0, again, "{gap}");
    }
    // Declined, it is deferred rather than read.
    let (mut f, mut src, _) = seeded(width, hm(20, 20), 5 * MINUTE, Mask::Always);
    src.mask = Mask::Never;
    src.asked();
    assert!(f.node(hm(20, 20) + 40 * DAY, &mut src).deferred);
    assert_eq!(f.units_held(), 0);
}

#[test]
fn an_unbounded_fold_reads_any_width_as_before() {
    let (p, width, now) = (gauge(), 3 * DAY, hm(20, 20));
    let mut src = Noded::new(&p, Mask::Never);
    every(5 * MINUTE, now - width - HOUR, now, &mut src.store);
    let mut f = Fold::new(1, p, width);
    let e = f.node(now, &mut src);
    assert!(e.complete && !e.deferred);
    assert_eq!(e.node, oracle(&p, &src.store.all(), width, now));
    // The storm: every hour of two days.
    for h in 10..58 {
        src.put(&mut f, now - h * HOUR, g(1000.0));
    }
    let e = f.node(now + 1, &mut src);
    assert!(e.complete && !e.deferred);
    assert_eq!(e.node, oracle(&p, &src.store.all(), width, now + 1));
}
