use super::units::Coalesce;
use super::{Fold, RAW_WIDTH, Source, Sourced};
use crate::fold::{self, Reading};
use kvik_model::registry::Timing;
use kvik_model::summary::Params;
use kvik_model::types::{HOUR, Kind, MINUTE, Nanos, SECOND};
use kvik_tree as kt;
use proptest::prelude::*;
use std::collections::BTreeMap;

const T0: Nanos = 1_800_000_000 * SECOND + 17 * SECOND;
const CAP: Nanos = 24 * HOUR;

/// The readings of one series; `short` makes the next answer drop its first reading and say so.
#[derive(Default)]
struct Store {
    facts: BTreeMap<Nanos, kt::Value>,
    calls: u32,
    short: bool,
}

impl Store {
    fn all(&self) -> Vec<Reading> {
        self.facts.iter().map(|(t, v)| (*t, v.clone())).collect()
    }
}

impl Source for Store {
    fn readings(&mut self, _: u32, from: Nanos, to: Nanos) -> Sourced {
        self.calls += 1;
        let before = self
            .facts
            .range(..from)
            .next_back()
            .map(|(t, v)| (*t, v.clone()));
        let mut within: Vec<Reading> = self
            .facts
            .range(from..to.max(from))
            .map(|(t, v)| (*t, v.clone()))
            .collect();
        let complete = !std::mem::take(&mut self.short) || within.is_empty();
        if !complete {
            within.remove(0);
        }
        Sourced {
            before,
            within,
            complete,
        }
    }
}

enum Op {
    Put(Nanos, kt::Value),
    Drop(Nanos),
    At(Nanos),
    Short,
    Reset,
}

fn oracle(p: &Params, all: &[Reading], width: Nanos, now: Nanos) -> kt::Node {
    let start = now.saturating_sub(width);
    fold::window(p, fold::before(all, start), all, start, now, now)
}

/// Runs `ops` on a fold and a store side by side; every `At` is compared with the oracle when its answers were
/// complete. Returns the evaluations.
fn run(
    f: &mut Fold,
    p: &Params,
    width: Nanos,
    ops: &[Op],
) -> Result<Vec<super::Evaluated>, TestCaseError> {
    let mut s = Store::default();
    let mut out = Vec::new();
    let mut now = T0;
    for op in ops {
        match op {
            Op::Put(t, v) => {
                s.facts.insert(*t, v.clone());
                f.touched(*t, Some(&(*t, v.clone())));
            }
            Op::Drop(t) => {
                if s.facts.remove(t).is_some() {
                    f.touched(*t, None);
                }
            }
            Op::At(n) => {
                now = now.max(*n);
                let short = s.short;
                let e = f.node(now, &mut s);
                if short && !e.complete {
                    out.push(e);
                    continue;
                }
                prop_assert!(e.complete);
                let want = oracle(p, &s.all(), width, now);
                prop_assert_eq!(&e.node, &want, "now {} width {}", now - T0, width);
                out.push(e);
            }
            Op::Short => s.short = true,
            Op::Reset => f.reset(),
        }
    }
    Ok(out)
}

fn check(p: Params, width: Nanos, ops: &[Op]) -> Vec<super::Evaluated> {
    let mut f = Fold::new(7, p, width);
    run(&mut f, &p, width, ops).unwrap()
}

fn g(x: f64) -> kt::Value {
    kt::Value::F64(x)
}

fn gauge() -> Params {
    Params::new(Kind::Gauge, None)
}

use Op::{At, Drop, Put};

#[test]
fn one_reading_none_and_a_held_value_from_before_the_window() {
    check(gauge(), 5 * MINUTE, &[At(T0 + MINUTE)]);
    check(
        gauge(),
        5 * MINUTE,
        &[Put(T0, g(1.0)), At(T0 + MINUTE), At(T0 + 20 * MINUTE)],
    );
}

#[test]
fn a_counter_step_and_a_state_transition_across_the_leading_edge() {
    let c = Params::new(Kind::Counter, None);
    check(
        c,
        5 * MINUTE,
        &[
            Put(T0, g(3.0)),
            Put(T0 + 6 * MINUTE, g(9.0)),
            At(T0 + 10 * MINUTE),
        ],
    );
    let s = Params::new(Kind::State, 2 * MINUTE);
    let st = |i| kt::Value::State(i);
    check(
        s,
        5 * MINUTE,
        &[
            Put(T0, st(0)),
            Put(T0 + 6 * MINUTE, st(1)),
            At(T0 + 10 * MINUTE),
        ],
    );
}

#[test]
fn a_reading_at_now_is_outside_and_one_at_the_start_is_inside() {
    let w = 5 * MINUTE;
    let e = check(
        gauge(),
        w,
        &[
            Put(T0 + 5 * MINUTE, g(1.0)),
            Put(T0 + 10 * MINUTE, g(2.0)),
            At(T0 + 10 * MINUTE),
        ],
    );
    assert_eq!(e[0].node.count, 1);
}

#[test]
fn a_stale_gap_wider_than_s_in_the_middle() {
    let p = Params::new(Kind::Gauge, 30 * SECOND);
    check(
        p,
        HOUR,
        &[
            Put(T0, g(1.0)),
            Put(T0 + 20 * MINUTE, g(2.0)),
            Put(T0 + 50 * MINUTE, g(4.0)),
            At(T0 + HOUR),
        ],
    );
}

#[test]
fn a_future_fact_falls_due() {
    let p = Params {
        timing: Timing::Scheduled,
        ..gauge()
    };
    check(
        p,
        10 * MINUTE,
        &[
            At(T0),
            Put(T0 + 3 * MINUTE, g(5.0)),
            At(T0 + MINUTE),
            At(T0 + 4 * MINUTE),
            At(T0 + 30 * MINUTE),
        ],
    );
}

#[test]
fn an_interval_reading_cut_by_each_edge_is_apportioned() {
    let p = Params::interval(MINUTE, 0);
    let e = check(
        p,
        3 * MINUTE + 20 * SECOND,
        &[
            Put(T0 - 17 * SECOND, g(6.0)),
            Put(T0 + 43 * SECOND + 2 * MINUTE, g(6.0)),
            At(T0 + 3 * MINUTE + 13 * SECOND),
        ],
    );
    assert!(e[0].node.apportioned());
}

#[test]
fn a_window_narrower_than_a_minute_and_edges_in_one_minute() {
    check(
        gauge(),
        10 * SECOND,
        &[
            Put(T0 + 2 * SECOND, g(1.0)),
            Put(T0 + 5 * SECOND, g(3.0)),
            At(T0 + 9 * SECOND),
        ],
    );
    check(gauge(), 1, &[Put(T0, g(1.0)), At(T0 + 1), At(T0 + 2)]);
}

#[test]
fn withdrawing_the_held_value_lets_the_one_before_take_over() {
    let w = 5 * MINUTE;
    check(
        gauge(),
        w,
        &[
            Put(T0, g(1.0)),
            Put(T0 + MINUTE, g(2.0)),
            At(T0 + 10 * MINUTE),
            Drop(T0 + MINUTE),
            At(T0 + 11 * MINUTE),
        ],
    );
}

#[test]
fn a_late_fact_between_before_and_start_and_a_revision_of_before() {
    let w = 5 * MINUTE;
    check(
        gauge(),
        w,
        &[
            Put(T0, g(1.0)),
            At(T0 + 10 * MINUTE),
            Put(T0 + 2 * MINUTE, g(7.0)),
            At(T0 + 10 * MINUTE + 1),
            Put(T0 + 2 * MINUTE, g(8.0)),
            At(T0 + 11 * MINUTE),
            Put(T0 + MINUTE, g(0.5)),
            At(T0 + 12 * MINUTE),
        ],
    );
}

#[test]
fn a_touch_below_the_start_is_not_ignored() {
    let e = check(
        gauge(),
        5 * MINUTE,
        &[
            At(T0 + 10 * MINUTE),
            Put(T0 + 4 * MINUTE, g(2.0)),
            At(T0 + 10 * MINUTE + 1),
        ],
    );
    assert_eq!(e[1].node.last.as_ref().map(|r| r.0), Some(T0 + 4 * MINUTE));
}

#[test]
fn a_withdrawal_in_the_head_in_a_coalesced_node_and_before_the_start() {
    let w = 3 * HOUR;
    let mut ops = Vec::new();
    for i in 0..240 {
        ops.push(Put(T0 + i * MINUTE, g(i as f64)));
    }
    ops.push(At(T0 + 4 * HOUR));
    ops.push(Drop(T0 + 2 * HOUR + 7 * MINUTE));
    ops.push(Drop(T0 + HOUR + MINUTE));
    ops.push(Drop(T0 + 59 * MINUTE));
    ops.push(At(T0 + 4 * HOUR + 1));
    ops.push(At(T0 + 4 * HOUR + 30 * MINUTE));
    check(gauge(), w, &ops);
}

#[test]
fn a_jump_past_whole_hours_with_a_reading_ahead_in_the_skipped_span() {
    let p = Params {
        timing: Timing::Scheduled,
        ..gauge()
    };
    check(
        p,
        HOUR,
        &[
            At(T0),
            Put(T0 + 3 * HOUR, g(4.0)),
            Put(T0 + 5 * HOUR, g(5.0)),
            At(T0 + 30 * MINUTE),
            At(T0 + 7 * HOUR),
        ],
    );
}

#[test]
fn a_narrow_fold_reads_the_source_only_at_seed_and_after_reset() {
    let mut ops = vec![Put(T0, g(1.0)), At(T0 + MINUTE)];
    for i in 1..100 {
        ops.push(Put(T0 + i * 7 * SECOND, g(i as f64)));
        ops.push(At(T0 + MINUTE + i * 9 * SECOND));
    }
    ops.push(Op::Reset);
    ops.push(At(T0 + HOUR));
    let e = check(gauge(), RAW_WIDTH, &ops);
    let calls: Vec<u32> = e.iter().map(|e| e.reopened).collect();
    assert_eq!(calls[0], 2);
    assert!(
        calls[1..calls.len() - 1].iter().all(|c| *c == 0),
        "{calls:?}"
    );
    assert_eq!(calls[calls.len() - 1], 2);
}

#[test]
fn a_wide_fold_reads_the_source_once_for_each_minute_the_head_enters() {
    let mut ops = vec![At(T0 + 3 * HOUR)];
    for i in 1..=10 {
        ops.push(Put(T0 + 3 * HOUR + (i - 1) * MINUTE + SECOND, g(i as f64)));
        ops.push(At(T0 + 3 * HOUR + i * MINUTE));
    }
    let e = check(gauge(), 2 * HOUR, &ops);
    assert!(
        e[1..].iter().all(|e| e.reopened == 1),
        "{:?}",
        e.iter().map(|e| e.reopened).collect::<Vec<_>>()
    );
}

#[test]
fn an_incomplete_answer_is_flagged_and_the_next_evaluation_is_exact() {
    let e = check(
        gauge(),
        5 * MINUTE,
        &[
            Put(T0, g(1.0)),
            Put(T0 + MINUTE, g(2.0)),
            Op::Short,
            At(T0 + 2 * MINUTE),
            At(T0 + 3 * MINUTE),
        ],
    );
    assert!(!e[0].complete);
    assert!(e[1].complete);
}

#[test]
fn units_stay_within_the_bound_over_a_day_at_one_reading_a_second() {
    let w = CAP;
    let mut f = Fold::new(1, gauge(), w);
    let mut s = Store::default();
    let mut worst = 0;
    for m in 0..26 * 60 {
        for k in 0..60 {
            let t = T0 + m * MINUTE + k * SECOND;
            s.facts.insert(t, g(k as f64));
            f.touched(t, Some(&(t, g(k as f64))));
        }
        f.node(T0 + (m + 1) * MINUTE, &mut s);
        worst = worst.max(f.units_held());
    }
    // Units held: 32 minutes + 2 × 14 minutes + 2 × 3 quarters + 24 hours + 2.
    assert!(worst <= 32 + 28 + 6 + 24 + 2, "{worst}");
}

#[test]
fn reset_releases_everything_held() {
    let p = Params {
        timing: Timing::Scheduled,
        ..gauge()
    };
    let mut f = Fold::new(1, p, HOUR);
    let empty = f.bytes();
    let mut s = Store::default();
    s.facts.insert(T0 + 10 * MINUTE, g(1.0));
    s.facts.insert(T0 + 3 * HOUR, g(2.0));
    f.node(T0 + 20 * MINUTE, &mut s);
    assert!(f.bytes() > empty);
    f.reset();
    assert_eq!(f.bytes(), empty);
    assert_eq!(f.units_held(), 0);
}

#[test]
fn coalesced_quarters_and_hours_are_aligned() {
    let mut f = Fold::new(1, gauge(), 5 * HOUR).with_coalesce(Coalesce {
        minutes: 2,
        quarters: 3,
    });
    let mut s = Store::default();
    let mut now = T0 + 7 * MINUTE;
    for _ in 0..50 {
        f.node(now, &mut s);
        for (a, b) in f.spans() {
            let len = b - a;
            assert!(len == MINUTE || a.rem_euclid(len) == 0, "{a} {len}");
        }
        now += 13 * MINUTE;
    }
}

/// Spans a source was asked for.
struct Spans(Store, Vec<(Nanos, Nanos)>);

impl Source for Spans {
    fn readings(&mut self, s: u32, from: Nanos, to: Nanos) -> Sourced {
        self.1.push((from, to));
        self.0.readings(s, from, to)
    }
}

#[test]
fn a_wide_seed_asks_for_no_range_wider_than_the_seed_span_below_now() {
    let mut src = Spans(Store::default(), Vec::new());
    let now = T0 + 2 * CAP;
    for i in 0..48 {
        src.0.facts.insert(now - i * HOUR / 2 - 1, g(1.0));
    }
    let e = Fold::new(1, gauge(), CAP).node(now, &mut src);
    assert_eq!(e.node.count, 48);
    let mut below: Vec<_> = src.1.iter().filter(|(_, to)| *to != Nanos::MAX).collect();
    assert!(below.len() >= 24, "{:?}", src.1);
    below.retain(|(f, t)| t - f > super::SEED_SPAN);
    assert!(below.is_empty(), "{below:?}");
}

#[test]
fn an_interval_seed_asks_for_no_range_wider_than_the_seed_span_below_now() {
    let mut src = Spans(Store::default(), Vec::new());
    let now = T0 + 2 * CAP;
    let p = Params::interval(SECOND, 0);
    for i in 0..48 {
        let t = now - i * HOUR / 2 - SECOND;
        src.0.facts.insert(t - t.rem_euclid(SECOND), g(1.0));
    }
    let e = Fold::new(1, p, CAP).node(now, &mut src);
    assert!(e.node.count > 0);
    let open: Vec<_> = src.1.iter().filter(|(_, to)| *to == Nanos::MAX).collect();
    assert!(open.iter().all(|(f, _)| *f > now - MINUTE), "{:?}", src.1);
    let wide: Vec<_> = src
        .1
        .iter()
        .filter(|(f, t)| *t != Nanos::MAX && t - f > super::SEED_SPAN)
        .collect();
    assert!(wide.is_empty(), "{wide:?}");
}

/// A range of one interval length holds one reading at most, so a long interval needs no range an hour.
#[test]
fn an_interval_seed_reads_a_long_interval_in_a_few_ranges() {
    for length in [HOUR + 1, i64::MAX / 2, i64::MAX] {
        let mut p = Params::interval(HOUR, 0);
        p.interval.as_mut().unwrap().length = length;
        let mut s = Store::default();
        s.facts.insert(0, g(1.0));
        let e = Fold::new(1, p, 1).node(T0, &mut s);
        assert_eq!(e.node, oracle(&p, &s.all(), 1, T0));
        assert!(e.reopened <= 4, "{length}: {}", e.reopened);
    }
}

#[test]
fn a_wide_seed_holds_at_most_one_range_and_its_edge_minutes_raw() {
    let mut s = Store::default();
    let now = T0 + 2 * CAP;
    let mut t = now - CAP - MINUTE;
    while t < now {
        s.facts.insert(t, g(1.0));
        t += SECOND;
    }
    let mut f = Fold::new(1, gauge(), CAP);
    let e = f.node(now, &mut s);
    assert_eq!(e.node, oracle(&gauge(), &s.all(), CAP, now));
    let span = usize::try_from(super::SEED_SPAN / SECOND).unwrap();
    assert!(f.seed_peak() <= 2 * span + 2 * 60, "{}", f.seed_peak());
}

#[test]
fn a_wide_seed_holds_about_an_hour_node_an_hour() {
    let mut s = Store::default();
    let width = 100 * CAP;
    // The seed's ranges end at 52 minutes past, so that each merge meets three quarters of an hour not yet whole.
    let now = T0 + 2 * width + 52 * MINUTE + SECOND;
    for i in 0..2_000 {
        s.facts.insert(now - i * 71 * MINUTE, g(i as f64));
    }
    let mut f = Fold::new(1, gauge(), width);
    let e = f.node(now, &mut s);
    assert_eq!(e.node, oracle(&gauge(), &s.all(), width, now));
    let hours = usize::try_from(width / HOUR).unwrap();
    let most = hours + super::SEED_UNITS + 60;
    assert!(f.unit_peak() <= most, "{} {most}", f.unit_peak());
    assert!(f.units_held() <= hours + 100, "{}", f.units_held());
}

/// Widths about eight hours, where the last range of the seed is the one that would fill a merge.
#[test]
fn a_seed_that_ends_as_its_minutes_fill_a_merge_equals_the_window() {
    for minutes in 418..=602 {
        for past in [0, 7 * MINUTE + SECOND] {
            let (width, now) = (minutes * MINUTE, T0 + 2 * CAP + past);
            let mut s = Store::default();
            for i in 0..90 {
                s.facts.insert(now - i * 7 * MINUTE - 1, g(i as f64));
            }
            let e = Fold::new(1, gauge(), width).node(now, &mut s);
            let want = oracle(&gauge(), &s.all(), width, now);
            assert_eq!(e.node, want, "{minutes} min");
        }
    }
}

#[test]
fn the_drawn_steps_withdraw_and_revise_existing_facts() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;
    let mut runner = TestRunner::deterministic();
    let (mut drops, mut revisions) = (0, 0);
    for _ in 0..64 {
        let p = kinds().new_tree(&mut runner).unwrap().current();
        let width = widths().new_tree(&mut runner).unwrap().current();
        let st = steps().new_tree(&mut runner).unwrap().current();
        let mut facts = std::collections::BTreeSet::new();
        for op in ops_of(&p, width, &st) {
            match op {
                Put(t, _) => revisions += usize::from(!facts.insert(t)),
                Drop(t) => drops += usize::from(facts.remove(&t)),
                _ => {}
            }
        }
    }
    assert!(drops >= 32 && revisions >= 32, "{drops} {revisions}");
}

#[test]
fn a_wide_seed_makes_one_call_per_range_and_one_ahead() {
    let mut s = Store::default();
    let now = T0 + 2 * CAP;
    s.facts.insert(now - CAP + SECOND, g(1.0));
    let lo = super::units::minute_floor(now - CAP);
    let hi = super::units::minute_floor(now) + MINUTE;
    let ranges = u32::try_from((hi - lo + super::SEED_SPAN - 1) / super::SEED_SPAN).unwrap();
    assert_eq!(
        Fold::new(1, gauge(), CAP).node(now, &mut s).reopened,
        ranges + 1
    );
}

// The refusal is a debug_assert; release builds (the deep shards) do not carry it.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "now never decreases")]
fn a_decreasing_now_is_refused() {
    let mut s = Store::default();
    let mut f = Fold::new(1, gauge(), HOUR);
    f.node(T0 + MINUTE, &mut s);
    f.node(T0, &mut s);
}

#[test]
fn the_minute_floor_of_the_lowest_instant_saturates() {
    assert_eq!(super::units::minute_floor(Nanos::MIN), Nanos::MIN);
}

#[test]
fn an_incomplete_evaluation_is_the_fold_of_what_was_read() {
    let (p, width, now) = (gauge(), 10 * MINUTE, T0 + HOUR);
    let mut s = Store::default();
    for (i, back) in [5, 3, 1].into_iter().enumerate() {
        s.facts.insert(now - back * MINUTE, g(i as f64));
    }
    s.short = true;
    let e = Fold::new(1, p, width).node(now, &mut s);
    assert!(!e.complete);
    let mut read = s.all();
    read.remove(0);
    assert_eq!(e.node, oracle(&p, &read, width, now));
}

/// Premise: minute nodes folded separately and merged equal the fold over
/// their union, for each kind, with a stale gap and a counter reset at a minute edge.
#[test]
fn merged_minute_nodes_equal_the_fold_over_the_union_across_a_stale_gap_and_a_reset_at_an_edge() {
    for kind in [
        kt::Kind::Gauge,
        kt::Kind::Counter,
        kt::Kind::State,
        kt::Kind::Text,
    ] {
        let p = kt::Params::new(kind, Some(10 * SECOND));
        let v = |i: i64| match kind {
            kt::Kind::State => kt::Value::State(u16::try_from(i % 3).unwrap()),
            kt::Kind::Text => kt::Value::Text(format!("x{}", i % 2)),
            kt::Kind::Counter => g(if i == 2 { 1.0 } else { 10.0 * i as f64 }),
            _ => g(i as f64),
        };
        let r = vec![
            (T0 + 50 * SECOND, v(1)),
            (T0 + MINUTE, v(2)),
            (T0 + 2 * MINUTE - 1, v(3)),
        ];
        let whole = kt::fold(&p, T0, T0 + 3 * MINUTE, &r);
        let a = kt::fold(&p, T0, T0 + MINUTE, &r[..1]);
        let b = kt::fold(&p, T0 + MINUTE, T0 + 2 * MINUTE, &r[1..]);
        let c = kt::fold(&p, T0 + 2 * MINUTE, T0 + 3 * MINUTE, &[]);
        assert_eq!(kt::merge(&p, &kt::merge(&p, &a, &b), &c), whole, "{kind:?}");
    }
}

fn kinds() -> impl Strategy<Value = Params> {
    let s = prop_oneof![Just(None), (1i64..120).prop_map(|x| Some(x * SECOND))];
    let timing = prop_oneof![Just(Timing::Observed), Just(Timing::Scheduled)];
    prop_oneof![
        (s.clone(), timing.clone()).prop_map(|(s, timing)| Params {
            timing,
            ..Params::new(Kind::Gauge, s)
        }),
        (s.clone(), timing.clone()).prop_map(|(s, timing)| Params {
            timing,
            ..Params::new(Kind::Counter, s)
        }),
        (s.clone(), timing).prop_map(|(s, timing)| Params {
            timing,
            ..Params::new(Kind::State, s)
        }),
        s.prop_map(|s| Params::new(Kind::Text, s)),
        prop_oneof![Just(SECOND), Just(MINUTE), Just(7 * MINUTE)]
            .prop_map(|d| Params::interval(d, 0)),
    ]
}

fn value(p: &Params, x: u8) -> kt::Value {
    match p.kind {
        Kind::State => kt::Value::State(u16::from(x % 3)),
        Kind::Text => kt::Value::Text(format!("v{}", x % 4)),
        Kind::Counter if x.is_multiple_of(9) => g(0.0),
        _ => g(f64::from(x)),
    }
}

fn widths() -> impl Strategy<Value = Nanos> {
    prop_oneof![
        1i64..2 * MINUTE,
        2 * MINUTE..=RAW_WIDTH,
        RAW_WIDTH + 1..6 * HOUR,
        Just(CAP)
    ]
}

/// Drawn steps: (op, offset in ns from `now`, value). Offsets reach below the start (late facts, before), into the
/// window, and ahead.
fn steps() -> impl Strategy<Value = Vec<(u8, i64, u8)>> {
    prop::collection::vec((0u8..16, any::<i64>(), any::<u8>()), 1..60)
}

fn ops_of(p: &Params, width: Nanos, steps: &[(u8, i64, u8)]) -> Vec<Op> {
    let mut now = T0;
    let mut out = Vec::new();
    let span = width.min(3 * HOUR) * 2 + 10 * MINUTE;
    let grid = p.interval.map_or(1, |iv| iv.length);
    // A1.6: drops and some puts land on facts already put, so withdrawals and revisions happen on every kind.
    let mut put: Vec<Nanos> = Vec::new();
    for &(op, off, x) in steps {
        let t = now - span + off.rem_euclid(span + 5 * MINUTE);
        let t = t - t.rem_euclid(grid);
        let old = (!put.is_empty())
            .then(|| put[usize::try_from(off.rem_euclid(put.len() as i64)).unwrap()]);
        match op {
            0..=1 if old.is_some() => out.push(Put(old.unwrap(), value(p, x))),
            0..=6 => {
                put.push(t);
                out.push(Put(t, value(p, x)));
            }
            7..=8 => out.push(Drop(old.unwrap_or(t))),
            9..=13 => {
                let step = match x % 4 {
                    0 => off.rem_euclid(SECOND),
                    1 => off.rem_euclid(5 * MINUTE),
                    2 => off.rem_euclid(width.min(HOUR) + 1),
                    _ => width + off.rem_euclid(2 * HOUR),
                };
                now += step;
                out.push(At(now));
            }
            14 => out.push(Op::Short),
            _ => out.push(Op::Reset),
        }
    }
    out.push(At(now + 1));
    out
}

proptest! {
    /// Every complete evaluation equals the oracle over the store's readings, whatever the touches,
    /// resets and instants; coalescing thresholds of 2 and 3 cross every level with few readings.
    #[test]
    fn a_fold_equals_the_window_over_the_current_readings(
        p in kinds(),
        width in widths(),
        small in any::<bool>(),
        steps in steps(),
    ) {
        let ops = ops_of(&p, width, &steps);
        let mut f = Fold::new(3, p, width);
        if small {
            f = f.with_coalesce(Coalesce { minutes: 2, quarters: 3 });
        }
        run(&mut f, &p, width, &ops)?;
    }

    /// A narrow fold fed by touches at or after its start reads the source only at seed.
    #[test]
    fn a_narrow_fold_reads_the_source_only_at_seed(
        p in kinds(),
        width in 1i64..=RAW_WIDTH,
        steps in prop::collection::vec((any::<bool>(), 0i64..20 * MINUTE, any::<u8>()), 1..60),
    ) {
        let mut f = Fold::new(3, p, width);
        let mut s = Store::default();
        let mut now = T0;
        let first = f.node(now, &mut s);
        prop_assert!(first.reopened > 0);
        let grid = p.interval.map_or(1, |iv| iv.length);
        for (eval, off, x) in steps {
            if eval {
                now += off;
                let e = f.node(now, &mut s);
                prop_assert_eq!(e.reopened, 0);
                prop_assert_eq!(&e.node, &oracle(&p, &s.all(), width, now));
            } else {
                let t = now + off;
                let t = t - t.rem_euclid(grid);
                if t >= now.saturating_sub(width) {
                    let v = value(&p, x);
                    s.facts.insert(t, v.clone());
                    f.touched(t, Some(&(t, v)));
                }
            }
        }
    }
}

/// A node with its numbers by bit pattern: −0.0 is not 0.0 (Q-181).
fn bits(n: &kt::Node) -> (kt::Node, [Option<u64>; 2]) {
    let ends = match &n.body {
        kt::Body::Gauge { min, max, .. } | kt::Body::Interval { min, max, .. } => [*min, *max],
        _ => [None, None],
    };
    (n.clone(), ends.map(|x| x.map(f64::to_bits)))
}

/// `ops` with zeros of either sign among the numbers of a gauge, and with runs of steps after some evaluations: by the
/// second, by the minute, and past a day.
fn stepped(p: &Params, ops: Vec<Op>) -> Vec<Op> {
    let mut out = Vec::new();
    for (k, op) in ops.into_iter().enumerate() {
        match op {
            Put(t, kt::Value::F64(x)) if p.kind != Kind::Counter && x % 5.0 < 2.0 => {
                out.push(Put(t, g(if x % 5.0 < 1.0 { -0.0 } else { 0.0 })));
            }
            At(n) => {
                out.push(At(n));
                let (steps, by) = match k % 12 {
                    1 => (130, SECOND),
                    3 | 7 => (80, MINUTE),
                    5 => (130, 13 * MINUTE),
                    _ => (0, 0),
                };
                out.extend((1..=steps).map(|i| At(n + i * by)));
            }
            op => out.push(op),
        }
    }
    out
}

proptest! {
    /// Every complete evaluation is the fold's as it was before its middle was kept (Q-13449), the node bit for bit,
    /// from no more reads but one for the hour a seed starts in.
    #[test]
    fn a_fold_gives_the_present_folds_node_bit_for_bit(
        p in kinds(),
        width in prop_oneof![4 => widths(), 1 => 4 * CAP..8 * CAP],
        small in any::<bool>(),
        steps in steps(),
    ) {
        let c = if small {
            Coalesce { minutes: 2, quarters: 3 }
        } else {
            Coalesce::default()
        };
        let mut f = Fold::new(3, p, width).with_coalesce(c);
        let mut was = super::present::Fold::new(3, p, width).with_coalesce(c);
        let (mut s, mut t) = (Store::default(), Store::default());
        let (mut now, mut short) = (T0, false);
        for op in stepped(&p, ops_of(&p, width, &steps)) {
            match op {
                Put(at, v) => {
                    s.facts.insert(at, v.clone());
                    t.facts.insert(at, v.clone());
                    f.touched(at, Some(&(at, v.clone())));
                    was.touched(at, Some(&(at, v)));
                }
                Drop(at) => {
                    if s.facts.remove(&at).is_some() {
                        t.facts.remove(&at);
                        f.touched(at, None);
                        was.touched(at, None);
                    }
                }
                At(n) => {
                    now = now.max(n);
                    let (e, w) = (f.node(now, &mut s), was.node(now, &mut t));
                    // The two read a seed in other ranges, so a short answer may fail one and not the other.
                    if e.complete && w.complete {
                        prop_assert_eq!(bits(&e.node), bits(&w.node), "now {} width {}", now - T0, width);
                    }
                    short |= !e.complete || !w.complete;
                    prop_assert!(short || e.reopened <= w.reopened + 1, "{} {}", e.reopened, w.reopened);
                }
                Op::Short => {
                    s.short = true;
                    t.short = true;
                }
                Op::Reset => {
                    f.reset();
                    was.reset();
                }
            }
        }
    }
}

const YEAR: Nanos = 365 * CAP;

/// A fold over a year with a reading every 50 minutes, evaluated at the instant given.
fn a_year(p: Params) -> (Fold, Store, Nanos) {
    let now = T0 + 2 * YEAR;
    let mut s = Store::default();
    for i in 0..11_000 {
        let t = now - i * 50 * MINUTE;
        let t = t - t.rem_euclid(p.interval.map_or(1, |iv| iv.length));
        s.facts.insert(t, value(&p, (i % 250) as u8));
    }
    let mut f = Fold::new(1, p, YEAR);
    f.node(now, &mut s);
    (f, s, now)
}

/// Units merged for the fold's middle by an evaluation at `now`, whose node is checked.
fn merged(f: &mut Fold, s: &mut Store, now: Nanos) -> usize {
    let before = super::middle::merges();
    let e = f.node(now, s);
    let n = super::middle::merges() - before;
    assert_eq!(e.node, oracle(&f.params, &s.all(), f.width, now));
    n
}

#[test]
fn a_tick_inside_a_minute_merges_no_middle_unit() {
    for p in [gauge(), Params::interval(MINUTE, 0)] {
        let (mut f, mut s, now) = a_year(p);
        // `now` lies 17 s past a minute.
        for k in 1..40 {
            assert_eq!(merged(&mut f, &mut s, now + k * SECOND), 0, "{k}");
        }
    }
}

#[test]
fn a_minute_step_merges_a_bounded_number_of_units() {
    for p in [gauge(), Params::interval(MINUTE, 0)] {
        let (mut f, mut s, now) = a_year(p);
        let mut worst = Vec::new();
        for k in 1..=36 * 60 {
            let t = now + k * MINUTE;
            if k % 7 == 0 {
                let t = t - t.rem_euclid(MINUTE);
                s.facts.insert(t, g(k as f64));
                f.touched(t, Some(&(t, g(k as f64))));
            }
            let before = super::middle::merges();
            f.node(t, &mut s);
            worst.push(super::middle::merges() - before);
        }
        assert_eq!(merged(&mut f, &mut s, now + 36 * HOUR), 0);
        worst.sort_unstable();
        // The minutes of the hour the head enters; and the whole middle where those kept for the head run out.
        let whole = worst.iter().rev().take_while(|n| **n > 64).count();
        assert!(whole <= 3, "{:?}", &worst[worst.len() - 8..]);
    }
}

#[test]
fn a_late_fact_a_withdrawal_and_a_jump_each_rebuild_the_middle() {
    let (mut f, mut s, now) = a_year(gauge());
    let units = f.units_held();
    let late = now - 100 * CAP;
    s.facts.insert(late, g(-7.0));
    f.touched(late, Some(&(late, g(-7.0))));
    assert!(merged(&mut f, &mut s, now) > units / 2);
    s.facts.remove(&late);
    f.touched(late, None);
    assert!(merged(&mut f, &mut s, now) > units / 2);
    let now = now + 70 * CAP;
    assert!(merged(&mut f, &mut s, now) > units / 2);
    // One in the last hour, whole or not, leaves the rest merged.
    let late = now - 2 * MINUTE;
    s.facts.insert(late, g(99.0));
    f.touched(late, Some(&(late, g(99.0))));
    let n = merged(&mut f, &mut s, now);
    assert!(n <= 150, "{n}");
}

#[test]
fn the_middle_is_counted_in_the_folds_bytes() {
    let (mut f, _, _) = a_year(gauge());
    let (with, middle) = (f.bytes(), f.middle.bytes());
    f.middle.clear();
    assert_eq!(f.bytes(), with - middle);
    let node = std::mem::size_of::<kt::Node>();
    assert!(middle >= super::middle::FRONT * node, "{middle}");
    assert!(middle <= (super::middle::FRONT + 70) * 2 * node, "{middle}");
}
