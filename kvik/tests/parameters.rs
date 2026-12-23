//! `Store::set_parameters` for the lateness bound and the expected interval (spec §2.1), on both backends.

mod common;

use std::time::Duration;

use common::{BACKENDS, at, block_on, config_on, store_on};
use kvik::env::ManualClock;
use kvik::{
    Aggregate, Backend, Condition, ConditionState, CounterRules, DefineError, DeliveryKind, Funnel,
    Kind, ParameterChange, Reading, RetentionClass, Select, SeriesId, SeriesSpec, Start, Store,
    Timestamp, Value, ValueType, View, Window,
};

const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);

fn gauge() -> SeriesSpec {
    let value = ValueType::F64;
    SeriesSpec::new("plant/line-1/power", Kind::Gauge { value }, "W")
}

/// A gauge whose readings below only the lateness bound (5 minutes) can judge late.
fn bounded() -> SeriesSpec {
    gauge().staleness(MINUTE * 600)
}

fn define(s: &Store, spec: SeriesSpec) -> SeriesId {
    block_on(s.define_series(spec)).unwrap()
}

fn change(s: &Store, id: SeriesId, from: Timestamp, c: ParameterChange) -> Result<(), DefineError> {
    block_on(s.set_parameters(id, from, c))
}

fn bound(d: Duration) -> ParameterChange {
    ParameterChange::default().lateness_bound(d)
}

fn interval(d: Duration) -> ParameterChange {
    ParameterChange::default().expected_interval(d)
}

fn emit(s: &Store, id: SeriesId, secs: &[i64]) {
    let rs: Vec<Reading> = secs
        .iter()
        .map(|t| Reading::new(id, at(*t), Value::F64(1.0)))
        .collect();
    block_on(s.emit(&rs)).unwrap();
}

fn late(s: &Store, id: SeriesId) -> Vec<bool> {
    s.reader()
        .facts(id, at(-86_400)..at(86_400), View::Current)
        .unwrap()
        .map(|f| f.unwrap().flags.late)
        .collect()
}

fn reopen(b: Backend, test: &str, clock: &ManualClock, s: Store) -> Store {
    block_on(s.shutdown()).unwrap();
    block_on(Store::open(config_on(b, test, clock))).unwrap()
}

#[test]
fn a_lateness_bound_applies_to_readings_from_its_effective_time() {
    for b in BACKENDS {
        let (s, clock) = store_on(b, "bound-from");
        let id = define(&s, bounded());
        change(&s, id, at(60), bound(MINUTE)).unwrap();
        clock.advance(MINUTE * 4);
        emit(&s, id, &[0, 59, 60, 100, 200]);
        assert_eq!(late(&s, id), [false, false, true, true, false], "{b:?}");
        assert_eq!(s.series(id).unwrap().spec.lateness_bound, Some(MINUTE));
    }
}

#[test]
fn a_later_bound_replaces_those_from_its_time_on() {
    for b in BACKENDS {
        let test = "bound-replaced";
        let (s, clock) = store_on(b, test);
        let id = define(&s, bounded());
        change(&s, id, at(20), bound(SECOND)).unwrap();
        change(&s, id, at(60), bound(SECOND)).unwrap();
        change(&s, id, at(40), bound(MINUTE * 3)).unwrap();
        let s = reopen(b, test, &clock, s);
        clock.advance(MINUTE * 4);
        // 1 s from 20 s on, 3 minutes from 40 s on, whatever was set for 60 s before.
        emit(&s, id, &[0, 20, 39, 40, 59, 60, 61]);
        assert_eq!(
            late(&s, id),
            [false, true, true, true, true, false, false],
            "{b:?}"
        );
        let shown = s.series(id).unwrap().spec.lateness_bound;
        assert_eq!(shown, Some(MINUTE * 3));
    }
}

#[test]
fn an_expected_interval_moves_a_staleness_limit_that_was_not_set() {
    for b in BACKENDS {
        let test = "interval-moves";
        let (s, clock) = store_on(b, test);
        let id = define(&s, gauge());
        clock.advance(MINUTE * 60);
        emit(&s, id, &[0]);
        let covered = |s: &Store| {
            let w = Window::absolute(at(0)..at(3_600));
            s.reader().window(id, w, Aggregate::Avg).unwrap().coverage
        };
        assert_eq!(covered(&s), MINUTE * 3, "{b:?}");
        change(&s, id, Timestamp::MIN, interval(MINUTE * 10)).unwrap();
        let i = s.series(id).unwrap();
        assert_eq!(i.staleness, Some(MINUTE * 30), "{b:?}");
        assert_eq!(i.spec.expected_interval, Some(MINUTE * 10));
        assert_eq!(i.spec.staleness, None, "still not set");
        assert_eq!(covered(&s), MINUTE * 30, "past readings hold longer: {b:?}");
        let s = reopen(b, test, &clock, s);
        assert_eq!(covered(&s), MINUTE * 30, "{b:?} after a restart");
    }
}

#[test]
fn an_expected_interval_keeps_a_staleness_limit_that_was_set() {
    for b in BACKENDS {
        let test = "interval-keeps";
        let (s, clock) = store_on(b, test);
        let id = define(&s, gauge().staleness(MINUTE * 7));
        // Nothing dated depends on the interval, so any time is taken (Q-13266).
        change(&s, id, at(60), interval(MINUTE * 10)).unwrap();
        let s = reopen(b, test, &clock, s);
        let i = s.series(id).unwrap();
        assert_eq!(i.staleness, Some(MINUTE * 7), "{b:?}");
        assert_eq!(i.spec.staleness, Some(MINUTE * 7));
        assert_eq!(i.spec.expected_interval, Some(MINUTE * 10));
    }
}

/// `c` is refused with `want` and changes nothing, the valid bound and retention class beside it included.
fn refused(
    b: Backend,
    s: &Store,
    id: SeriesId,
    c: ParameterChange,
    want: fn(&DefineError) -> bool,
) {
    let before = s.series(id).unwrap();
    let with = c
        .clone()
        .retention(RetentionClass::Diagnostic { period: MINUTE });
    for c in [c, with] {
        let e = change(s, id, at(0), c.clone()).unwrap_err();
        assert!(want(&e), "{b:?} {c:?}: {e:?}");
        assert_eq!(s.series(id).unwrap(), before, "{b:?} {c:?}");
    }
}

fn unsupported(e: &DefineError) -> bool {
    matches!(e, DefineError::NotSupportedYet { .. })
}

fn invalid(e: &DefineError) -> bool {
    matches!(e, DefineError::Invalid { .. })
}

#[test]
fn an_expected_interval_from_a_later_time_is_refused_and_writes_nothing() {
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "interval-later");
        let id = define(&s, gauge());
        let c = interval(MINUTE * 10);
        refused(b, &s, id, c.clone(), unsupported);
        refused(b, &s, id, c.lateness_bound(MINUTE), unsupported);
    }
}

#[test]
fn staleness_and_counter_changes_are_still_refused() {
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "still-refused");
        let id = define(&s, gauge());
        refused(b, &s, id, bound(MINUTE).staleness(MINUTE), unsupported);
        let rules = CounterRules::default();
        refused(b, &s, id, bound(MINUTE).counter(rules), unsupported);
    }
}

#[test]
fn zero_and_overlong_parameters_are_invalid() {
    let long = Duration::from_nanos(i64::MAX as u64) + SECOND;
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "zero-overlong");
        let id = define(&s, gauge());
        for d in [Duration::ZERO, long, Duration::MAX] {
            refused(b, &s, id, bound(d), invalid);
            refused(b, &s, id, interval(d), invalid);
        }
        // Three times it overflows.
        refused(b, &s, id, interval(long / 2), invalid);
    }
}

#[test]
fn an_empty_change_is_accepted_and_changes_nothing() {
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "empty-change");
        let id = define(&s, gauge());
        let before = s.series(id).unwrap();
        change(&s, id, at(0), ParameterChange::default()).unwrap();
        assert_eq!(s.series(id).unwrap(), before, "{b:?}");
        let unknown = change(&s, SeriesId(99), at(0), ParameterChange::default());
        assert!(matches!(unknown, Err(DefineError::UnknownSeries)), "{b:?}");
    }
}

#[test]
fn a_changed_parameter_survives_a_restart() {
    let class = RetentionClass::Diagnostic {
        period: MINUTE * 90,
    };
    let c = interval(MINUTE * 2)
        .lateness_bound(MINUTE * 9)
        .retention(class);
    for b in BACKENDS {
        let test = "survives";
        let (s, clock) = store_on(b, test);
        let id = define(&s, gauge());
        change(&s, id, Timestamp::MIN, c.clone()).unwrap();
        let shown = s.series(id).unwrap();
        assert_eq!(shown.staleness, Some(MINUTE * 6));
        assert_eq!(shown.spec.lateness_bound, Some(MINUTE * 9));
        assert_eq!(shown.spec.retention, class);
        let s = reopen(b, test, &clock, s);
        assert_eq!(s.series(id).unwrap(), shown, "{b:?}");
    }
}

#[test]
fn defining_again_compares_with_the_parameters_in_force() {
    for b in BACKENDS {
        let test = "again-in-force";
        let (s, clock) = store_on(b, test);
        let id = define(&s, gauge());
        let c = interval(MINUTE * 2).lateness_bound(MINUTE * 9);
        change(&s, id, Timestamp::MIN, c).unwrap();
        let s = reopen(b, test, &clock, s);
        assert_eq!(define(&s, gauge()), id, "{b:?}");
        let now = gauge()
            .expected_interval(MINUTE * 2)
            .lateness_bound(MINUTE * 9);
        assert_eq!(define(&s, now), id, "{b:?}");
        for (old, want) in [
            (gauge().expected_interval(MINUTE), "expected_interval"),
            (gauge().lateness_bound(MINUTE * 5), "definition"),
        ] {
            match block_on(s.define_series(old)) {
                Err(DefineError::Conflict { field }) => assert_eq!(field, want, "{b:?}"),
                other => panic!("{b:?}: {other:?}"),
            }
        }
    }
}

#[test]
fn a_running_stale_for_condition_takes_the_new_staleness_limit() {
    for b in BACKENDS {
        for (every, fires_after) in [(MINUTE * 10, MINUTE * 30), (SECOND * 5, SECOND * 15)] {
            let test = format!("stale-for-{}", every.as_secs());
            let (s, clock) = store_on(b, &test);
            let id = define(&s, gauge());
            let mut c = block_on(s.consumer("watch", Start::Now, Select::None)).unwrap();
            block_on(c.route(Funnel {
                series: Select::Ids(vec![id]),
                operator: None,
                condition: Some(Condition::stale_for(SECOND * 2)),
            }))
            .unwrap();
            emit(&s, id, &[0]);
            let mut fired = || {
                s.tick().unwrap();
                let mut n = 0;
                while let Some(d) = c.try_next().unwrap() {
                    block_on(c.confirm(d.id)).unwrap();
                    if let DeliveryKind::Trigger(t) = d.kind {
                        assert_eq!(t.state, ConditionState::True);
                        n += 1;
                    }
                }
                n
            };
            assert_eq!(fired(), 0);
            change(&s, id, Timestamp::MIN, interval(every)).unwrap();
            clock.advance(fires_after + SECOND);
            assert_eq!(fired(), 0, "{b:?}: before the new limit and 2 s");
            clock.advance(SECOND * 2);
            assert_eq!(fired(), 1, "{b:?}: after it");
        }
    }
}
