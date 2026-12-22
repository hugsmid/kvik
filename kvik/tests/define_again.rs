//! Defining a series again compares only the fields given (spec §2.1, Q-13269), on both backends.

mod common;

use std::time::Duration;

use common::{BACKENDS, at, block_on, config_on, store_on};
use kvik::{
    Backend, CounterRules, DefineError, Kind, ParameterChange, Reading, RetentionClass, SeriesId,
    SeriesSpec, Store, Timestamp, Value, ValueType,
};

const MINUTE: Duration = Duration::from_secs(60);

fn gauge() -> SeriesSpec {
    let value = ValueType::F64;
    SeriesSpec::new("plant/line-1/power", Kind::Gauge { value }, "W")
}

fn counter() -> SeriesSpec {
    let value = ValueType::F64;
    SeriesSpec::new("plant/line-1/energy", Kind::Counter { value }, "Wh")
}

fn define(s: &Store, spec: SeriesSpec) -> Result<SeriesId, DefineError> {
    block_on(s.define_series(spec))
}

/// Defines `first`, then `again` in the same session and in the next, which must both name the same series.
fn same_series(b: Backend, test: &str, first: SeriesSpec, again: SeriesSpec) {
    let (s, clock) = store_on(b, test);
    let id = define(&s, first).unwrap();
    assert_eq!(define(&s, again.clone()).unwrap(), id, "{b:?}");
    block_on(s.shutdown()).unwrap();
    let s = block_on(Store::open(config_on(b, test, &clock))).unwrap();
    assert_eq!(define(&s, again).unwrap(), id, "{b:?} after a restart");
}

#[test]
fn an_unset_lateness_bound_is_not_compared_after_the_default_changes() {
    for b in BACKENDS {
        let test = "unset-lateness";
        // A limit that leaves the readings below in order: only the lateness bound judges them.
        let spec = gauge().staleness(MINUTE * 60);
        let (s, clock) = store_on(b, test);
        let id = define(&s, spec.clone()).unwrap();
        block_on(s.shutdown()).unwrap();
        let mut c = config_on(b, test, &clock);
        c.limits.default_lateness_bound = MINUTE * 10;
        let s = block_on(Store::open(c)).unwrap();
        assert_eq!(define(&s, spec).unwrap(), id, "{b:?}");
        assert_eq!(s.series(id).unwrap().spec.lateness_bound, Some(MINUTE * 5));
        let other = define(&s, gauge().name("a/b/c")).unwrap();
        let bound = s.series(other).unwrap().spec.lateness_bound;
        assert_eq!(bound, Some(MINUTE * 10), "a new series takes it: {b:?}");
        // Seven minutes late: late under the bound stored, in time under the new default.
        clock.advance(MINUTE * 7);
        block_on(s.emit(&[Reading::new(id, at(0), Value::F64(1.0))])).unwrap();
        let facts = facts(&s, id);
        assert_eq!(facts, [(at(0), true)], "{b:?}");
    }
}

fn facts(s: &Store, id: SeriesId) -> Vec<(kvik::Timestamp, bool)> {
    s.reader()
        .facts(id, at(-86_400)..at(86_400), kvik::View::Current)
        .unwrap()
        .map(|f| f.unwrap())
        .map(|f| (f.t, f.flags.late))
        .collect()
}

#[test]
fn an_unset_expected_interval_is_not_compared() {
    for b in BACKENDS {
        let first = gauge().expected_interval(Duration::from_secs(5));
        same_series(b, "unset-interval", first, gauge());
    }
}

#[test]
fn an_unset_staleness_is_not_compared() {
    for b in BACKENDS {
        same_series(b, "unset-staleness", gauge().staleness(MINUTE), gauge());
    }
}

#[test]
fn unset_counter_rules_are_not_compared() {
    for b in BACKENDS {
        let first = counter().counter(CounterRules::new(None, 0.2));
        same_series(b, "unset-counter", first, counter());
    }
}

#[test]
fn a_given_field_that_differs_is_named() {
    let rules = CounterRules::new(None, 0.3);
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "given-differs");
        define(&s, gauge()).unwrap();
        define(&s, counter()).unwrap();
        for (spec, want) in [
            (gauge().expected_interval(MINUTE * 2), "expected_interval"),
            (gauge().staleness(MINUTE), "staleness"),
            // The limit derived is not the limit set (spec §2.1).
            (gauge().staleness(MINUTE * 3), "staleness"),
            (counter().counter(rules), "definition"),
            (gauge().lateness_bound(MINUTE), "definition"),
        ] {
            match define(&s, spec.clone()) {
                Err(DefineError::Conflict { field }) => assert_eq!(field, want, "{b:?} {spec:?}"),
                other => panic!("{b:?} {spec:?}: {other:?}"),
            }
        }
    }
}

#[test]
fn a_given_default_equals_an_unset_one() {
    for b in BACKENDS {
        let again = gauge().expected_interval(MINUTE).lateness_bound(MINUTE * 5);
        same_series(b, "given-default", gauge(), again);
        let again = counter().counter(CounterRules::default());
        same_series(b, "given-default-rules", counter(), again);
    }
}

/// Q-13272.
#[test]
fn a_definition_with_the_old_retention_class_is_refused_after_a_change_of_it() {
    let class = RetentionClass::Diagnostic {
        period: MINUTE * 60,
    };
    for b in BACKENDS {
        let test = "retention-changed";
        let (s, clock) = store_on(b, test);
        let id = define(&s, gauge()).unwrap();
        let change = ParameterChange::default().retention(class);
        block_on(s.set_parameters(id, Timestamp::MIN, change)).unwrap();
        let check = |s: &Store, when: &str| {
            let old = define(s, gauge());
            assert!(
                matches!(
                    old,
                    Err(DefineError::Conflict {
                        field: "definition"
                    })
                ),
                "{b:?} {when}: {old:?}"
            );
            let new = define(s, gauge().retention(class));
            assert_eq!(new.unwrap(), id, "{b:?} {when}");
        };
        check(&s, "in the same run");
        block_on(s.shutdown()).unwrap();
        let s = block_on(Store::open(config_on(b, test, &clock))).unwrap();
        check(&s, "after a restart");
    }
}
