//! Window gates in the core against `judge`: folds per core, fed by the core, evaluated at its
//! instants: G1 to G5 of the gate fold.

use kvik_model::gate::{
    Cause, ConditionId, Entry, Gate, GateState, Input, Kind, Level, Selector, TimerKind,
    Transition, Window, judge,
};
use kvik_model::summary::{Aggregate, Params};
use kvik_model::types::{Kind as SeriesKind, MINUTE, Nanos, Quality, SECOND, Value};
use proptest::prelude::*;

use super::differential::{Drive, Log, Op, PATTERN, S, Val, arb_drive, arb_op, build, check, run};
use super::tests::Failing;
use super::{Body, Core, CoreError, HistoryError, Item};

fn window(width: Nanos, aggregate: Aggregate, min_coverage: u16, cadence: Nanos) -> Input {
    Input::Window(Window {
        width,
        aggregate,
        min_coverage,
        cadence,
    })
}

fn wgate(input: Input, kind: Kind, stale_after: Option<Nanos>) -> Gate {
    Gate {
        selector: Selector::Series(S),
        input,
        kind,
        stale_after,
    }
}

/// Five window gates in `unit`s: narrow and wide widths, cadences, coverage floors, holds and an `Each`.
fn templates(unit: Nanos, wide: Nanos) -> Vec<Gate> {
    let lv = |at: f64, clear: f64| Kind::Levels(vec![Level::at(at).clear(clear)]);
    vec![
        wgate(
            window(3 * unit, Aggregate::Count, 0, unit),
            lv(2.0, 1.0),
            None,
        ),
        wgate(
            window(wide, Aggregate::Avg, 500, 2 * unit),
            lv(5.0, 3.0),
            Some(4 * unit),
        ),
        wgate(
            window(10 * unit, Aggregate::Max, 0, unit),
            Kind::Change { deadband: 0.5 },
            None,
        ),
        wgate(
            window(3 * unit, Aggregate::Sum, 0, 3 * unit),
            Kind::Levels(vec![Level::at(8.0).clear(4.0).hold(3 * unit, unit)]),
            None,
        ),
        Gate {
            selector: Selector::Each(PATTERN.into()),
            ..wgate(
                window(wide, Aggregate::Last, 0, unit),
                Kind::Change { deadband: 0.0 },
                None,
            )
        },
    ]
}

/// Ops whose facts carry numbers (or no value): a gauge's window folds numbers only.
fn numeric(ops: Vec<Op>) -> Vec<Op> {
    ops.into_iter()
        .map(|op| match op {
            Op::Fact {
                dt,
                series,
                v,
                ahead,
                bad,
                version,
            } => {
                let v = match v {
                    Val::Str(n) => Val::Num(n),
                    Val::Bool(b) => Val::Num(u8::from(b)),
                    v => v,
                };
                Op::Fact {
                    dt,
                    series,
                    v,
                    ahead,
                    bad,
                    version,
                }
            }
            op => op,
        })
        .collect()
}

proptest! {
    #[test]
    fn narrow_window_gates_judge_as_the_model_over_any_split_floor_and_restore(
        first in prop::collection::vec(0..5usize, 0..3),
        ops in prop::collection::vec(arb_op(), 0..48),
        drive in arb_drive(),
        versioned in prop::bool::weighted(0.3),
    ) {
        let log = build(&templates(SECOND, 10 * SECOND), &first, &numeric(ops), versioned, SECOND);
        check(&log, &drive, SECOND)?;
    }

    #[test]
    fn wide_window_gates_judge_as_the_model_over_any_split_floor_and_restore(
        first in prop::collection::vec(0..5usize, 0..3),
        ops in prop::collection::vec(arb_op(), 0..48),
        drive in arb_drive(),
    ) {
        let log = build(&templates(MINUTE, 70 * MINUTE), &first, &numeric(ops), false, MINUTE);
        check(&log, &drive, MINUTE)?;
    }
}

fn num(log: &mut Log, commit: Nanos, t: Nanos, v: f64) {
    log.fact(S, commit, t, Value::Num(v), Quality::Good);
}

fn count_change(width: Nanos, cadence: Nanos) -> Gate {
    wgate(
        window(width, Aggregate::Count, 0, cadence),
        Kind::Change { deadband: 0.0 },
        None,
    )
}

fn one_by_one(log: &Log, until: Nanos) -> Vec<Transition> {
    let drive = Drive {
        cuts: vec![true; 64],
        floors: Vec::new(),
        restores: Vec::new(),
    };
    run(log, &drive, until).0
}

fn values_at(ts: &[Transition]) -> Vec<(Nanos, Option<Value>, bool)> {
    ts.iter()
        .map(|t| {
            let tick = matches!(
                t.cause,
                Cause::Timer {
                    kind: TimerKind::Window,
                    ..
                }
            );
            (t.now, t.value.clone(), tick)
        })
        .collect()
}

/// Watch at 0, a reading at 1 s, then a batch committed at 10.3 s holding a reading at 9.8 s.
fn late_batch_log() -> Log {
    let mut log = Log::default();
    log.watch(0, ConditionId(1), count_change(20 * SECOND, 10 * SECOND));
    num(&mut log, SECOND, SECOND, 1.0);
    num(&mut log, 10_300_000_000, 9_800_000_000, 2.0);
    log
}

#[test]
fn a_tick_due_before_a_batch_s_commit_excludes_that_batch_s_facts() {
    let log = late_batch_log();
    let until = 15 * SECOND;
    let got = one_by_one(&log, until);
    assert_eq!(got, judge(&log.entries, until).unwrap().transitions);
    let v = values_at(&got);
    assert!(
        v.contains(&(10 * SECOND, Some(Value::Num(1.0)), true)),
        "{v:?}"
    );
    assert!(
        v.contains(&(10_300_000_000, Some(Value::Num(2.0)), false)),
        "{v:?}"
    );
}

/// A core restored after every batch has no folds, so the tick seeds its fold: as of the frontier's position, not
/// the batch's.
#[test]
fn a_tick_seeding_its_fold_reads_as_of_the_frontier_not_the_batch_in_flight() {
    let log = late_batch_log();
    let until = 15 * SECOND;
    let drive = Drive {
        cuts: vec![true; 64],
        floors: Vec::new(),
        restores: vec![true; 64],
    };
    let (got, _) = run(&log, &drive, until);
    assert_eq!(got, judge(&log.entries, until).unwrap().transitions);
}

#[test]
fn two_consumers_with_the_same_window_gate_judge_alike() {
    let gate = count_change(5 * SECOND, SECOND);
    let mut a = Log::default();
    let mut b = Log::default();
    a.watch(0, ConditionId(1), gate.clone());
    b.other(0);
    for k in 1..=12 {
        let at = k * SECOND;
        num(&mut a, at, at - SECOND / 2, 1.0);
        num(&mut b, at, at - SECOND / 2, 1.0);
        if k == 4 {
            a.other(at);
            b.watch(at, ConditionId(1), gate.clone());
        }
    }
    let until = 20 * SECOND;
    let (mut ca, mut cb) = (Core::new(), Core::new());
    let (mut ga, mut gb) = (Vec::new(), Vec::new());
    for (k, ((commit, ia), (_, ib))) in a.items.iter().zip(&b.items).enumerate() {
        ga.extend(
            ca.apply_batch(*commit, std::slice::from_ref(ia), &a.replay)
                .unwrap(),
        );
        gb.extend(
            cb.apply_batch(*commit, std::slice::from_ref(ib), &b.replay)
                .unwrap(),
        );
        // One consumer's ticks run ahead of the other's.
        if a.items.get(k + 1).is_some_and(|(next, _)| next > commit) {
            ga.extend(ca.advance(commit + SECOND / 2, &a.replay).unwrap());
        }
    }
    ga.extend(ca.advance(until, &a.replay).unwrap());
    gb.extend(cb.advance(until, &b.replay).unwrap());
    assert_eq!(ga, judge(&a.entries, until).unwrap().transitions);
    assert_eq!(gb, judge(&b.entries, until).unwrap().transitions);
    assert_eq!(
        ca.states().values().next().map(|s| &s.0),
        cb.states().values().next().map(|s| &s.0)
    );
}

#[test]
fn a_funnel_tick_ahead_of_a_commit_does_not_move_a_gate_s_window() {
    let log = late_batch_log();
    let until = 15 * SECOND;
    // The deliverer's clock moved the core to 9.9 s before the batch committed at 10.3 s.
    let drive = Drive {
        cuts: vec![true; 64],
        floors: vec![4; 64],
        restores: Vec::new(),
    };
    let (got, _) = run(&log, &drive, until);
    assert_eq!(got, judge(&log.entries, until).unwrap().transitions);
}

#[test]
fn an_each_window_gate_seeds_a_series_that_starts_to_match_as_of_its_definition() {
    let mut log = Log::default();
    let each = Gate {
        selector: Selector::Each(PATTERN.into()),
        ..count_change(10 * SECOND, SECOND)
    };
    log.watch(0, ConditionId(1), each);
    // Facts of a series not yet matching, then its definition, then more.
    for k in 1..=4 {
        num(&mut log, k * SECOND, k * SECOND, 1.0);
    }
    log.define(5 * SECOND, S, &["room/a/temp"]);
    num(&mut log, 6 * SECOND, 6 * SECOND, 1.0);
    let until = 20 * SECOND;
    let drive = Drive {
        cuts: Vec::new(),
        floors: Vec::new(),
        restores: vec![true; 64],
    };
    let model = judge(&log.entries, until).unwrap().transitions;
    assert_eq!(one_by_one(&log, until), model);
    assert_eq!(run(&log, &drive, until).0, model);
    assert!(
        model.iter().any(|t| t.value == Some(Value::Num(5.0))),
        "{model:?}"
    );
}

#[test]
fn a_redefinition_inside_a_window_reseeds_its_fold_under_the_new_parameters() {
    let mut log = Log::default();
    log.define(0, S, &["room/a/temp"]);
    log.watch(
        0,
        ConditionId(1),
        wgate(
            window(10 * SECOND, Aggregate::Avg, 0, SECOND),
            Kind::Change { deadband: 0.0 },
            None,
        ),
    );
    num(&mut log, SECOND, SECOND, 1.0);
    num(&mut log, 3 * SECOND, 3 * SECOND, 5.0);
    // Staleness 1 s from 4 s: the readings before it now cover 1 s each.
    log.define_p(
        4 * SECOND,
        S,
        &["room/a/temp"],
        Params::new(SeriesKind::Gauge, Some(SECOND)),
    );
    num(&mut log, 6 * SECOND, 6 * SECOND, 3.0);
    let until = 20 * SECOND;
    let model = judge(&log.entries, until).unwrap().transitions;
    let drive = Drive {
        cuts: vec![false; 64],
        floors: vec![2; 64],
        restores: Vec::new(),
    };
    assert_eq!(one_by_one(&log, until), model);
    assert_eq!(run(&log, &drive, until).0, model);
}

#[test]
fn a_parameter_change_drops_the_series_folds_and_judgement_goes_on() {
    let mut log = late_batch_log();
    let position = log.next();
    log.entries.push(Entry::Other {
        position,
        commit_time: 11 * SECOND,
    });
    let body = Body::Params { series: S };
    log.items.push((11 * SECOND, Item { position, body }));
    num(&mut log, 12 * SECOND, 11 * SECOND, 4.0);
    let until = 40 * SECOND;
    let mut core = Core::new();
    let mut got = Vec::new();
    for (commit, item) in &log.items {
        got.extend(
            core.apply_batch(*commit, std::slice::from_ref(item), &log.replay)
                .unwrap(),
        );
        if matches!(item.body, Body::Params { .. }) {
            assert!(core.windows.keys().is_empty());
        }
    }
    got.extend(core.advance(until, &log.replay).unwrap());
    assert_eq!(got, judge(&log.entries, until).unwrap().transitions);
}

#[test]
fn folds_are_dropped_with_the_last_instance_reading_them_and_on_a_reset() {
    let mut log = Log::default();
    log.watch(0, ConditionId(1), count_change(5 * SECOND, SECOND));
    log.watch(0, ConditionId(2), count_change(5 * SECOND, SECOND));
    log.watch(0, ConditionId(3), count_change(7 * SECOND, SECOND));
    num(&mut log, SECOND, SECOND, 1.0);
    let mut core = Core::new();
    for (commit, item) in &log.items {
        core.apply_batch(*commit, std::slice::from_ref(item), &log.replay)
            .unwrap();
    }
    assert_eq!(core.windows.keys(), vec![(S, 5 * SECOND), (S, 7 * SECOND)]);
    let p = log.next();
    let unwatch = |id| Item {
        position: p,
        body: Body::Unwatch {
            id: ConditionId(id),
        },
    };
    core.apply_batch(2 * SECOND, &[unwatch(1)], &log.replay)
        .unwrap();
    assert_eq!(core.windows.keys().len(), 2);
    let p = log.next();
    core.apply_batch(
        2 * SECOND,
        &[Item {
            position: p,
            ..unwatch(3)
        }],
        &log.replay,
    )
    .unwrap();
    assert_eq!(core.windows.keys(), vec![(S, 5 * SECOND)]);
    let p = log.next();
    let reset = Item {
        position: p,
        body: Body::Reset,
    };
    core.apply_batch(3 * SECOND, &[reset], &log.replay).unwrap();
    // The reset's evaluation creates the fold again, seeded as of the reset.
    assert_eq!(core.windows.keys(), vec![(S, 5 * SECOND)]);
    let snap = Core::restore(core.snapshot(), core.defs.clone(), &log.replay).unwrap();
    assert!(snap.windows.keys().is_empty());
}

#[test]
fn a_reset_drops_a_fold_so_its_aggregate_forgets_what_the_reset_voids() {
    let w = Window {
        width: 5 * SECOND,
        aggregate: Aggregate::Count,
        min_coverage: 0,
        cadence: SECOND,
    };
    let mut log = Log::default();
    log.watch(0, ConditionId(1), count_change(5 * SECOND, SECOND));
    num(&mut log, SECOND, SECOND, 1.0);
    let mut core = Core::new();
    for (commit, item) in &log.items {
        core.apply_batch(*commit, std::slice::from_ref(item), &log.replay)
            .unwrap();
    }
    let p = log.next();
    let voided = log.replay.without_before(p);
    let reset = Item {
        position: p,
        body: Body::Reset,
    };
    core.apply_batch(3 * SECOND, &[reset], &voided).unwrap();
    let read = core.windows.value(S, &w, 3 * SECOND, p, &voided).unwrap();
    assert_eq!(read, Some(Value::Num(0.0)));
}

#[test]
fn a_fact_outranked_is_not_fed_to_a_fold() {
    let mut log = Log::default();
    log.watch(
        0,
        ConditionId(1),
        wgate(
            window(10 * SECOND, Aggregate::Max, 0, SECOND),
            Kind::Change { deadband: 0.0 },
            None,
        ),
    );
    log.fact_v(S, SECOND, SECOND, Value::Num(1.0), Quality::Good, Some(5));
    log.fact_v(
        S,
        2 * SECOND,
        SECOND,
        Value::Num(9.0),
        Quality::Good,
        Some(1),
    );
    let until = 15 * SECOND;
    let got = one_by_one(&log, until);
    assert_eq!(got, judge(&log.entries, until).unwrap().transitions);
    assert!(got.iter().all(|t| t.value != Some(Value::Num(9.0))));
}

#[test]
fn a_failed_window_read_fails_the_call() {
    let log = late_batch_log();
    for read in ["readings", "params"] {
        let h = Failing {
            replay: &log.replay,
            fail: read,
        };
        let (commit, item) = &log.items[0];
        let err = Core::new().apply_batch(*commit, std::slice::from_ref(item), &h);
        assert_eq!(err, Err(CoreError::History(HistoryError(read.into()))));
    }
}

#[test]
fn a_restored_core_rebuilds_its_folds_and_judges_alike() {
    let mut log = Log::default();
    log.watch(0, ConditionId(1), count_change(70 * MINUTE, MINUTE));
    for k in 1..=90 {
        num(
            &mut log,
            k * MINUTE,
            k * MINUTE - SECOND,
            f64::from(k as u8 % 7),
        );
    }
    let until = 200 * MINUTE;
    let model = judge(&log.entries, until).unwrap();
    let drive = Drive {
        cuts: vec![true; 64],
        floors: vec![3; 64],
        restores: vec![false, false, true],
    };
    let (got, core) = run(&log, &drive, until);
    assert_eq!(got, model.transitions);
    assert_eq!(core.states(), model.states);
    assert!(
        model
            .transitions
            .iter()
            .any(|t| t.to != Some(GateState::Unknown))
    );
}

/// The hold seed's window sees the facts committed before its look-back (Q-8611).
#[test]
fn a_hold_seed_s_window_reads_the_facts_committed_before_its_look_back() {
    let mut log = Log::default();
    for k in 1..=10 {
        num(&mut log, k * SECOND, k * SECOND, 1.0);
    }
    log.watch(
        30 * SECOND,
        ConditionId(1),
        wgate(
            window(20 * SECOND, Aggregate::Count, 0, SECOND),
            Kind::Levels(vec![
                Level::at(7.0).clear(2.0).hold(10 * SECOND, 12 * SECOND),
            ]),
            None,
        ),
    );
    let until = 45 * SECOND;
    let model = judge(&log.entries, until).unwrap().transitions;
    assert_eq!(one_by_one(&log, until), model);
    assert_eq!(model[0].to, Some(GateState::Level(1)), "{model:#?}");
    assert_eq!(one_by_one(&log, until), model);
}

#[test]
fn a_shed_window_fold_judges_as_the_model_and_holds_no_bytes() {
    let mut log = Log::default();
    log.watch(0, ConditionId(1), count_change(5 * SECOND, SECOND));
    for k in 1..=12 {
        num(&mut log, k * SECOND, k * SECOND - SECOND / 2, 1.0);
    }
    let until = 20 * SECOND;
    let mut core = Core::new();
    let mut got = Vec::new();
    for (k, (commit, item)) in log.items.iter().enumerate() {
        got.extend(
            core.apply_batch(*commit, std::slice::from_ref(item), &log.replay)
                .unwrap(),
        );
        got.extend(core.advance(*commit, &log.replay).unwrap());
        if k == 4 {
            let (key, bytes) = core.largest_window().unwrap();
            assert!(bytes > 0);
            core.shed_window(key);
        }
        if k >= 4 {
            assert_eq!(core.window_bytes(), 0, "a shed fold stays shed");
        }
    }
    got.extend(core.advance(until, &log.replay).unwrap());
    assert_eq!(got, judge(&log.entries, until).unwrap().transitions);
}

/// A core holding one window fold over `n` readings, for the deliverer's budget tests.
pub(crate) fn core_holding_a_fold(n: i64) -> Core {
    let mut log = Log::default();
    log.watch(0, ConditionId(1), count_change(n * SECOND, SECOND));
    for k in 1..=n {
        num(&mut log, k * SECOND, k * SECOND - SECOND / 2, 1.0);
    }
    let mut core = Core::new();
    for (commit, item) in &log.items {
        core.apply_batch(*commit, std::slice::from_ref(item), &log.replay)
            .unwrap();
        core.advance(*commit, &log.replay).unwrap();
    }
    assert!(core.window_bytes() > 0);
    core
}

#[test]
fn a_cloned_core_keeps_a_shed_fold_shed() {
    let mut core = core_holding_a_fold(8);
    let (key, _) = core.largest_window().unwrap();
    core.shed_window(key);
    let mut log = Log::default();
    log.watch(0, ConditionId(1), count_change(8 * SECOND, SECOND));
    for k in 1..=9 {
        num(&mut log, k * SECOND, k * SECOND - SECOND / 2, 1.0);
    }
    let mut clone = core.clone();
    let (commit, item) = log.items.last().unwrap();
    clone
        .apply_batch(*commit, std::slice::from_ref(item), &log.replay)
        .unwrap();
    clone.advance(*commit + SECOND, &log.replay).unwrap();
    assert_eq!(
        clone.window_bytes(),
        0,
        "the clone reads the shed pair from the source"
    );
}
