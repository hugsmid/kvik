//! Times, durations, counts and parameters at the edges of their types, on both backends: each works or is refused
//! with an error that names the field, and never panics or wraps. A build without overflow checks wraps where a
//! debug build panics, so these tests assert values, and run in both.

#[path = "edge_values/calls.rs"]
mod calls;
mod common;
#[path = "edge_values/consumers.rs"]
mod consumers;
#[path = "edge_values/deliveries.rs"]
mod deliveries;
#[path = "edge_values/property.rs"]
mod property;

use std::fmt::Debug;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use common::durable::{gauge, num};
use common::{BACKENDS, at, block_on, forget_env, start, store_on};
use kvik::{
    Aggregate, CalendarPeriod, CalendarWindow, CounterRules, DefineError, Fact, IntervalLength,
    Kind, LocalDate, ParameterChange, QueryError, Reading, Resolution, RetentionClass, SeriesId,
    SeriesInfo, SeriesSpec, Span, Store, Timestamp, Value, ValueType, View, Window,
};

const MIN: Timestamp = Timestamp(i64::MIN);
const MAX: Timestamp = Timestamp(i64::MAX);
const MINUTE: i64 = 60_000_000_000;
const LONGEST: u64 = i64::MAX as u64;
/// The longest expected interval whose default staleness limit, 3 times it, is still a time.
const THIRD: u64 = LONGEST / 3;

fn ns(n: u64) -> Duration {
    Duration::from_nanos(n)
}

/// What `call` gives on a fresh store of each backend: the same, with no panic, and a clean stop after it.
fn both<R: PartialEq + Debug>(name: &str, call: impl Fn(&Store) -> R) -> R {
    let [model, durable] = BACKENDS.map(|b| {
        let store = format!("edge-{name}-{b:?}");
        let (s, _clock) = store_on(b, &store);
        let got = catch_unwind(AssertUnwindSafe(|| call(&s)))
            .unwrap_or_else(|_| panic!("{name} panicked on {b:?}"));
        block_on(s.shutdown()).unwrap();
        forget_env(&store);
        got
    });
    assert_eq!(model, durable, "{name}: model, then durable");
    model
}

/// The field a definition is refused for, or the series as the store shows it.
fn define(s: &Store, spec: SeriesSpec) -> Result<SeriesInfo, &'static str> {
    match block_on(s.define_series(spec)) {
        Ok(id) => Ok(s.series(id).unwrap()),
        Err(DefineError::Invalid { field, .. }) => Err(field),
        Err(e) => panic!("{e}"),
    }
}

fn counter(name: &str) -> SeriesSpec {
    let value = ValueType::F64;
    SeriesSpec::new(name, Kind::Counter { value }, "kWh")
}

fn interval(name: &str, d: Duration, phase: Duration) -> SeriesSpec {
    let kind = Kind::Interval {
        value: ValueType::F64,
        length: IntervalLength::Fixed { d, phase },
    };
    SeriesSpec::new(name, kind, "kWh")
}

fn plain(name: &str) -> SeriesSpec {
    let value = ValueType::F64;
    SeriesSpec::new(name, Kind::Gauge { value }, "W")
}

fn facts(s: &Store, id: SeriesId, from: Timestamp, to: Timestamp) -> Vec<Fact> {
    let read = s.reader().facts(id, from..to, View::History).unwrap();
    read.collect::<Result<_, _>>().unwrap()
}

fn count(s: &Store, id: SeriesId, from: Timestamp, to: Timestamp) -> u64 {
    let w = Window::absolute(from..to);
    s.reader().window(id, w, Aggregate::Count).unwrap().count
}

#[test]
fn an_expected_interval_whose_staleness_limit_passes_292_years_is_refused_by_name() {
    let info = both("expected-third", |s| {
        define(s, plain("p/g/a").expected_interval(ns(THIRD)))
    })
    .unwrap();
    assert_eq!(info.spec.expected_interval, Some(ns(THIRD)));
    assert_eq!(info.staleness, Some(ns(3 * THIRD)));
    for (i, e) in [THIRD + 1, LONGEST].into_iter().enumerate() {
        let got = both(&format!("expected-over-{i}"), |s| {
            define(s, plain("p/g/a").expected_interval(ns(e)))
        });
        assert_eq!(got, Err("expected_interval"), "{e} ns");
    }
}

#[test]
fn an_expected_interval_past_97_years_is_taken_with_a_staleness_limit_set() {
    let info = both("expected-set", |s| {
        let spec = plain("p/g/a").expected_interval(ns(LONGEST));
        define(s, spec.staleness(ns(1)))
    })
    .unwrap();
    assert_eq!(info.spec.expected_interval, Some(ns(LONGEST)));
    assert_eq!(info.staleness, Some(ns(1)));
}

#[test]
fn an_interval_length_past_97_years_is_refused_by_name_or_taken_with_a_limit() {
    let info = both("length-third", |s| {
        define(s, interval("p/i/a", ns(THIRD), Duration::ZERO))
    })
    .unwrap();
    assert_eq!(info.staleness, Some(ns(3 * THIRD)));
    let refused = both("length-over", |s| {
        define(s, interval("p/i/a", ns(THIRD + 1), Duration::ZERO))
    });
    assert_eq!(refused, Err("kind"));
    let info = both("length-set", |s| {
        let spec = interval("p/i/a", ns(LONGEST), ns(LONGEST - 1));
        define(s, spec.staleness(ns(LONGEST)))
    })
    .unwrap();
    assert_eq!(info.staleness, Some(ns(LONGEST)));
    assert_eq!(
        info.spec.kind,
        interval("p/i/a", ns(LONGEST), ns(LONGEST - 1)).kind
    );
}

#[test]
fn each_definition_field_out_of_range_is_named() {
    type Set = fn(Duration) -> SeriesSpec;
    // Field, how to set it, and the longest value it takes.
    let durations: [(&str, Set, u64); 5] = [
        (
            "expected_interval",
            |d| plain("p/g/a").expected_interval(d),
            THIRD,
        ),
        ("staleness", |d| plain("p/g/a").staleness(d), LONGEST),
        (
            "lateness_bound",
            |d| plain("p/g/a").lateness_bound(d),
            LONGEST,
        ),
        (
            "retention",
            |d| plain("p/g/a").retention(RetentionClass::Diagnostic { period: d }),
            LONGEST,
        ),
        ("kind", |d| interval("p/i/a", d, Duration::ZERO), THIRD),
    ];
    for (field, set, longest) in durations {
        for d in [ns(1), ns(longest)] {
            let got = both(&format!("{field}-{d:?}"), |s| define(s, set(d))).unwrap();
            let shown = match field {
                "expected_interval" => got.spec.expected_interval,
                "staleness" => got.staleness,
                "lateness_bound" => got.spec.lateness_bound,
                "retention" => match got.spec.retention {
                    RetentionClass::Diagnostic { period } => Some(period),
                    _ => None,
                },
                _ => match got.spec.kind {
                    Kind::Interval {
                        length: IntervalLength::Fixed { d, .. },
                        ..
                    } => Some(d),
                    _ => None,
                },
            };
            assert_eq!(shown, Some(d), "{field}");
        }
        for d in [
            Duration::ZERO,
            ns(longest + 1),
            ns(LONGEST + 1),
            Duration::MAX,
        ] {
            let got = both(&format!("{field}-{d:?}"), |s| define(s, set(d)));
            assert_eq!(got, Err(field), "{d:?}");
        }
    }
    for phase in [ns(10), ns(LONGEST), Duration::MAX] {
        let got = both(&format!("phase-{phase:?}"), |s| {
            define(s, interval("p/i/a", ns(10), phase))
        });
        assert_eq!(got, Err("kind"), "phase {phase:?}");
    }
    let rules = [
        (Some(0.0), 0.1),
        (Some(-1.0), 0.1),
        (Some(f64::NAN), 0.1),
        (Some(f64::INFINITY), 0.1),
        (None, f64::NAN),
        (None, -0.5),
        (None, 1.5),
        (None, f64::INFINITY),
    ];
    for (i, (wrap_at, ceiling)) in rules.into_iter().enumerate() {
        let got = both(&format!("counter-{i}"), |s| {
            define(
                s,
                counter("p/c/a").counter(CounterRules::new(wrap_at, ceiling)),
            )
        });
        assert_eq!(got, Err("counter"), "{wrap_at:?} {ceiling}");
    }
    for (i, ceiling) in [0.0, 1.0].into_iter().enumerate() {
        let rules = CounterRules::new(Some(f64::MIN_POSITIVE), ceiling);
        let got = both(&format!("counter-ok-{i}"), |s| {
            define(s, counter("p/c/a").counter(rules))
        });
        assert_eq!(got.unwrap().spec.counter, Some(rules));
    }
}

/// One series of each kind and a reading of it at `t`.
fn one_of_each(s: &Store, t: Timestamp) -> Vec<(SeriesId, Reading)> {
    let d = 1_000_000_000_u64;
    let phase = t.0.rem_euclid(d as i64) as u64;
    let flag = Kind::State {
        values: kvik::StateValues::Bool,
    };
    let specs = [
        (gauge("p/g/a"), Value::F64(2.0)),
        (counter("p/c/a"), Value::F64(3.0)),
        (interval("p/i/a", ns(d), ns(phase)), Value::F64(4.0)),
        (SeriesSpec::new("p/s/a", flag, ""), Value::Bool(true)),
        (
            SeriesSpec::new("p/t/a", Kind::Text, ""),
            Value::Text("x".into()),
        ),
    ];
    let define = |(spec, v)| {
        let id = block_on(s.define_series(spec)).unwrap();
        (id, Reading::new(id, t, v))
    };
    specs.into_iter().map(define).collect()
}

#[test]
fn a_reading_at_the_first_instant_is_recorded() {
    let end = Timestamp(MIN.0 + 10 * MINUTE);
    let got = both("first-instant", |s| {
        let series = one_of_each(s, MIN);
        let readings: Vec<_> = series.iter().map(|(_, r)| r.clone()).collect();
        let ack = block_on(s.emit(&readings)).unwrap();
        let read = |(id, _): &(SeriesId, Reading)| {
            (
                facts(s, *id, MIN, end),
                s.reader().at(*id, MIN, View::Current).unwrap(),
                count(s, *id, MIN, end),
            )
        };
        (ack, series.iter().map(read).collect::<Vec<_>>())
    });
    for (facts, at, count) in &got.1 {
        assert_eq!((facts.len(), *count), (1, 1));
        assert_eq!(facts[0].t, MIN);
        assert!(facts[0].flags.late && !facts[0].flags.future);
        assert!(at.is_some());
    }
}

#[test]
fn a_reading_at_the_last_instant_is_recorded() {
    let got = both("last-instant", |s| {
        let series = one_of_each(s, MAX);
        let readings: Vec<_> = series.iter().map(|(_, r)| r.clone()).collect();
        let ack = block_on(s.emit(&readings)).unwrap();
        // Suspect as a future reading is, and still one a window can credit.
        let read = |(id, _): &(SeriesId, Reading)| {
            (
                s.reader().at(*id, MAX, View::Current).unwrap(),
                count(s, *id, Timestamp(MAX.0 - 10 * MINUTE), MAX),
                s.series(*id).unwrap().latest_t,
            )
        };
        (ack, series.iter().map(read).collect::<Vec<_>>())
    });
    for (row, count, latest) in &got.1 {
        let row = row.as_ref().unwrap();
        assert_eq!(row.t, MAX);
        assert!(row.flags.future && !row.flags.late);
        // A half-open range never holds the last instant.
        assert_eq!((*count, *latest), (0, Some(MAX)));
    }
}

#[test]
fn readings_either_side_of_the_first_whole_minute_are_counted_once() {
    let first = MIN.0 / MINUTE * MINUTE;
    let times = [first - 1, first, first + MINUTE - 1, MIN.0];
    for (i, turn) in (0..times.len()).enumerate() {
        let got = both(&format!("first-minute-{i}"), |s| {
            let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
            let mut order = times;
            order.rotate_left(turn);
            for t in order {
                block_on(s.emit(&[Reading::new(id, Timestamp(t), Value::F64(1.0))])).unwrap();
            }
            (
                count(s, id, MIN, Timestamp(first)),
                count(s, id, Timestamp(first), Timestamp(first + MINUTE)),
                count(s, id, MIN, Timestamp(first + MINUTE)),
                facts(s, id, MIN, Timestamp(first + MINUTE)),
            )
        });
        assert_eq!((got.0, got.1, got.2, got.3.len()), (2, 2, 4, 4));
    }
}

#[test]
fn a_staleness_limit_past_146_years_judges_late_alike() {
    let limit = 4_730_000_000_000_000_000_i64;
    let edge = i128::from(start().0) - 2 * i128::from(limit);
    let edge = i64::try_from(edge).unwrap();
    // Between the true limit and one held at `i64::MAX`.
    assert!(edge < start().0 - i64::MAX);
    let got = both("late-146", |s| {
        let spec = plain("p/g/a").staleness(ns(limit as u64));
        let id = block_on(s.define_series(spec.lateness_bound(ns(LONGEST)))).unwrap();
        block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
        for t in [edge, edge - 1] {
            block_on(s.emit(&[Reading::new(id, Timestamp(t), Value::F64(1.0))])).unwrap();
        }
        let read = facts(s, id, MIN, at(1));
        read.iter()
            .map(|f| (f.t.0, f.flags.late))
            .collect::<Vec<_>>()
    });
    assert_eq!(got, [(edge - 1, true), (edge, false), (start().0, false)]);
}

#[test]
fn a_calendar_window_outside_the_time_range_is_refused() {
    let period = |y, m, d| CalendarWindow::Period(CalendarPeriod::Day(LocalDate::new(y, m, d)));
    let month = |year, month| CalendarWindow::Period(CalendarPeriod::Month { year, month });
    let outside = [
        month(5000, 1),
        month(9999, 12),
        month(-9999, 1),
        month(i16::MAX, 1),
        month(1677, 9),
        month(2262, 4),
        period(9999, 12, 31),
        period(-9999, 1, 1),
        period(1677, 9, 21),
        period(2262, 4, 12),
        CalendarWindow::Day(100_000),
        CalendarWindow::Day(i32::MIN),
        CalendarWindow::Day(i32::MAX),
        CalendarWindow::Month(i32::MIN),
        CalendarWindow::Month(i32::MAX),
    ];
    both("calendar-outside", |s| {
        let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
        for w in outside {
            let got = s.reader().window(id, Window::calendar(w), Aggregate::Avg);
            assert!(
                matches!(got, Err(QueryError::Invalid { .. })),
                "{w:?}: {got:?}"
            );
        }
        // The reason says which instant is outside.
        let got = s
            .reader()
            .window(id, Window::calendar(month(5000, 1)), Aggregate::Avg);
        let reason = got.unwrap_err().to_string();
        assert!(reason.contains("5000-01-01"), "{reason}");
        for w in [
            month(1677, 10),
            month(2262, 3),
            period(1677, 9, 22),
            period(2262, 4, 11),
        ] {
            let got = s.reader().window(id, Window::calendar(w), Aggregate::Avg);
            assert_eq!(
                got.map(|r| r.count).map_err(|e| e.to_string()),
                Ok(0),
                "{w:?}"
            );
        }
    });
}

/// Q-13444; `Window::between` takes offsets already checked.
#[test]
#[should_panic(expected = "width within range")]
fn a_rolling_window_past_292_years_panics() {
    let _ = Window::rolling(ns(LONGEST + 1));
}

#[test]
fn a_rolling_window_of_292_years_is_built() {
    let start = Span(-i64::MAX);
    let end = Span::ZERO;
    assert_eq!(
        Window::rolling(ns(LONGEST)),
        Window::Relative { start, end }
    );
}

#[test]
fn a_step_past_292_years_is_an_invalid_query() {
    both("step-long", |s| {
        let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
        for d in [Duration::ZERO, ns(LONGEST + 1), Duration::MAX] {
            let got = s.reader().buckets(id, at(0)..at(1), Resolution::Step(d));
            assert!(
                matches!(got, Err(QueryError::Invalid { .. })),
                "{d:?}: {got:?}"
            );
        }
        let got = s
            .reader()
            .buckets(id, at(0)..at(1), Resolution::Step(ns(LONGEST)));
        assert!(got.is_ok(), "{got:?}");
    });
}

#[test]
fn a_million_buckets_are_the_most_a_step_may_ask_for() {
    both("step-million", |s| {
        let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
        let step = Resolution::Step(ns(1));
        let got = s
            .reader()
            .buckets(id, at(0)..Timestamp(at(0).0 + 1_000_001), step);
        assert!(matches!(got, Err(QueryError::Invalid { .. })), "{got:?}");
    });
}

#[test]
fn each_parameter_out_of_range_is_named() {
    type Set = fn(Duration) -> ParameterChange;
    let fields: [(&str, Set, u64); 3] = [
        (
            "expected_interval",
            |d| ParameterChange::default().expected_interval(d),
            THIRD,
        ),
        (
            "lateness_bound",
            |d| ParameterChange::default().lateness_bound(d),
            LONGEST,
        ),
        (
            "retention",
            |d| ParameterChange::default().retention(RetentionClass::Diagnostic { period: d }),
            LONGEST,
        ),
    ];
    for (field, set, longest) in fields {
        both(&format!("change-{field}"), |s| {
            let id = block_on(s.define_series(plain("p/g/a"))).unwrap();
            for d in [Duration::ZERO, ns(longest + 1), Duration::MAX] {
                let before = s.series(id).unwrap();
                match block_on(s.set_parameters(id, MIN, set(d))) {
                    Err(DefineError::Invalid { field: f, .. }) => assert_eq!(f, field, "{d:?}"),
                    other => panic!("{field} {d:?}: {other:?}"),
                }
                assert_eq!(s.series(id).unwrap(), before);
            }
            for d in [ns(1), ns(longest)] {
                block_on(s.set_parameters(id, MIN, set(d))).unwrap();
                let spec = s.series(id).unwrap().spec;
                let shown = match (field, spec.retention) {
                    ("expected_interval", _) => spec.expected_interval,
                    ("lateness_bound", _) => spec.lateness_bound,
                    (_, RetentionClass::Diagnostic { period }) => Some(period),
                    _ => None,
                };
                assert_eq!(shown, Some(d), "{field}");
            }
        });
    }
}
