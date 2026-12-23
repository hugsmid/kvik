//! Condition funnels over a rolling window (live-54 §3.3, §6), on both backends: routing, evaluation on facts and on
//! the tick, the value a trigger carries (D2) and the latch across a restart.

mod common;

use std::time::Duration;

use common::{BACKENDS, at, block_on, config_on, start, store_on};
use kvik::env::ManualClock;
use kvik::{
    Aggregate, Backend, ChangedAtKind, Condition, ConditionState, Consumer, ConsumerError,
    Delivery, DeliveryKind, Funnel, IntervalLength, Kind, Operator, Reading, ResyncPart, Select,
    SeriesId, SeriesSpec, Start, Store, Timing, Trigger, TriggerCause, Value, ValueType, Window,
};

fn gauge(name: &str) -> SeriesSpec {
    SeriesSpec::new(
        name,
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    )
    .expected_interval(Duration::from_secs(1))
}

fn num(id: SeriesId, secs: i64, v: f64) -> Reading {
    Reading::new(id, at(secs), Value::F64(v))
}

fn drain(c: &mut Consumer) -> Vec<Delivery> {
    let mut out = Vec::new();
    while let Some(d) = c.try_next().unwrap() {
        block_on(c.confirm(d.id)).unwrap();
        out.push(d);
    }
    out
}

fn triggers(ds: &[Delivery]) -> Vec<Trigger> {
    ds.iter()
        .filter_map(|d| match &d.kind {
            DeliveryKind::Trigger(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

fn resyncs(ds: &[Delivery]) -> Vec<ResyncPart> {
    ds.iter()
        .filter_map(|d| match &d.kind {
            DeliveryKind::Resync(r) => Some(r.clone()),
            _ => None,
        })
        .collect()
}

fn windowed(g: SeriesId, aggregate: Aggregate, secs: u64, c: Condition) -> Funnel {
    Funnel {
        series: Select::Ids(vec![g]),
        operator: Some(Operator::rolling(aggregate, Duration::from_secs(secs))),
        condition: Some(c),
    }
}

fn kind(r: Result<kvik::FunnelId, ConsumerError>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => format!("{e:?}")
            .split([' ', '(', '{'])
            .next()
            .unwrap()
            .into(),
    }
}

/// Each shape the design names, accepted or refused by error name, the same on both backends. The limits only the
/// durable backend has are in the tests after it.
#[test]
fn windowed_funnel_shapes_are_accepted_and_refused_alike_on_both_backends() {
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "funnel-window-shapes");
        let g = block_on(s.define_series(gauge("a/b/power"))).unwrap();
        let energy = block_on(s.define_series(SeriesSpec::new(
            "a/b/import",
            Kind::Interval {
                value: ValueType::F64,
                length: IntervalLength::Fixed {
                    d: Duration::from_secs(1_800),
                    phase: Duration::ZERO,
                },
            },
            "kWh",
        )))
        .unwrap();
        let fc = block_on(
            s.define_series(
                gauge("a/b/forecast")
                    .timing(Timing::Forecast)
                    .versioned(ChangedAtKind::Time),
            ),
        )
        .unwrap();
        let c = block_on(s.consumer("shapes", Start::Now, Select::None)).unwrap();
        let op = |secs| Some(Operator::rolling(Aggregate::Avg, Duration::from_secs(secs)));
        let route = |f: Funnel| kind(block_on(c.route(f)));
        let mut got = vec![
            route(Funnel {
                series: Select::Ids(vec![g]),
                operator: op(60),
                condition: None,
            }),
            route(windowed(
                g,
                Aggregate::Avg,
                60,
                Condition::held_for(1.0, Duration::from_secs(5)),
            )),
            route(windowed(g, Aggregate::Avg, 0, Condition::above(1.0))),
            route(windowed(
                energy,
                Aggregate::Avg,
                3_600,
                Condition::above(1.0),
            )),
            route(windowed(
                energy,
                Aggregate::Sum,
                3_600,
                Condition::above(1.0),
            )),
            route(Funnel {
                series: Select::Ids(vec![fc]),
                operator: None,
                condition: Some(Condition::above(1.0)),
            }),
            route(windowed(fc, Aggregate::Max, 3_600, Condition::above(1.0))),
            route(windowed(
                g,
                Aggregate::Max,
                86_400,
                Condition::on_change(1.0),
            )),
        ];
        let wide = route(windowed(g, Aggregate::Max, 86_401, Condition::above(1.0)));
        assert_eq!(
            got,
            [
                "NotSupportedYet",
                "NotSupportedYet",
                "Route",
                "Route",
                "ok",
                "Route",
                "ok",
                "ok",
            ],
            "{b:?}"
        );
        got.clear();
        assert_eq!(wide, "ok", "{b:?}");
        assert_eq!(c.routes().unwrap().len(), 4);
    }
}

const DAY: u64 = 86_400;

/// Q-12759, Q-12927, Q-12931: what no stored node could serve keeps the 24-hour cap, on the durable backend.
#[test]
fn a_wide_operator_is_refused_over_an_interval_series_a_series_without_the_quarter_hour_level_and_a_store_without_a_tree()
 {
    let interval = |d: u64| {
        SeriesSpec::new(
            format!("a/b/import{d}"),
            Kind::Interval {
                value: ValueType::F64,
                length: IntervalLength::Fixed {
                    d: Duration::from_secs(d),
                    phase: Duration::ZERO,
                },
            },
            "kWh",
        )
    };
    let every =
        |ms: u64| gauge(&format!("a/b/every{ms}")).expected_interval(Duration::from_millis(ms));
    let state = SeriesSpec::new(
        "a/b/state",
        Kind::State {
            values: kvik::StateValues::Bool,
        },
        "",
    );
    for tree in [true, false] {
        let clock = ManualClock::new(start());
        let cfg = config_on(
            Backend::Durable,
            &format!("funnel-window-wide-refused-{tree}"),
            &clock,
        )
        .tree(kvik::TreeConfig::default().enabled(tree));
        let s = block_on(Store::open(cfg)).unwrap();
        let c = block_on(s.consumer("w", Start::Now, Select::None)).unwrap();
        let both = |spec: SeriesSpec| {
            let id = block_on(s.define_series(spec)).unwrap();
            [DAY, DAY + 1].map(|secs| {
                let f = windowed(id, Aggregate::Count, secs, Condition::above(1.0));
                match block_on(c.route(f)) {
                    Ok(_) => "ok".to_string(),
                    Err(ConsumerError::NotSupportedYet { what }) => what.to_string(),
                    Err(e) => panic!("{e:?}"),
                }
            })
        };
        let refused = |spec: SeriesSpec, why: &str| {
            let [day, wide] = both(spec);
            assert_eq!(day, "ok", "{why}");
            assert!(wide.contains(why), "{wide} for {why}");
        };
        refused(interval(5), "interval series");
        refused(interval(1_800), "interval series");
        refused(state.clone(), "expected interval");
        refused(every(60_001), "expected interval");
        if tree {
            assert_eq!(both(every(60_000)), ["ok", "ok"]);
        } else {
            refused(every(60_000), "summary tree");
        }
    }
}

/// Q-8112, to the nanosecond; the refused width writes nothing.
#[test]
fn an_operator_of_400_days_is_accepted_and_one_nanosecond_more_is_refused() {
    let (s, _clock) = store_on(Backend::Durable, "funnel-window-400-days");
    let g = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let c = block_on(s.consumer("w", Start::Now, Select::None)).unwrap();
    let of = |width| Funnel {
        series: Select::Ids(vec![g]),
        operator: Some(Operator::rolling(Aggregate::Avg, width)),
        condition: Some(Condition::above(1.0)),
    };
    let most = Duration::from_secs(400 * DAY);
    assert_eq!(
        kind(block_on(c.route(of(most + Duration::from_nanos(1))))),
        "NotSupportedYet"
    );
    assert!(c.routes().unwrap().is_empty());
    let id = block_on(c.route(of(most))).unwrap();
    assert_eq!(c.routes().unwrap(), vec![(id, of(most))]);
}

/// Q-91 (c): routed at every start, a funnel in force is its id also where it would be refused now, here in a store
/// opened without its tree. A new one is refused.
#[test]
fn a_wide_funnel_in_force_is_returned_unchanged_when_routed_again() {
    let clock = ManualClock::new(start());
    let cfg = config_on(Backend::Durable, "funnel-window-wide-again", &clock);
    let s = block_on(Store::open(cfg.clone())).unwrap();
    let g = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let f = |days: u64| windowed(g, Aggregate::Avg, days * DAY, Condition::above(1.0));
    let c = block_on(s.consumer("w", Start::Now, Select::None)).unwrap();
    let id = block_on(c.route(f(30))).unwrap();
    assert_eq!(block_on(c.route(f(30))).unwrap(), id);
    drop(c);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let cfg = cfg.tree(kvik::TreeConfig::default().enabled(false));
    let s = block_on(Store::open(cfg)).unwrap();
    let c = block_on(s.consumer("w", Start::Now, Select::None)).unwrap();
    let before = s.stats().log.durable;
    assert_eq!(block_on(c.route(f(30))).unwrap(), id);
    assert_eq!(s.stats().log.durable, before, "nothing is written");
    assert_eq!(kind(block_on(c.route(f(31)))), "NotSupportedYet");
    assert_eq!(c.routes().unwrap(), vec![(id, f(30))]);
}

/// Q-8117 (A1.5 N6): a threshold crossed and cleared by two facts of one batch is evaluated once, after the batch, on
/// both backends: no transition.
#[test]
fn a_threshold_crossed_and_cleared_inside_one_batch_sends_nothing_on_both_backends() {
    for b in BACKENDS {
        for op in [false, true] {
            let (s, clock) = store_on(b, "funnel-window-one-batch");
            let g = block_on(s.define_series(gauge("a/b/power"))).unwrap();
            let mut c = block_on(s.consumer("w", Start::Now, Select::None)).unwrap();
            let cond = Condition::above(50.0).clear_below(30.0);
            let f = if op {
                windowed(g, Aggregate::Last, 60, cond)
            } else {
                Funnel {
                    series: Select::Ids(vec![g]),
                    operator: None,
                    condition: Some(cond),
                }
            };
            block_on(c.route(f)).unwrap();
            clock.advance(Duration::from_secs(5));
            block_on(s.emit(&[num(g, 1, 100.0), num(g, 2, 0.0)])).unwrap();
            assert_eq!(triggers(&drain(&mut c)), vec![], "{b:?} operator {op}");
        }
    }
}

/// D2: a windowed trigger's value is what `Reader::window` gives at the same instant; on a fact and on the tick that
/// moves a value out of the window, both backends send the same states and causes.
#[test]
fn a_windowed_trigger_carries_the_reader_window_value_and_fires_on_the_tick() {
    let mut seen = Vec::new();
    for b in BACKENDS {
        let (s, clock) = store_on(b, "funnel-window-d2");
        let g = block_on(s.define_series(gauge("a/b/power"))).unwrap();
        let mut c = block_on(s.consumer("w", Start::Now, Select::None)).unwrap();
        let w = Window::rolling(Duration::from_secs(10));
        block_on(c.route(windowed(
            g,
            Aggregate::Avg,
            10,
            Condition::above(50.0).clear_below(30.0),
        )))
        .unwrap();
        let mut out = Vec::new();
        let mut check = |c: &mut Consumer, s: &Store| {
            for t in triggers(&drain(c)) {
                let read = s
                    .reader()
                    .window(g, w.clone(), Aggregate::Avg)
                    .unwrap()
                    .number();
                if b == Backend::Durable {
                    assert_eq!(t.value, read, "D2");
                    assert!(t.coverage.is_some());
                }
                out.push((t.state, t.cause));
            }
        };
        clock.advance(Duration::from_secs(1));
        block_on(s.emit(&[num(g, 0, 100.0)])).unwrap();
        check(&mut c, &s);
        clock.advance(Duration::from_secs(3));
        block_on(s.emit(&[num(g, 3, 0.0)])).unwrap();
        check(&mut c, &s);
        // The 100 leaves the window: the average falls to 0 on the tick alone.
        for _ in 0..12 {
            clock.advance(Duration::from_secs(1));
            s.tick().unwrap();
            check(&mut c, &s);
        }
        assert_eq!(
            out,
            vec![
                (ConditionState::True, TriggerCause::Fact),
                (ConditionState::False, TriggerCause::Timer),
            ],
            "{b:?}"
        );
        seen.push(out);
    }
    assert_eq!(seen[0], seen[1]);
}

/// A1.5 S7: a windowed funnel's re-attach trigger carries the value and coverage of the node at that instant.
#[test]
fn a_windowed_reattach_trigger_carries_the_window_value_on_both_backends() {
    let mut seen = Vec::new();
    for b in BACKENDS {
        let clock = ManualClock::new(start());
        let mut cfg = config_on(b, "funnel-window-reattach", &clock);
        cfg.limits.consumer_queue = 4;
        let s = block_on(Store::open(cfg)).unwrap();
        let g = block_on(s.define_series(gauge("a/b/power"))).unwrap();
        let h = block_on(s.define_series(gauge("a/c/power"))).unwrap();
        let mut c = block_on(s.consumer("w", Start::Now, Select::None)).unwrap();
        block_on(c.route(Funnel::facts(Select::Ids(vec![h])))).unwrap();
        block_on(c.route(windowed(g, Aggregate::Max, 60, Condition::above(50.0)))).unwrap();
        for i in 0..4 {
            clock.advance(Duration::from_secs(1));
            block_on(s.emit(&[num(h, i, 1.0)])).unwrap();
        }
        clock.advance(Duration::from_secs(1));
        block_on(s.emit(&[num(g, 4, 100.0)])).unwrap();
        let ts = triggers(&drain(&mut c));
        let read = s
            .reader()
            .window(g, Window::rolling(Duration::from_secs(60)), Aggregate::Max)
            .unwrap()
            .number();
        let mut out = Vec::new();
        for t in &ts {
            if b == Backend::Durable && t.cause == TriggerCause::Reattach {
                assert_eq!(t.value, read, "S2 value");
                assert!(t.coverage.is_some(), "S2 coverage");
            }
            out.push((t.state.clone(), t.cause));
        }
        assert!(
            out.contains(&(ConditionState::True, TriggerCause::Reattach)),
            "{b:?} {out:?}"
        );
        seen.push(out);
    }
    assert_eq!(seen[0], seen[1]);
}

fn resume_on(
    b: Backend,
    fall_while_down: bool,
) -> (Option<ConditionState>, bool, Vec<ConditionState>) {
    let clock = ManualClock::new(start());
    let name = format!("funnel-window-resume-{fall_while_down}");
    let s = block_on(Store::open(config_on(b, &name, &clock))).unwrap();
    let g = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let mut c = block_on(s.consumer("w", Start::Now, Select::None)).unwrap();
    block_on(c.route(windowed(
        g,
        Aggregate::Avg,
        300,
        Condition::above(50.0).clear_below(30.0),
    )))
    .unwrap();
    clock.advance(Duration::from_secs(1));
    block_on(s.emit(&[num(g, 0, 100.0)])).unwrap();
    let t = triggers(&drain(&mut c));
    assert_eq!(t.len(), 1);
    assert_eq!(t[0].state, ConditionState::True);
    clock.advance(Duration::from_secs(1));
    s.tick().unwrap();
    drop(c);
    block_on(s.shutdown()).unwrap();
    drop(s);
    clock.advance(Duration::from_secs(if fall_while_down { 700 } else { 60 }));
    let s = block_on(Store::open(config_on(b, &name, &clock))).unwrap();
    let mut c = block_on(s.consumer("w", Start::Now, Select::None)).unwrap();
    let mut ds = drain(&mut c);
    if fall_while_down {
        // Takes the five-minute average to 0.
        block_on(s.emit(&[num(g, 400, 0.0)])).unwrap();
    } else {
        // Between the levels: the latch holds.
        block_on(s.emit(&[num(g, 60, 40.0)])).unwrap();
    }
    ds.extend(drain(&mut c));
    let parts = resyncs(&ds);
    let f = &parts.last().expect("a resync").funnels[0];
    let after = triggers(&ds).into_iter().map(|t| t.state).collect();
    (f.condition.clone(), f.transition, after)
}

/// A threshold over a five-minute average true before a stop keeps its latch: the resume's resync is true and no
/// transition; a value between the levels written before the take sends nothing more, one that takes the average
/// below the clear level sends the false transition after the resync.
#[test]
fn a_windowed_threshold_keeps_its_latch_across_a_restart_on_both_backends() {
    for b in BACKENDS {
        assert_eq!(
            resume_on(b, false),
            (Some(ConditionState::True), false, vec![]),
            "{b:?}"
        );
        assert_eq!(
            resume_on(b, true),
            (
                Some(ConditionState::True),
                false,
                vec![ConditionState::False]
            ),
            "{b:?}"
        );
    }
}

/// D3: the durable backend holds a fold only while an attached consumer's funnel reads it.
#[test]
fn folds_are_held_only_while_an_attached_consumer_reads_them() {
    let clock = ManualClock::new(start());
    let s = block_on(Store::open(config_on(
        Backend::Durable,
        "funnel-window-d3",
        &clock,
    )))
    .unwrap();
    let folds = |s: &Store| s.stats().delivery.window_folds;
    let g = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let mut c = block_on(s.consumer("w", Start::Now, Select::None)).unwrap();
    let f = block_on(c.route(windowed(g, Aggregate::Max, 60, Condition::above(50.0)))).unwrap();
    clock.advance(Duration::from_secs(1));
    block_on(s.emit(&[num(g, 0, 100.0)])).unwrap();
    drain(&mut c);
    assert_eq!(folds(&s), 1);
    // A registry entry of the series drops its fold; the next evaluation seeds it again (A1.4).
    let reads = |s: &Store| s.stats().delivery.window_reopens;
    clock.advance(Duration::from_secs(1));
    s.tick().unwrap();
    drain(&mut c);
    let steady = reads(&s);
    clock.advance(Duration::from_secs(1));
    s.tick().unwrap();
    drain(&mut c);
    assert_eq!(
        reads(&s),
        steady,
        "a narrow fold reads nothing after its seed"
    );
    block_on(s.alias(g, "a/c/power")).unwrap();
    clock.advance(Duration::from_secs(1));
    s.tick().unwrap();
    drain(&mut c);
    assert!(reads(&s) > steady, "seeded again");
    assert_eq!(folds(&s), 1);
    let steady = reads(&s);
    block_on(s.set_parameters(
        g,
        at(0),
        kvik::ParameterChange::default().retention(kvik::RetentionClass::Diagnostic {
            period: Duration::from_secs(3_600),
        }),
    ))
    .unwrap();
    clock.advance(Duration::from_secs(1));
    s.tick().unwrap();
    drain(&mut c);
    assert!(reads(&s) > steady, "seeded again after a parameter change");
    assert_eq!(folds(&s), 1);
    block_on(c.unroute(f)).unwrap();
    drain(&mut c);
    assert_eq!(folds(&s), 0);
    block_on(c.route(windowed(g, Aggregate::Max, 60, Condition::above(50.0)))).unwrap();
    clock.advance(Duration::from_secs(1));
    s.tick().unwrap();
    drain(&mut c);
    assert_eq!(folds(&s), 1);
    drop(c);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = block_on(Store::open(config_on(
        Backend::Durable,
        "funnel-window-d3",
        &clock,
    )))
    .unwrap();
    block_on(s.emit(&[num(g, 2, 100.0)])).unwrap();
    s.tick().unwrap();
    assert_eq!(folds(&s), 0, "no consumer attached");
}

/// The triggers of ten windowed funnels over ten minutes of 1 Hz data, with `limits.window_memory` at `memory`, and
/// the folds shed on the way.
fn shed_run(name: &str, memory: Option<u64>) -> (Vec<(u32, ConditionState)>, u64) {
    let clock = ManualClock::new(start());
    let mut config = config_on(Backend::Durable, name, &clock);
    if let Some(m) = memory {
        config.limits.window_memory = m;
    }
    let s = block_on(Store::open(config)).unwrap();
    let g = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let mut c = block_on(s.consumer("w", Start::Now, Select::None)).unwrap();
    for k in 0..10u64 {
        let f = windowed(
            g,
            Aggregate::Avg,
            30 + 30 * k,
            Condition::above(50.0 + k as f64),
        );
        block_on(c.route(f)).unwrap();
    }
    let mut got = Vec::new();
    for k in 0..600i64 {
        clock.advance(Duration::from_secs(1));
        block_on(s.emit(&[num(g, k, ((k / 40) % 3) as f64 * 50.0)])).unwrap();
        s.tick().unwrap();
        for t in triggers(&drain(&mut c)) {
            got.push((t.funnel.0, t.state));
        }
    }
    let shed = s.stats().delivery.window_shed;
    (got, shed)
}

/// Live-54 §3.5: a budget forced small sheds folds to the slow path; what the consumer is sent is unchanged.
#[test]
fn a_budget_forced_small_sheds_folds_and_sends_the_same_triggers() {
    let (full, none) = shed_run("funnel-window-full", None);
    let (small, shed) = shed_run("funnel-window-small", Some(4 << 10));
    assert_eq!(none, 0);
    assert!(shed > 0, "a fold is shed");
    assert!(!full.is_empty());
    assert_eq!(small, full);
}
