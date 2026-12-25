//! The public interface end to end, on both backends where the durable backend supports the feature; where it
//! does not yet, the test checks that it says so (`NotSupportedYet`).

mod common;

use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use common::world::World;
use common::{
    BACKENDS, Flag, at, block_on, config, config_on, poll_once, reader_on, start, store, store_on,
};
use kvik::env::ManualClock;
use kvik::{
    Ack, Aggregate, Backend, CalendarPeriod, CalendarUnit, ChangedAtKind, ChartData, Condition,
    ConditionState, Consumer, ConsumerError, DefineError, Delivery, DeliveryFlags, DeliveryId,
    DeliveryKind, EmitError, ExcessPrecision, Fact, Funnel, Health, Intent, IntervalLength, Kind,
    Live, LocalDate, LocalTime, OpenError, Operator, Outcome, ParameterChange, Position, Quality,
    QueryError, Reader, Reading, Reason, Refusal, Resolution, ResyncCause, ResyncPart,
    RetentionClass, SavedPoint, Select, SeriesId, SeriesSpec, Span, Start, StateValues, Store,
    TimeRange, Timing, TriggerCause, Value, ValueType, View, Wait, Window, ZoneName,
};

fn gauge(name: &str, expected: u64) -> SeriesSpec {
    SeriesSpec::new(
        name,
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    )
    .expected_interval(Duration::from_secs(expected))
}

fn counter(name: &str) -> SeriesSpec {
    SeriesSpec::new(
        name,
        Kind::Counter {
            value: ValueType::F64,
        },
        "Wh",
    )
    .expected_interval(Duration::from_secs(1))
}

fn num(id: SeriesId, secs: i64, v: f64) -> Reading {
    Reading::new(id, at(secs), Value::F64(v))
}

/// Whether a read is one the durable backend does not answer yet.
fn refused(ack: &Ack) -> Vec<(usize, Refusal)> {
    ack.refused().collect()
}

fn facts(
    r: &Reader,
    id: SeriesId,
    range: std::ops::Range<kvik::Timestamp>,
    view: View,
) -> Vec<Fact> {
    r.facts(id, range, view)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

/// Takes every ready delivery, confirming each.
fn drain(c: &mut Consumer) -> Vec<Delivery> {
    let mut out = Vec::new();
    while let Some(d) = c.try_next().unwrap() {
        block_on(c.confirm(d.id)).unwrap();
        out.push(d);
    }
    out
}

fn triggers(ds: &[Delivery]) -> Vec<ConditionState> {
    ds.iter()
        .filter_map(|d| match &d.kind {
            DeliveryKind::Trigger(t) => Some(t.state.clone()),
            _ => None,
        })
        .collect()
}

fn facts_of(ds: &[Delivery]) -> Vec<(Fact, DeliveryFlags)> {
    ds.iter()
        .filter_map(|d| match &d.kind {
            DeliveryKind::Fact(f) => Some((f.clone(), d.flags)),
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

/// A new consumer, which is sent no resync on either backend (Q-131).
fn new_consumer(s: &Store, name: &str) -> Consumer {
    block_on(s.consumer(name, Start::Now, Select::None)).unwrap()
}

#[test]
fn define_emit_and_read() {
    for b in BACKENDS {
        define_emit_and_read_on(b);
    }
}

fn define_emit_and_read_on(b: Backend) {
    let (s, clock) = store_on(b, "define-emit-read");
    assert_eq!(s.is_durable(), b == Backend::Durable);
    let g = block_on(s.define_series(gauge("plant/line-1/power", 1))).unwrap();
    let c = block_on(s.define_series(counter("plant/line-1/energy"))).unwrap();
    // Defining again the same way returns the same id; differently, an error
    // naming the field.
    assert_eq!(
        block_on(s.define_series(gauge("plant/line-1/power", 1))).unwrap(),
        g
    );
    assert!(matches!(
        block_on(s.define_series(gauge("plant/line-1/power", 2))),
        Err(DefineError::Conflict {
            field: "expected_interval"
        })
    ));

    let ack = block_on(s.emit(&[
        num(g, 0, 100.0),
        num(g, 5, 200.0),
        num(c, 0, 1_000.0),
        num(c, 5, 1_010.0),
        num(g, 5, 200.0),
        Reading::new(g, at(6), Value::Text("no".into())),
        Reading::new(SeriesId(99), at(6), Value::F64(1.0)),
        Reading::new(g, at(7), Value::Decimal { units: 1, scale: 1 }),
    ]))
    .unwrap();
    assert_eq!(ack.outcomes.len(), 8);
    assert_eq!(ack.recorded(), 4);
    assert_eq!(ack.duplicates_dropped(), 1);
    assert_eq!(ack.outcomes[4], Outcome::Duplicate);
    assert!(matches!(
        ack.outcomes[1],
        Outcome::Recorded {
            outranked: false,
            unchecked: false,
            rounded: false,
            out_of_range: false,
            ..
        }
    ));
    assert_eq!(
        refused(&ack),
        vec![
            (5, Refusal::WrongType),
            (6, Refusal::UnknownSeries),
            (7, Refusal::WrongType)
        ]
    );
    assert!(ack.first() < ack.last());

    clock.advance(Duration::from_secs(10));
    let r = s.reader();
    assert_eq!(facts(&r, g, at(0)..at(10), View::Current).len(), 2);
    windows_and_live(&r, g, c);
    let snap = r.snapshot().unwrap();
    assert_eq!(snap.fact_count(g).unwrap(), 2, "{b:?}");
    assert_eq!(snap.fact_count(c).unwrap(), 2, "{b:?}");
    assert!(matches!(
        snap.fact_count(SeriesId(99)),
        Err(QueryError::UnknownSeries)
    ));

    let info = s.series("plant/line-1/power").unwrap();
    assert_eq!(info.id, g);
    assert_eq!(info.latest_t, Some(at(5)));
    assert_eq!(info.staleness, Some(Duration::from_secs(3)));

    let st = s.series_stats(g).unwrap();
    assert_eq!(st.recorded, 2);
    assert_eq!(st.duplicates_dropped, 1);
    assert_eq!(st.refused[&Refusal::WrongType], 2);
    assert!(s.series_stats(SeriesId(99)).is_none());
    assert!(matches!(s.health(), Health::Ok));
    let stats = s.stats();
    if b == Backend::Model {
        assert_eq!(stats.ingest.batches, 1);
    } else {
        // Each definition is a batch of its own, synced with the mark.
        assert_eq!(stats.ingest.batches, 3);
    }
    assert!(stats.log.durable > Position::ORIGIN);
    block_on(s.shutdown()).unwrap();
}

fn windows_and_live(r: &Reader, g: SeriesId, c: SeriesId) {
    let w = r
        .window(g, Window::rolling(Duration::from_secs(10)), Aggregate::Avg)
        .unwrap();
    assert_eq!(w.number(), Some(150.0));
    assert_eq!(w.count, 2);
    // Each reading is valid for S = 3 s: 0–3 s and 5–8 s.
    assert_eq!(w.coverage, Duration::from_secs(6));
    let inc = r
        .window(c, Window::absolute(at(0)..at(10)), Aggregate::Increase)
        .unwrap();
    assert_eq!(inc.number(), Some(10.0));
    // The same window relative to now.
    let rel = r
        .window(
            c,
            Window::between(Span::from_secs(-10), Span::ZERO),
            Aggregate::Increase,
        )
        .unwrap();
    assert_eq!(rel.number(), Some(10.0));
    // An average of a counter is empty, not an error: the reference model's
    // choice; spec §6 refuses some aggregates only on interval series.
    let avg = r
        .window(c, Window::rolling(Duration::from_secs(10)), Aggregate::Avg)
        .unwrap();
    assert_eq!(avg.value, None);

    match r.live(g).unwrap() {
        Live::Value(v) => {
            assert_eq!(v.fact.number(), Some(200.0));
            assert!(v.stale, "10 s after a commit with S = 3 s");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn absent_and_non_finite_values_are_recorded_without_a_value() {
    for b in BACKENDS {
        absent_and_non_finite_values_are_recorded_without_a_value_on(b);
    }
}

fn absent_and_non_finite_values_are_recorded_without_a_value_on(b: Backend) {
    let (s, _clock) = store_on(b, "absent");
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    let ack =
        block_on(s.emit(&[Reading::new(g, at(0), Value::Absent), num(g, 1, f64::NAN)])).unwrap();
    assert_eq!(ack.recorded(), 2);
    let fs = facts(&s.reader(), g, at(0)..at(2), View::Current);
    assert!(
        fs.iter()
            .all(|f| f.value == Value::Absent && f.flags.no_value)
    );
    assert!(fs.iter().all(|f| f.quality == Quality::Bad));
}

#[test]
fn absent_keeps_its_supplied_quality_for_the_duplicate_rule() {
    for b in BACKENDS {
        absent_keeps_its_supplied_quality_for_the_duplicate_rule_on(b);
    }
}

fn absent_keeps_its_supplied_quality_for_the_duplicate_rule_on(b: Backend) {
    let (s, _clock) = store_on(b, "absent-quality");
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    let absent = |q| Reading {
        quality: q,
        ..Reading::new(g, at(0), Value::Absent)
    };
    let ack = block_on(s.emit(&[absent(Quality::Good), absent(Quality::Bad)])).unwrap();
    assert_eq!(ack.recorded(), 2, "spec §2.4: different supplied qualities");
    let ack = block_on(s.emit(&[absent(Quality::Good)])).unwrap();
    assert_eq!(ack.outcomes, vec![Outcome::Duplicate]);
    assert_eq!(s.series_stats(g).unwrap().absent_supplied, 2);
    let fs = facts(&s.reader(), g, at(0)..at(1), View::History);
    assert!(
        fs.iter()
            .all(|f| f.quality == Quality::Bad && f.flags.no_value)
    );
}

#[test]
fn try_emit_returns_a_pending_ack() {
    for b in BACKENDS {
        try_emit_returns_a_pending_ack_on(b);
    }
}

fn try_emit_returns_a_pending_ack_on(b: Backend) {
    let (s, _clock) = store_on(b, "try-emit");
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    let pending = s.try_emit(&[num(g, 0, 1.0), num(g, 0, 1.0)]).unwrap();
    let ack = block_on(pending).unwrap();
    assert_eq!(ack.recorded(), 1);
    assert_eq!(ack.duplicates_dropped(), 1);
    // Dropping a Pending cancels nothing.
    drop(s.try_emit(&[num(g, 1, 2.0)]).unwrap());
    assert_eq!(s.series_stats(g).unwrap().recorded, 2);
}

#[test]
fn views_revise_and_retire() {
    for b in BACKENDS {
        views_revise_and_retire_on(b);
    }
}

fn views_revise_and_retire_on(b: Backend) {
    let (s, clock) = store_on(b, "views");
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    let first = block_on(s.emit(&[num(g, 0, 1.0)])).unwrap().last().unwrap();
    block_on(s.emit(&[num(g, 0, 2.0)])).unwrap();
    // A replay of the first value is a duplicate; with revise it is recorded.
    assert_eq!(block_on(s.emit(&[num(g, 0, 1.0)])).unwrap().recorded(), 0);
    let revised = block_on(s.emit_with(&[num(g, 0, 1.0)], Intent::Revise)).unwrap();
    assert_eq!(revised.recorded(), 1);
    clock.advance(Duration::from_secs(1));
    let r = s.reader();
    let range = at(0)..at(1);
    let cur = facts(&r, g, range.clone(), View::Current);
    assert_eq!(cur.len(), 1);
    assert_eq!(cur[0].number(), Some(1.0));
    assert!(cur[0].flags.revise);
    let hist = facts(&r, g, range.clone(), View::History);
    let values: Vec<_> = hist.iter().map(|f| f.number().unwrap()).collect();
    assert_eq!(values, vec![1.0, 2.0, 1.0]);
    let then = facts(&r, g, range.clone(), View::AsOf(first));
    assert_eq!(then[0].number(), Some(1.0));
    assert_eq!(then[0].position, first);
    let before = facts(
        &r,
        g,
        range,
        View::AsOfTime("2000-01-01T00:00:00Z".parse().unwrap()),
    );
    assert!(before.is_empty());

    block_on(s.retire(g, at(10))).unwrap();
    let ack = block_on(s.emit(&[num(g, 9, 1.0), num(g, 10, 1.0)])).unwrap();
    assert_eq!(ack.recorded(), 1);
    assert_eq!(refused(&ack), vec![(1, Refusal::Retired)]);
    assert!(s.series(g).unwrap().retired_at.is_some());
    assert!(matches!(s.series("a/b/c"), Err(QueryError::UnknownSeries)));
}

#[test]
fn a_name_given_again_becomes_the_display_name() {
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "alias-again");
        let g = block_on(s.define_series(gauge("a/b/first", 1))).unwrap();
        block_on(s.alias(g, "a/b/second")).unwrap();
        assert_eq!(s.series(g).unwrap().name, "a/b/second");
        // A name the series already carries, given again: a rename back.
        block_on(s.alias(g, "a/b/first")).unwrap();
        let info = s.series(g).unwrap();
        assert_eq!(info.name, "a/b/first", "{b:?}");
        assert_eq!(
            info.names,
            vec!["a/b/first", "a/b/second", "a/b/first"],
            "{b:?}"
        );
        // A name another live series carries is refused.
        let h = block_on(s.define_series(gauge("a/b/other", 1))).unwrap();
        assert!(matches!(
            block_on(s.alias(h, "a/b/second")),
            Err(DefineError::NameInUse)
        ));
    }
}

#[test]
fn the_fact_at_a_time() {
    for b in BACKENDS {
        the_fact_at_a_time_on(b);
    }
}

fn the_fact_at_a_time_on(b: Backend) {
    let (s, clock) = store_on(b, "at");
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    let first = block_on(s.emit(&[num(g, 0, 1.0), num(g, 10, 2.0)]))
        .unwrap()
        .last()
        .unwrap();
    block_on(s.emit(&[num(g, 10, 3.0), num(g, 20, 9.0).with_quality(Quality::Bad)])).unwrap();
    clock.advance(Duration::from_secs(30));
    let r = s.reader();
    assert!(r.at(g, at(-1), View::Current).unwrap().is_none());
    assert_eq!(
        r.at(g, at(5), View::Current).unwrap().unwrap().number(),
        Some(1.0)
    );
    // Ignoring the staleness limit (S = 3 s); a bad fact is not creditable.
    let f = r.at(g, at(25), View::Current).unwrap().unwrap();
    assert_eq!((f.t, f.number()), (at(10), Some(3.0)));
    assert_eq!(
        r.at(g, at(25), View::AsOf(first))
            .unwrap()
            .unwrap()
            .number(),
        Some(2.0)
    );
    assert!(matches!(
        r.at(SeriesId(77), at(0), View::Current),
        Err(QueryError::UnknownSeries)
    ));
}

#[test]
fn forecast_series_carry_values_into_windows() {
    for b in BACKENDS {
        forecast_series_carry_values_into_windows_on(b);
    }
}

fn forecast_series_carry_values_into_windows_on(b: Backend) {
    let (s, _clock) = store_on(b, "forecast");
    let f = block_on(
        s.define_series(
            gauge("grid/area/price-forecast", 3_600)
                .timing(Timing::Forecast)
                .versioned(ChangedAtKind::Time),
        ),
    )
    .unwrap();
    // Issued now, about the next two hours; then re-issued for the first.
    let issue1 = start().as_nanos() as u64;
    let first = block_on(s.emit(&[
        num(f, 3_600, 10.0).changed_at(issue1),
        num(f, 7_200, 20.0).changed_at(issue1),
    ]))
    .unwrap()
    .last()
    .unwrap();
    block_on(s.emit(&[num(f, 3_600, 12.0).changed_at(issue1 + 1)])).unwrap();
    let r = s.reader();
    // A forecast series has no live state.
    assert!(matches!(r.live(f).unwrap(), Live::None));
    // The fact at a time: the version the view selects, with changed_at.
    let now = r.at(f, at(5_000), View::Current).unwrap().unwrap();
    assert_eq!(
        (now.number(), now.changed_at),
        (Some(12.0), Some(issue1 + 1))
    );
    let then = r.at(f, at(5_000), View::AsOf(first)).unwrap().unwrap();
    assert_eq!((then.number(), then.changed_at), (Some(10.0), Some(issue1)));
    // Buckets of 15 minutes from 01:00 to 02:00 after now: only the first
    // holds a reading; the others carry its value in. Min and max are over
    // readings only; the mean comes from the carried-in value.
    match r
        .buckets(
            f,
            at(3_600)..at(7_200),
            Resolution::Step(Duration::from_secs(900)),
        )
        .unwrap()
    {
        ChartData::Buckets { buckets, .. } => {
            assert_eq!(buckets.len(), 4);
            assert_eq!(buckets[0].min, Some(Value::F64(12.0)));
            assert_eq!(buckets[0].max, Some(Value::F64(12.0)));
            for b in &buckets[1..] {
                assert_eq!(b.count, 0);
                assert_eq!((&b.min, &b.max), (&None, &None));
                assert_eq!(b.mean, Some(12.0));
                assert_eq!(b.coverage, Duration::from_secs(900));
            }
        }
        other => panic!("{other:?}"),
    }
    // A window starting after the first value carries it in.
    let w = r
        .window(f, Window::absolute(at(5_400)..at(7_200)), Aggregate::Avg)
        .unwrap();
    assert_eq!(w.number(), Some(12.0));
    assert_eq!(w.count, 0);
}

#[test]
fn threshold_condition_delivers_transitions() {
    for b in BACKENDS {
        threshold_condition_delivers_transitions_on(b);
    }
}

fn threshold_condition_delivers_transitions_on(b: Backend) {
    let (s, clock) = store_on(b, "threshold");
    let g = block_on(s.define_series(gauge("plant/line-1/power", 1))).unwrap();
    let mut c = new_consumer(&s, "load-shedding");
    let f = block_on(c.route(Funnel {
        series: Select::Ids(vec![g]),
        operator: None,
        condition: Some(Condition::above(3_000.0).clear_below(2_500.0)),
    }))
    .unwrap();
    assert_eq!(c.routes().unwrap()[0].0, f);

    block_on(s.emit(&[num(g, 0, 2_000.0)])).unwrap();
    clock.advance(Duration::from_secs(1));
    block_on(s.emit(&[num(g, 1, 3_500.0)])).unwrap();
    let ds = drain(&mut c);
    assert_eq!(triggers(&ds).last(), Some(&ConditionState::True));
    let t = ds
        .iter()
        .find(|d| matches!(&d.kind, DeliveryKind::Trigger(t) if t.state == ConditionState::True))
        .unwrap();
    assert!(matches!(t.id, DeliveryId::Condition { funnel, .. } if funnel == f));
    assert!(!t.flags.replayed);

    // Between the levels: no transition; below the clear level: false.
    clock.advance(Duration::from_secs(1));
    block_on(s.emit(&[num(g, 2, 2_800.0)])).unwrap();
    assert!(triggers(&drain(&mut c)).is_empty());
    clock.advance(Duration::from_secs(1));
    block_on(s.emit(&[num(g, 3, 2_000.0)])).unwrap();
    assert_eq!(triggers(&drain(&mut c)), vec![ConditionState::False]);
}

#[test]
fn rolling_operator_and_stale_for_timer() {
    for b in BACKENDS {
        rolling_operator_and_stale_for_timer_on(b);
    }
}

fn rolling_operator_and_stale_for_timer_on(b: Backend) {
    let (s, clock) = store_on(b, "stale-for");
    let g = block_on(s.define_series(gauge("x/y/power", 1))).unwrap();
    let mut c = new_consumer(&s, "watch");
    let stale = block_on(c.route(Funnel {
        series: Select::Ids(vec![g]),
        operator: None,
        condition: Some(Condition::stale_for(Duration::from_secs(2))),
    }))
    .unwrap();
    let rolling = block_on(c.route(Funnel {
        series: Select::Ids(vec![g]),
        operator: Some(Operator::rolling(Aggregate::Avg, Duration::from_secs(10))),
        condition: Some(Condition::above(50.0)),
    }));
    rolling.unwrap();
    block_on(s.emit(&[num(g, 0, 100.0)])).unwrap();
    drain(&mut c);
    // S = 3 s; stale for 2 s more: true after 5 s without a reading, found
    // by the timer.
    clock.advance(Duration::from_secs(6));
    s.tick().unwrap();
    let ds = drain(&mut c);
    let t = ds
        .iter()
        .find_map(|d| match &d.kind {
            DeliveryKind::Trigger(t) if t.funnel == stale => Some(t.clone()),
            _ => None,
        })
        .expect("a stale-for trigger");
    assert_eq!(t.state, ConditionState::True);
    assert_eq!(t.cause, TriggerCause::Timer);
}

#[test]
fn pattern_funnel_follows_new_definitions() {
    for b in BACKENDS {
        pattern_funnel_follows_new_definitions_on(b);
    }
}

fn pattern_funnel_follows_new_definitions_on(b: Backend) {
    let (s, clock) = store_on(b, "patterns");
    let a = block_on(s.define_series(gauge("plant/a/power", 1))).unwrap();
    let other = block_on(s.define_series(gauge("plant/a/energy", 1))).unwrap();
    let mut c = new_consumer(&s, "all-power");
    block_on(c.route(Funnel::facts(Select::Names("plant/*/power".into())))).unwrap();
    let b = block_on(s.define_series(gauge("plant/b/power", 1))).unwrap();
    block_on(s.emit(&[num(a, 0, 1.0), num(other, 0, 2.0), num(b, 0, 3.0)])).unwrap();
    clock.advance(Duration::from_secs(1));
    let series: Vec<_> = facts_of(&drain(&mut c))
        .into_iter()
        .map(|(f, _)| f.series)
        .collect();
    assert_eq!(series, vec![a, b]);
}

#[test]
fn restart_replays_then_resyncs() {
    for b in BACKENDS {
        restart_replays_then_resyncs_on(b);
    }
}

fn restart_replays_then_resyncs_on(b: Backend) {
    let clock = ManualClock::new(start());
    let config = |name: &str, clock: &ManualClock| config_on(b, name, clock);
    let s = block_on(Store::open(config("restart", &clock))).unwrap();
    let g = block_on(s.define_series(gauge("plant/line-1/power", 1))).unwrap();
    let mut c = new_consumer(&s, "alarms");
    let fact_funnel = block_on(c.route(Funnel::facts(Select::Ids(vec![g])))).unwrap();
    let cond = block_on(c.route(Funnel {
        series: Select::Ids(vec![g]),
        operator: None,
        condition: Some(Condition::above(10.0)),
    }))
    .unwrap();
    for (i, v) in [5.0, 6.0, 20.0].into_iter().enumerate() {
        block_on(s.emit(&[num(g, i as i64, v)])).unwrap();
        clock.advance(Duration::from_secs(1));
    }
    // Confirm only the first fact.
    let d = c.try_next().unwrap().unwrap();
    let DeliveryKind::Fact(first) = &d.kind else {
        panic!("{d:?}")
    };
    assert_eq!(first.number(), Some(5.0));
    block_on(c.confirm(d.id)).unwrap();
    assert_eq!(s.consumer_stats("alarms").unwrap().cursor, first.position);

    // A second writer is refused while the first is open.
    assert!(matches!(
        block_on(Store::open(config("restart", &clock))),
        Err(OpenError::Locked)
    ));
    // Shutdown through a clone closes every clone.
    let other = s.clone();
    block_on(other.shutdown()).unwrap();
    // After a shutdown, `next` ends and `try_next` tells a clean close.
    assert!(block_on(c.next()).is_none());
    assert!(matches!(c.try_next(), Err(ConsumerError::Closed)));
    assert!(matches!(
        block_on(s.emit(&[num(g, 9, 1.0)])),
        Err(EmitError::Closed)
    ));
    assert!(matches!(s.health(), Health::Closed));
    drop((s, other, c));
    clock.advance(Duration::from_secs(60));
    let s = block_on(Store::open(config("restart", &clock))).unwrap();
    let mut c = block_on(s.consumer("alarms", Start::Now, Select::None)).unwrap();
    let ds = drain(&mut c);
    let replayed: Vec<_> = facts_of(&ds)
        .into_iter()
        .map(|(f, flags)| {
            assert!(flags.replayed);
            f.number().unwrap()
        })
        .collect();
    assert_eq!(replayed, vec![6.0, 20.0]);
    let parts = resyncs(&ds);
    assert_eq!(parts.len(), 1);
    let resync = &parts[0];
    assert_eq!(resync.cause, ResyncCause::Resume);
    assert_eq!((resync.part, resync.last), (1, true));
    assert_eq!(resync.forget_above, None);
    let funnels: Vec<_> = resync.funnels.iter().map(|f| f.funnel).collect();
    assert_eq!(funnels, vec![fact_funnel, cond]);
    let fs = &resync.funnels[1];
    assert_eq!(fs.series, g);
    assert_eq!(fs.condition, Some(ConditionState::True));
    // The true transition was delivered but never confirmed, so the latch
    // does not hold it: the resync is a transition, to be acted on.
    assert!(fs.transition);
    match &fs.live {
        Live::Value(v) => assert_eq!(v.fact.number(), Some(20.0)),
        other => panic!("{other:?}"),
    }
    // The data survived the restart.
    let w = s
        .reader()
        .window(g, Window::absolute(at(0)..at(3)), Aggregate::Count)
        .unwrap();
    assert_eq!(w.number(), Some(3.0));
    if b == Backend::Durable {
        // The durable cursor file, with the latches, is written at most once a second (spec §4 Consumer state):
        // a second later its timer writes what was confirmed.
        clock.advance(Duration::from_secs(1));
        s.tick().unwrap();
    }
    // Dropping the last clone acts as a crash; the store opens again.
    drop(c);
    drop(s);
    let s = block_on(Store::open(config("restart", &clock))).unwrap();
    assert_eq!(s.series(g).unwrap().latest_t, Some(at(2)));
    // Everything was confirmed, the resync included, so the latch holds
    // true: the resync after this restart is no transition.
    let mut c = block_on(s.consumer("alarms", Start::Now, Select::None)).unwrap();
    let parts = resyncs(&drain(&mut c));
    assert_eq!(parts[0].funnels[1].condition, Some(ConditionState::True));
    assert!(!parts[0].funnels[1].transition);
}

#[test]
fn a_large_resync_arrives_in_parts() {
    for b in BACKENDS {
        a_large_resync_arrives_in_parts_on(b);
    }
}

fn a_large_resync_arrives_in_parts_on(b: Backend) {
    let (s, _clock) = store_on(b, "resync-parts");
    let ids: Vec<SeriesId> = (0..300)
        .map(|i| block_on(s.define_series(gauge(&format!("site/s{i}/power"), 1))).unwrap())
        .collect();
    let c = new_consumer(&s, "wide");
    block_on(c.route(Funnel::facts(Select::Ids(ids.clone())))).unwrap();
    block_on(s.emit(&[num(ids[0], 0, 1.0)])).unwrap();
    // The consumer process restarts: replay, then a resync of 300 funnel
    // states in two parts.
    drop(c);
    let mut c = block_on(s.consumer("wide", Start::Now, Select::None)).unwrap();
    let mut parts = Vec::new();
    while let Some(d) = c.try_next().unwrap() {
        if let DeliveryKind::Resync(p) = &d.kind {
            parts.push((d.id, p.clone()));
        }
    }
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].1.funnels.len(), 256);
    assert_eq!(parts[1].1.funnels.len(), 44);
    assert_eq!((parts[0].1.last, parts[1].1.last), (false, true));
    // Nothing further until the last part is confirmed; confirming an
    // earlier part does nothing.
    block_on(s.emit(&[num(ids[1], 1, 2.0)])).unwrap();
    assert!(c.try_next().unwrap().is_none());
    block_on(c.confirm(parts[0].0)).unwrap();
    assert!(c.try_next().unwrap().is_none());
    block_on(c.confirm(parts[1].0)).unwrap();
    let after = c.try_next().unwrap().unwrap();
    assert!(matches!(&after.kind, DeliveryKind::Fact(f) if f.series == ids[1]));
}

#[test]
fn next_waits_until_an_emit() {
    for b in BACKENDS {
        next_waits_until_an_emit_on(b);
    }
}

fn next_waits_until_an_emit_on(b: Backend) {
    let (s, _clock) = store_on(b, "next-waits");
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    let mut c = new_consumer(&s, "c");
    block_on(c.route(Funnel::facts(Select::All))).unwrap();
    let woken = Arc::new(Flag::default());
    let mut next = std::pin::pin!(c.next());
    assert!(poll_once(next.as_mut(), &woken).is_pending());
    block_on(s.emit(&[num(g, 0, 1.0)])).unwrap();
    assert!(woken.take_soon(), "{b:?}");
    match poll_once(next.as_mut(), &woken) {
        Poll::Ready(Some(d)) => assert!(matches!(d.kind, DeliveryKind::Fact(_))),
        other => panic!("{other:?}"),
    }
}

#[test]
fn back_pressure_and_call_limits() {
    for b in BACKENDS {
        back_pressure_and_call_limits_on(b);
    }
}

fn back_pressure_and_call_limits_on(b: Backend) {
    let clock = ManualClock::new(start());
    let mut cfg = config_on(b, "back-pressure", &clock);
    cfg.limits.ingest_queue = 1_024;
    let s = block_on(Store::open(cfg)).unwrap();
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    let many: Vec<_> = (0..1_025).map(|i| num(g, i, 1.0)).collect();
    assert!(matches!(
        s.try_emit(&many),
        Err(EmitError::TooLarge {
            readings: 1_025,
            ..
        })
    ));
    assert!(matches!(
        block_on(s.emit(&many)),
        Err(EmitError::TooLarge { .. })
    ));
    // Host-stamped readings wait while the clock is not synchronised.
    clock.set_synchronised(false);
    let host = [num(g, 0, 1.0).host_stamped()];
    assert!(matches!(
        s.try_emit(&host),
        Err(EmitError::Busy(Wait::UnsyncedClock))
    ));
    let device = block_on(s.try_emit(&[num(g, 1, 2.0)]).unwrap()).unwrap();
    assert_eq!(device.recorded(), 1);
    let woken = Arc::new(Flag::default());
    let mut emit = std::pin::pin!(s.emit(&host));
    assert!(poll_once(emit.as_mut(), &woken).is_pending());
    if b == Backend::Durable {
        // The call waits until the clock is synchronised, then commits.
        clock.set_synchronised(true);
        assert_eq!(block_on(emit.as_mut()).unwrap().recorded(), 1);
        assert_eq!(s.stats().ingest.waits[&Wait::UnsyncedClock], 2);
        return;
    }
    // The wait is named in statistics and health while it lasts.
    assert_eq!(s.stats().ingest.waiting, Some(Wait::UnsyncedClock));
    assert!(matches!(
        s.health(),
        Health::Degraded { reasons } if reasons == vec![Reason::IngestWaiting(Wait::UnsyncedClock)]
    ));
    clock.set_synchronised(true);
    s.tick().unwrap();
    assert!(woken.take(), "{b:?}");
    match poll_once(emit.as_mut(), &woken) {
        Poll::Ready(Ok(ack)) => assert_eq!(ack.recorded(), 1),
        other => panic!("{other:?}"),
    }
    assert_eq!(s.stats().ingest.waiting, None);
    assert_eq!(s.stats().ingest.waits[&Wait::UnsyncedClock], 2);
}

#[test]
fn critical_disk_makes_ingest_wait_on_the_durable_backend() {
    let clock = ManualClock::new(start());
    let s = block_on(Store::open(config_on(
        Backend::Durable,
        "critical-disk",
        &clock,
    )))
    .unwrap();
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    block_on(s.shutdown()).unwrap();
    drop(s);
    // Opened again with the critical mark above the in-memory file system's free space (1 TiB).
    let mut cfg = config_on(Backend::Durable, "critical-disk", &clock);
    cfg.limits.disk_critical = 2 << 40;
    let s = block_on(Store::open(cfg)).unwrap();
    // The log names the wait once a call is queued and the writer has checked free space; until then a call may
    // still be queued (each a new reading, so none is a duplicate of one queued before).
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    for i in 0.. {
        match s.try_emit(&[num(g, i, 1.0)]) {
            Err(EmitError::Busy(Wait::DiskFull)) => break,
            Ok(_) => assert!(
                std::time::Instant::now() < deadline,
                "free space never checked"
            ),
            Err(e) => panic!("{e:?}"),
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(
        s.health(),
        Health::Degraded { reasons } if reasons.iter().any(|r| matches!(r, Reason::DiskCritical { .. }))
    ));
}

#[test]
fn critical_disk_makes_ingest_wait() {
    let clock = ManualClock::new(start());
    let mut cfg = config("critical-disk", &clock);
    // Above the model's fast-disk capacity, so free space is always below it.
    cfg.limits.disk_critical = 2 << 40;
    let s = block_on(Store::open(cfg)).unwrap();
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    assert!(matches!(
        s.try_emit(&[num(g, 0, 1.0)]),
        Err(EmitError::Busy(Wait::DiskFull))
    ));
    let woken = Arc::new(Flag::default());
    {
        let readings = [num(g, 0, 1.0)];
        let mut emit = std::pin::pin!(s.emit(&readings));
        assert!(poll_once(emit.as_mut(), &woken).is_pending());
        assert!(matches!(
            s.health(),
            Health::Degraded { reasons } if reasons.contains(&Reason::IngestWaiting(Wait::DiskFull))
        ));
    }
    // A dropped emit no longer waits.
    match s.health() {
        Health::Degraded { reasons } => {
            assert!(matches!(reasons.as_slice(), [Reason::DiskCritical { .. }]));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn interval_series_and_calendar_results() {
    for b in BACKENDS {
        interval_series_and_calendar_results_on(b);
    }
}

fn interval_series_and_calendar_results_on(b: Backend) {
    let (s, clock) = store_on(b, "calendar");
    let half_hour = Duration::from_secs(1_800);
    let energy = block_on(s.define_series(SeriesSpec::new(
        "site/meter/import",
        Kind::Interval {
            value: ValueType::F64,
            length: IntervalLength::Fixed {
                d: half_hour,
                phase: Duration::ZERO,
            },
        },
        "kWh",
    )))
    .unwrap();
    let g = block_on(s.define_series(gauge("site/room/temperature", 60))).unwrap();
    let ack = block_on(s.emit(&[
        num(energy, -7_200, 1.5),
        num(energy, -5_400, 2.5),
        num(energy, -6_300, 9.0),
    ]))
    .unwrap();
    assert_eq!(refused(&ack), vec![(2, Refusal::OffPhase)]);
    let temps: Vec<_> = (0..=10).map(|m| num(g, -3_600 + 60 * m, 20.0)).collect();
    block_on(s.emit(&temps)).unwrap();
    clock.advance(Duration::from_secs(1));

    let r = s.reader();
    let jan5 = LocalDate::new(2026, 1, 5);
    assert_eq!(
        r.interval(energy, at(-6_300)).unwrap(),
        (at(-7_200), at(-5_400))
    );
    let kept: Vec<_> = facts(&r, energy, at(-7_200)..at(0), View::Current)
        .iter()
        .map(|f| (f.t, f.number()))
        .collect();
    assert_eq!(kept, vec![(at(-7_200), Some(1.5)), (at(-5_400), Some(2.5))]);
    let day = r.calendar(energy, jan5, Aggregate::Sum).unwrap();
    assert_eq!(day.number(), Some(4.0));
    assert!(!day.flags.apportioned);
    let part = r
        .window(
            energy,
            Window::absolute(at(-6_300)..at(-3_600)),
            Aggregate::Sum,
        )
        .unwrap();
    assert_eq!(part.number(), Some(3.25));
    assert!(part.flags.apportioned);
    // Avg, integral, increase and time-in-state are refused on an interval
    // series (spec §6 Aggregates).
    assert!(matches!(
        r.window(energy, Window::absolute(at(-7_200)..at(0)), Aggregate::Avg),
        Err(QueryError::AggregateRefused { .. })
    ));

    let day = r.calendar(g, jan5, Aggregate::Avg).unwrap();
    assert_eq!(day.number(), Some(20.0));
    assert_eq!(day.count, 11);
    assert_eq!(day.from, "2026-01-05T00:00:00Z".parse().unwrap());
    let ny = r
        .calendar_in(
            g,
            jan5,
            &ZoneName::new("America/New_York"),
            Aggregate::Count,
        )
        .unwrap();
    assert_eq!(ny.from, "2026-01-05T05:00:00Z".parse().unwrap());
    assert_eq!(ny.number(), Some(11.0));
    let month = r
        .calendar(
            g,
            CalendarPeriod::Month {
                year: 2026,
                month: 1,
            },
            Aggregate::Count,
        )
        .unwrap();
    assert_eq!(month.from, "2026-01-01T00:00:00Z".parse().unwrap());
    assert_eq!(month.to, "2026-02-01T00:00:00Z".parse().unwrap());
    assert_eq!(month.number(), Some(11.0));
    assert!(matches!(
        r.calendar(g, LocalDate::new(2026, 2, 30), Aggregate::Count),
        Err(QueryError::Invalid { .. })
    ));

    match r
        .buckets(g, at(-3_600)..at(0), Resolution::Auto { max_points: 100 })
        .unwrap()
    {
        ChartData::Facts(f) => assert_eq!(f.len(), 11),
        other => panic!("{other:?}"),
    }
    match r
        .buckets(g, at(-3_600)..at(0), Resolution::Auto { max_points: 5 })
        .unwrap()
    {
        ChartData::Buckets { step, buckets } => {
            assert_eq!(step, Duration::from_secs(900));
            assert_eq!(buckets.len(), 4);
            assert_eq!(buckets[0].count, 11);
            assert_eq!(buckets[0].max, Some(Value::F64(20.0)));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn state_and_text_series() {
    for b in BACKENDS {
        state_and_text_series_on(b);
    }
}

fn state_and_text_series_on(b: Backend) {
    let (s, clock) = store_on(b, "states");
    let mode = block_on(s.define_series(SeriesSpec::new(
        "hvac/unit/mode",
        Kind::State {
            values: StateValues::Named(vec!["off".into(), "heat".into(), "cool".into()]),
        },
        "",
    )))
    .unwrap();
    let note =
        block_on(s.define_series(SeriesSpec::new("hvac/unit/note", Kind::Text, ""))).unwrap();
    let ack = block_on(
        s.emit(&[
            Reading::new(mode, at(0), Value::State(1)),
            Reading::new(mode, at(10), Value::State(0)),
            Reading::new(mode, at(20), Value::State(7)),
            Reading::new(note, at(0), Value::Text("filter changed".into()))
                .with_quality(Quality::Estimated),
        ]),
    )
    .unwrap();
    assert_eq!(refused(&ack), vec![(2, Refusal::StateOutOfRange)]);
    clock.advance(Duration::from_secs(30));
    let r = s.reader();
    let heat = r
        .window(
            mode,
            Window::absolute(at(0)..at(30)),
            Aggregate::TimeInState(Value::State(1)),
        )
        .unwrap();
    assert_eq!(heat.number(), Some(10.0));
    match r.live(mode).unwrap() {
        Live::Value(v) => assert_eq!(v.fact.value, Value::State(0)),
        other => panic!("{other:?}"),
    }
    let modes = facts(&r, mode, at(0)..at(30), View::Current);
    let values: Vec<_> = modes.iter().map(|f| f.value.clone()).collect();
    assert_eq!(values, vec![Value::State(1), Value::State(0)]);
    let notes = facts(&r, note, at(0)..at(1), View::Current);
    assert_eq!(notes[0].value, Value::Text("filter changed".into()));
    assert_eq!(notes[0].quality, Quality::Estimated);
}

#[test]
fn unsupported_items_say_so() {
    for b in BACKENDS {
        unsupported_items_say_so_on(b);
    }
}

fn unsupported_items_say_so_on(b: Backend) {
    let (s, _clock) = store_on(b, "unsupported");
    let decimal = SeriesSpec::new(
        "a/b/decimal",
        Kind::Gauge {
            value: ValueType::decimal(),
        },
        "",
    );
    assert!(matches!(
        block_on(s.define_series(decimal)),
        Err(DefineError::NotSupportedYet { .. })
    ));
    let gas_day = SeriesSpec::new(
        "a/b/gas",
        Kind::Interval {
            value: ValueType::F64,
            length: IntervalLength::Calendar {
                unit: CalendarUnit::Day {
                    start: LocalTime::from_hms(5, 0, 0).unwrap(),
                },
                zone: ZoneName::new("Europe/London"),
            },
        },
        "",
    );
    assert!(matches!(
        block_on(s.define_series(gas_day)),
        Err(DefineError::NotSupportedYet { .. })
    ));
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    assert!(matches!(
        block_on(s.raise_scale(g, 6)),
        Err(DefineError::NotSupportedYet { .. })
    ));
    assert!(matches!(
        block_on(s.set_excess_precision(g, ExcessPrecision::Round)),
        Err(DefineError::NotSupportedYet { .. })
    ));
    let change = ParameterChange::default().expected_interval(Duration::from_secs(5));
    assert!(matches!(
        block_on(s.set_parameters(g, at(0), change)),
        Err(DefineError::NotSupportedYet { .. })
    ));
    let retention = ParameterChange::default().retention(RetentionClass::Diagnostic {
        period: Duration::from_secs(86_400),
    });
    block_on(s.set_parameters(g, at(0), retention)).unwrap();
    assert_eq!(
        s.series(g).unwrap().spec.retention,
        RetentionClass::Diagnostic {
            period: Duration::from_secs(86_400)
        }
    );
    block_on(s.rebuild(kvik::Rebuild::Derived)).unwrap();
    // Live state, windows, chart buckets and calendar results are answered on both backends.
    let r = s.reader();
    assert!(matches!(r.live(g), Ok(Live::None)));
    let w = r
        .window(g, Window::rolling(Duration::from_secs(60)), Aggregate::Avg)
        .unwrap();
    assert_eq!((w.value, w.count), (None, 0));
    assert!(matches!(
        r.buckets(g, at(0)..at(60), Resolution::Auto { max_points: 10 }),
        Ok(ChartData::Facts(f)) if f.is_empty()
    ));
    let day = r
        .calendar(g, LocalDate::new(2026, 1, 5), Aggregate::Avg)
        .unwrap();
    assert_eq!(day.value, None);
    let c = block_on(s.consumer("ops", Start::Now, Select::None)).unwrap();
    let operator_only = Funnel {
        series: Select::Ids(vec![g]),
        operator: Some(Operator::rolling(Aggregate::Avg, Duration::from_secs(60))),
        condition: None,
    };
    assert!(matches!(
        block_on(c.route(operator_only)),
        Err(ConsumerError::NotSupportedYet { .. })
    ));
    let windowed = Funnel {
        series: Select::Ids(vec![g]),
        operator: Some(Operator::rolling(Aggregate::Avg, Duration::from_secs(60))),
        condition: Some(Condition::above(1.0)),
    };
    block_on(c.route(windowed)).unwrap();
    if b == Backend::Durable {
        assert_eq!(
            s.export_orphaned(Position::ORIGIN..=Position::ORIGIN)
                .unwrap(),
            vec![]
        );
        return;
    }
    assert!(matches!(
        s.export_orphaned(Position::ORIGIN..=Position::ORIGIN),
        Err(QueryError::NotAvailable { .. })
    ));
}

#[test]
fn opening_rules() {
    for b in BACKENDS {
        opening_rules_on(b);
    }
}

fn opening_rules_on(b: Backend) {
    let clock = ManualClock::new(start());
    assert!(matches!(
        Reader::open(reader_on(b, "never-opened", &clock)),
        Err(OpenError::NotAStore)
    ));
    assert!(matches!(
        block_on(Store::open(
            config_on(b, "not-created", &clock).create_if_missing(false)
        )),
        Err(OpenError::NotAStore)
    ));
    let mut limits = kvik::Limits::default();
    limits.ingest_queue = 10;
    let small = config_on(b, "small-queue", &clock).limits(limits);
    assert!(matches!(
        block_on(Store::open(small)),
        Err(OpenError::Config {
            key: "limits.ingest_queue",
            ..
        })
    ));
    let mut limits = kvik::Limits::default();
    limits.ingest_queue_bytes = (8 << 20) - 1;
    let small = config_on(b, "small-queue-bytes", &clock).limits(limits);
    assert!(matches!(
        block_on(Store::open(small)),
        Err(OpenError::Config {
            key: "limits.ingest_queue_bytes",
            ..
        })
    ));
    let mut log = kvik::LogConfig::default();
    log.segment_size = 1 << 20;
    let segment = config_on(b, "odd-segment", &clock)
        .log(log)
        .tiers(kvik::TierConfig::default());
    assert!(matches!(
        block_on(Store::open(segment)),
        Err(OpenError::Config {
            key: "log.segment_size",
            ..
        })
    ));
    let mut bad = config_on(b, "zones", &clock);
    bad.time_zone = "Not/AZone".into();
    assert!(matches!(
        block_on(Store::open(bad)),
        Err(OpenError::UnknownZone)
    ));
    let s = block_on(Store::open(config_on(b, "zones", &clock))).unwrap();
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    block_on(s.emit(&[num(g, 0, 1.0)])).unwrap();
    let reader =
        Reader::open(reader_on(b, "zones", &clock).lease_refresh(Duration::from_secs(600)))
            .unwrap();
    assert_eq!(reader.series(g).unwrap().name, "a/b/c");
    let state = reader.refresh().unwrap();
    assert!(state.durable > Position::ORIGIN);
    block_on(s.shutdown()).unwrap();
    // Readers are independent of the writer (`docs/api.md` Handles and life
    // cycle): they keep reading what was committed after it shuts down.
    let readable = |r: &Reader| {
        matches!(r.live(g), Ok(Live::Value(_)))
            && facts(r, g, at(0)..at(1), View::Current).len() == 1
    };
    assert!(readable(&reader));
    let mut other = config_on(b, "zones", &clock);
    other.time_zone = "Europe/Oslo".into();
    assert!(matches!(
        block_on(Store::open(other)),
        Err(OpenError::SiteZoneMismatch { .. })
    ));
    let s = block_on(Store::open(config_on(b, "zones", &clock))).unwrap();
    assert!(readable(&reader));
    assert!(matches!(s.health(), Health::Ok));
    assert!(matches!(reader.health(), Health::Ok));
    assert!(s.losses().is_empty());
    block_on(s.acknowledge_losses(&[])).unwrap();
    block_on(s.acknowledge_manifest_rebuild(1)).unwrap();
    // One writer per directory.
    assert!(matches!(
        block_on(Store::open(config_on(b, "zones", &clock))),
        Err(OpenError::Locked)
    ));
    if b == Backend::Durable {
        return;
    }
    // One handle per consumer name at a time.
    let c = block_on(s.consumer("one", Start::Now, Select::None)).unwrap();
    assert!(matches!(
        block_on(s.consumer("one", Start::Now, Select::None)),
        Err(ConsumerError::InUse(_))
    ));
    drop(c);
    block_on(s.consumer("one", Start::Now, Select::None)).unwrap();
}

#[test]
fn site_zone_change_and_clock_jumps() {
    for b in BACKENDS {
        site_zone_change_and_clock_jumps_on(b);
    }
}

fn site_zone_change_and_clock_jumps_on(b: Backend) {
    let (s, clock) = store_on(b, "site-zone");
    assert!(matches!(
        block_on(s.set_site_zone(&ZoneName::new("Not/AZone"), at(0))),
        Err(DefineError::UnknownZone)
    ));
    block_on(s.set_site_zone(&ZoneName::new("Europe/Oslo"), at(86_400))).unwrap();
    drop(s);
    // Reopened, the zone in force is the new one.
    // Reopened, the zone in force is the new one.
    assert!(matches!(
        block_on(Store::open(config_on(b, "site-zone", &clock))),
        Err(OpenError::SiteZoneMismatch { .. })
    ));
    let mut oslo = config_on(b, "site-zone", &clock);
    oslo.time_zone = "Europe/Oslo".into();
    let s = block_on(Store::open(oslo)).unwrap();
    clock.jump_wall(Span::from_secs(-30));
    let stats = s.stats();
    if b == Backend::Model {
        assert_eq!(stats.clock.jumps, 1);
        assert_eq!(stats.clock.last.unwrap().by, Span::from_secs(-30));
    }
    // The window clock never runs backwards.
    assert_eq!(s.now(), start());
}

#[test]
fn on_change_and_held_for_conditions() {
    for b in BACKENDS {
        on_change_and_held_for_conditions_on(b);
    }
}

fn on_change_and_held_for_conditions_on(b: Backend) {
    let (s, clock) = store_on(b, "on-change-held-for");
    let g = block_on(s.define_series(gauge("a/b/level", 1))).unwrap();
    let mut c = new_consumer(&s, "c");
    let change = block_on(c.route(Funnel {
        series: Select::Ids(vec![g]),
        operator: None,
        condition: Some(Condition::on_change(5.0)),
    }))
    .unwrap();
    let held = block_on(c.route(Funnel {
        series: Select::Ids(vec![g]),
        operator: None,
        condition: Some(Condition::held_for(50.0, Duration::from_secs(3))),
    }))
    .unwrap();
    let by_funnel = |ds: Vec<Delivery>, f| -> Vec<ConditionState> {
        ds.into_iter()
            .filter_map(|d| match d.kind {
                DeliveryKind::Trigger(t) if t.funnel == f => Some(t.state),
                _ => None,
            })
            .collect()
    };
    block_on(s.emit(&[num(g, 0, 60.0)])).unwrap();
    let ds = drain(&mut c);
    assert_eq!(
        by_funnel(ds.clone(), change),
        vec![ConditionState::Value(Some(60.0))]
    );
    assert!(by_funnel(ds, held).is_empty(), "not held long enough yet");
    clock.advance(Duration::from_secs(1));
    block_on(s.emit(&[num(g, 1, 62.0)])).unwrap();
    assert!(
        by_funnel(drain(&mut c), change).is_empty(),
        "inside the dead-band"
    );
    clock.advance(Duration::from_secs(3));
    s.tick().unwrap();
    assert_eq!(by_funnel(drain(&mut c), held), vec![ConditionState::True]);
}

/// A pending `next` is woken by the tick itself, as polling a delivery runs the timers too (Q-12946).
#[test]
fn tick_runs_a_due_timer_now() {
    for b in BACKENDS {
        let clock = ManualClock::new(start());
        let mut cfg = config_on(b, "tick-due", &clock);
        cfg.env.background_timers = false;
        let s = block_on(Store::open(cfg)).unwrap();
        let g = block_on(s.define_series(gauge("a/b/level", 60))).unwrap();
        let mut c = new_consumer(&s, "c");
        block_on(c.route(Funnel {
            series: Select::Ids(vec![g]),
            operator: None,
            condition: Some(Condition::held_for(50.0, Duration::from_secs(3))),
        }))
        .unwrap();
        block_on(s.emit(&[num(g, 0, 60.0)])).unwrap();
        assert!(drain(&mut c).is_empty(), "{b:?}: not held long enough yet");

        let woken = Arc::new(Flag::default());
        let mut next = Box::pin(c.next());
        assert!(poll_once(next.as_mut(), &woken).is_pending(), "{b:?}");
        clock.advance(Duration::from_secs(4));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!woken.take(), "{b:?}: nothing ran the timer yet");
        s.tick().unwrap();
        assert!(woken.take_soon(), "{b:?}: the tick ran the timer");
        match poll_once(next.as_mut(), &woken) {
            Poll::Ready(Some(Delivery {
                kind: DeliveryKind::Trigger(t),
                ..
            })) => assert_eq!(t.state, ConditionState::True, "{b:?}"),
            other => panic!("{b:?}: {other:?}"),
        }
    }
}

#[test]
fn consumer_before_any_series() {
    for b in BACKENDS {
        consumer_before_any_series_on(b);
    }
}

fn consumer_before_any_series_on(b: Backend) {
    let (s, clock) = store_on(b, "consumer-first");
    let mut c = new_consumer(&s, "early");
    block_on(c.route(Funnel::facts(Select::All))).unwrap();
    block_on(c.route(Funnel::facts(Select::Names("site/*/power".into())))).unwrap();
    assert!(c.try_next().unwrap().is_none());
    let g = block_on(s.define_series(gauge("site/a/power", 1))).unwrap();
    block_on(s.emit(&[num(g, 0, 1.0)])).unwrap();
    clock.advance(Duration::from_secs(1));
    assert_eq!(
        facts_of(&drain(&mut c)).len(),
        1,
        "one fact delivery per position, whatever the funnels"
    );
    assert!(matches!(
        block_on(s.define_series(
            gauge("site/b/power", 1).retention(RetentionClass::Diagnostic {
                period: Duration::ZERO
            })
        )),
        Err(DefineError::Invalid {
            field: "retention",
            ..
        })
    ));
    assert!(matches!(
        s.series("site/b/power"),
        Err(QueryError::UnknownSeries)
    ));
}

#[test]
fn auto_resolution_counts_from_the_aligned_floor() {
    for b in BACKENDS {
        auto_resolution_counts_from_the_aligned_floor_on(b);
    }
}

fn auto_resolution_counts_from_the_aligned_floor_on(b: Backend) {
    let (s, _clock) = store_on(b, "auto-aligned");
    let g = block_on(s.define_series(gauge("a/b/c", 60))).unwrap();
    let minutes: Vec<_> = (0..=60).map(|m| num(g, -3_600 + 60 * m, 1.0)).collect();
    block_on(s.emit(&minutes)).unwrap();
    let r = s.reader();
    // 11:00:30 to 12:00:30: quarter-hours from 11:00 would be five buckets.
    match r
        .buckets(g, at(-3_570)..at(30), Resolution::Auto { max_points: 4 })
        .unwrap()
    {
        ChartData::Buckets { step, buckets } => {
            assert!(buckets.len() <= 4, "{} buckets", buckets.len());
            assert_eq!(step, Duration::from_secs(1_800));
            assert_eq!(buckets[0].from, at(-3_570));
        }
        other => panic!("{other:?}"),
    }
    match r
        .buckets(
            g,
            TimeRange::new(at(-3_600), at(0)),
            Resolution::Step(Duration::from_secs(600)),
        )
        .unwrap()
    {
        ChartData::Buckets { step, buckets } => {
            assert_eq!(step, Duration::from_secs(600));
            assert_eq!(buckets.len(), 6);
            assert!(buckets.iter().all(|b| b.count == 10));
        }
        other => panic!("{other:?}"),
    }
}

/// A waker that reads the store when woken and when dropped: it deadlocks if
/// the store wakes or drops it under its own lock.
struct ReadingWaker(Reader, SeriesId, Arc<Flag>);

impl std::task::Wake for ReadingWaker {
    fn wake(self: Arc<Self>) {
        self.0.series(self.1).unwrap();
        std::task::Wake::wake(self.2.clone());
    }
}

impl Drop for ReadingWaker {
    fn drop(&mut self) {
        self.0.series(self.1).unwrap();
    }
}

#[test]
fn wakers_run_outside_the_store_lock() {
    for b in BACKENDS {
        wakers_run_outside_the_store_lock_on(b);
    }
}

fn wakers_run_outside_the_store_lock_on(b: Backend) {
    let (s, _clock) = store_on(b, "waker-lock");
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    let mut c = new_consumer(&s, "c");
    block_on(c.route(Funnel::facts(Select::All))).unwrap();
    let woken = Arc::new(Flag::default());
    {
        let waker = std::task::Waker::from(Arc::new(ReadingWaker(s.reader(), g, woken.clone())));
        let mut next = std::pin::pin!(c.next());
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(next.as_mut().poll(&mut cx).is_pending());
    }
    // The store now holds the only reference to the waker.
    let (tx, rx) = std::sync::mpsc::channel();
    let writer = s.clone();
    std::thread::spawn(move || {
        let r = block_on(writer.emit(&[num(g, 0, 1.0)]));
        tx.send(r.is_ok()).unwrap();
    });
    if rx.recv_timeout(Duration::from_secs(5)) != Ok(true) {
        // The store is deadlocked: dropping the handles would block too.
        std::mem::forget(c);
        std::mem::forget(s);
        panic!("the emit did not complete: a waker ran under the store lock");
    }
    assert!(woken.take_soon(), "{b:?}");
}

#[test]
fn versioned_series_and_outranked_facts() {
    for b in BACKENDS {
        versioned_series_and_outranked_facts_on(b);
    }
}

fn versioned_series_and_outranked_facts_on(b: Backend) {
    let (s, clock) = store_on(b, "versioned");
    let v =
        block_on(s.define_series(gauge("grid/area/price", 1).versioned(ChangedAtKind::Version)))
            .unwrap();
    let mut c = Some(new_consumer(&s, "prices"));
    if let Some(c) = &c {
        block_on(c.route(Funnel::facts(Select::Ids(vec![v])))).unwrap();
    }
    let ack = block_on(s.emit(&[
        num(v, 0, 1.0),
        num(v, 0, 10.0).changed_at(2),
        num(v, 0, 5.0).changed_at(1),
    ]))
    .unwrap();
    assert_eq!(refused(&ack), vec![(0, Refusal::ChangedAtMissing)]);
    assert_eq!(ack.recorded(), 2);
    assert!(matches!(
        ack.outcomes[2],
        Outcome::Recorded {
            outranked: true,
            ..
        }
    ));
    let revise = block_on(s.emit_with(&[num(v, 0, 1.0).changed_at(3)], Intent::Revise)).unwrap();
    assert_eq!(refused(&revise), vec![(0, Refusal::ReviseOnVersioned)]);
    clock.advance(Duration::from_secs(1));
    if let Some(c) = c.as_mut() {
        let fs = facts_of(&drain(c));
        assert_eq!(fs.len(), 2);
        assert!(!fs[0].1.outranked);
        assert!(
            fs[1].1.outranked,
            "a lower changed_at than the current fact"
        );
    }
    let cur = facts(&s.reader(), v, at(0)..at(1), View::Current);
    assert_eq!(cur[0].number(), Some(10.0));
    assert_eq!(cur[0].changed_at, Some(2));
    assert_eq!(s.series_stats(v).unwrap().outranked_on_arrival, 1);
}

#[test]
fn the_store_id_is_the_same_through_every_reader_and_after_a_reopen() {
    for b in BACKENDS {
        let name = "store-id";
        let (s, clock) = store_on(b, name);
        let id = s.reader().store_id();
        assert_ne!(id, [0u8; 16], "{b:?}");
        let other = Reader::open(reader_on(b, name, &clock)).unwrap();
        assert_eq!(other.store_id(), id, "{b:?}");
        drop(other);
        drop(s);
        let mut reopen = config_on(b, name, &clock);
        reopen.env.entropy = Arc::new(kvik::env::FixedEntropy::new(50));
        let again = block_on(Store::open(reopen)).unwrap();
        assert_eq!(again.reader().store_id(), id, "{b:?}");
        let mut config = config_on(b, "store-id-other", &clock);
        config.env.entropy = Arc::new(kvik::env::FixedEntropy::new(100));
        let fresh = block_on(Store::open(config)).unwrap();
        assert_eq!(fresh.reader().store_id()[0], 100, "{b:?}");
    }
}

#[test]
fn a_time_changed_at_above_i64_max_is_refused_and_a_version_is_not() {
    for b in BACKENDS {
        a_time_changed_at_above_i64_max_is_refused_and_a_version_is_not_on(b);
    }
}

fn a_time_changed_at_above_i64_max_is_refused_and_a_version_is_not_on(b: Backend) {
    let (s, _clock) = store_on(b, "changed-at-range");
    let time =
        block_on(s.define_series(gauge("grid/area/issued", 1).versioned(ChangedAtKind::Time)))
            .unwrap();
    let version =
        block_on(s.define_series(gauge("grid/area/counted", 1).versioned(ChangedAtKind::Version)))
            .unwrap();
    let max = i64::MAX as u64;
    let ack = block_on(s.emit(&[
        num(time, 0, 1.0).changed_at(max),
        num(time, 1, 1.0).changed_at(max + 1),
        num(time, 2, 1.0).changed_at(u64::MAX),
        num(version, 0, 1.0).changed_at(u64::MAX),
    ]))
    .unwrap();
    assert_eq!(
        refused(&ack),
        vec![
            (1, Refusal::ChangedAtOutOfRange),
            (2, Refusal::ChangedAtOutOfRange)
        ],
        "{b:?}"
    );
    assert_eq!(ack.recorded(), 2);
    assert_eq!(
        s.series_stats(time).unwrap().refused[&Refusal::ChangedAtOutOfRange],
        2
    );
    let revise =
        block_on(s.emit_with(&[num(time, 3, 1.0).changed_at(max + 1)], Intent::Revise)).unwrap();
    assert_eq!(refused(&revise), vec![(0, Refusal::ReviseOnVersioned)]);
    let r = s.reader();
    assert_eq!(
        facts(&r, time, at(0)..at(4), View::History)
            .iter()
            .map(|f| f.changed_at)
            .collect::<Vec<_>>(),
        vec![Some(max)]
    );
    assert_eq!(
        facts(&r, version, at(0)..at(1), View::Current)[0].changed_at,
        Some(u64::MAX)
    );
}

#[test]
fn a_reading_outranked_at_commit_stays_outranked_when_a_later_reading_of_its_call_becomes_current()
{
    for b in BACKENDS {
        a_reading_outranked_at_commit_stays_outranked_on(b);
    }
}

/// Q-705.
fn a_reading_outranked_at_commit_stays_outranked_on(b: Backend) {
    let (s, clock) = store_on(b, "outranked-in-call");
    let v =
        block_on(s.define_series(gauge("grid/area/price", 1).versioned(ChangedAtKind::Version)))
            .unwrap();
    let mut c = new_consumer(&s, "prices");
    block_on(c.route(Funnel::facts(Select::Ids(vec![v])))).unwrap();
    block_on(s.emit(&[num(v, 0, 1.0).changed_at(1)])).unwrap();
    let ack =
        block_on(s.emit(&[num(v, 0, 0.5).changed_at(0), num(v, 0, 2.0).changed_at(2)])).unwrap();
    let outranked: Vec<bool> = ack
        .outcomes
        .iter()
        .map(|o| match o {
            Outcome::Recorded { outranked, .. } => *outranked,
            o => panic!("{b:?}: {o:?}"),
        })
        .collect();
    assert_eq!(outranked, vec![true, false], "{b:?}");
    assert_eq!(s.series_stats(v).unwrap().outranked_on_arrival, 1, "{b:?}");
    clock.advance(Duration::from_secs(1));
    let flags: Vec<bool> = facts_of(&drain(&mut c))
        .iter()
        .map(|f| f.1.outranked)
        .collect();
    assert_eq!(flags, vec![false, true, false], "{b:?}");
    let cur = facts(&s.reader(), v, at(0)..at(1), View::Current);
    assert_eq!(cur[0].changed_at, Some(2), "{b:?}");
}

#[test]
fn future_and_late_facts_are_flagged_and_counted() {
    for b in BACKENDS {
        future_and_late_facts_are_flagged_and_counted_on(b);
    }
}

fn future_and_late_facts_are_flagged_and_counted_on(b: Backend) {
    let (s, _clock) = store_on(b, "future");
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    let mut c = new_consumer(&s, "c");
    block_on(c.route(Funnel::facts(Select::All))).unwrap();
    block_on(s.emit(&[num(g, 120, 1.0)])).unwrap();
    let fs = facts_of(&drain(&mut c));
    assert!(fs[0].0.flags.future);
    assert!(fs[0].1.future);
    assert_eq!(fs[0].0.quality, Quality::Suspect);
    assert_eq!(s.series_stats(g).unwrap().future, 1);
    if b == Backend::Durable {
        let fs = facts(&s.reader(), g, at(0)..at(200), View::Current);
        assert!(fs[0].flags.future);
        assert_eq!(fs[0].quality, Quality::Suspect);
        assert_eq!(fs[0].supplied_quality, Quality::Good);
    }
    // Ignored by live state until its time comes.
    assert!(matches!(s.reader().live(g).unwrap(), Live::None));
    assert_eq!(s.series_stats(g).unwrap().late, 0);
    let ack = block_on(s.emit(&[num(g, -86_400, 2.0)])).unwrap();
    assert_eq!(ack.recorded(), 1);
    let st = s.series_stats(g).unwrap();
    assert_eq!((st.future, st.late), (1, 1));
}

#[test]
fn overflow_catches_up_without_gap_or_repeat() {
    for b in BACKENDS {
        overflow_catches_up_without_gap_or_repeat_on(b);
    }
}

fn overflow_catches_up_without_gap_or_repeat_on(b: Backend) {
    let clock = ManualClock::new(start());
    let mut cfg = config_on(b, "overflow", &clock);
    cfg.limits.consumer_queue = 4;
    let s = block_on(Store::open(cfg)).unwrap();
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    let mut c = new_consumer(&s, "slow");
    block_on(c.route(Funnel::facts(Select::All))).unwrap();
    let mut positions = Vec::new();
    for i in 0..10 {
        positions.push(
            block_on(s.emit(&[num(g, i, i as f64)]))
                .unwrap()
                .last()
                .unwrap(),
        );
    }
    assert!(s.consumer_stats("slow").unwrap().catching_up);
    let fs = facts_of(&drain(&mut c));
    let got: Vec<_> = fs.iter().map(|(f, _)| f.position).collect();
    assert_eq!(got, positions);
    assert!(
        fs.iter().any(|(_, fl)| fl.replayed),
        "some came from catch-up"
    );
}

#[test]
fn a_consumer_taken_again_replays_then_resyncs() {
    for b in BACKENDS {
        a_consumer_taken_again_replays_then_resyncs_on(b);
    }
}

fn a_consumer_taken_again_replays_then_resyncs_on(b: Backend) {
    let (s, _clock) = store_on(b, "reconnect");
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    let mut c = new_consumer(&s, "c");
    block_on(c.route(Funnel::facts(Select::All))).unwrap();
    block_on(s.emit(&[num(g, 0, 1.0)])).unwrap();
    let first = c.try_next().unwrap().unwrap();
    assert!(!first.flags.replayed);
    // Not confirmed; the consumer process restarts.
    drop(c);
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let ds = drain(&mut c);
    assert!(matches!(&ds[0].kind, DeliveryKind::Fact(f) if f.number() == Some(1.0)));
    assert!(ds[0].flags.replayed);
    assert!(matches!(ds[1].kind, DeliveryKind::Resync(_)));
}

#[test]
fn alias_reroutes_patterns_and_unroute_stops_delivery() {
    for b in BACKENDS {
        alias_reroutes_patterns_and_unroute_stops_delivery_on(b);
    }
}

fn alias_reroutes_patterns_and_unroute_stops_delivery_on(b: Backend) {
    let (s, clock) = store_on(b, "alias-unroute");
    let e = block_on(s.define_series(gauge("site/a/energy", 1))).unwrap();
    let mut c = new_consumer(&s, "c");
    let f = block_on(c.route(Funnel::facts(Select::Names("site/*/power".into())))).unwrap();
    block_on(s.emit(&[num(e, 0, 1.0)])).unwrap();
    assert!(facts_of(&drain(&mut c)).is_empty());
    block_on(s.alias(e, "site/a/power")).unwrap();
    block_on(s.emit(&[num(e, 1, 2.0)])).unwrap();
    assert_eq!(facts_of(&drain(&mut c)).len(), 1);
    block_on(c.unroute(f)).unwrap();
    assert!(c.routes().unwrap().is_empty());
    clock.advance(Duration::from_secs(1));
    block_on(s.emit(&[num(e, 2, 3.0)])).unwrap();
    assert!(facts_of(&drain(&mut c)).is_empty());
}

#[test]
fn consumer_emits() {
    let (s, _clock) = store("emits");
    let g = block_on(s.define_series(gauge("a/b/c", 1))).unwrap();
    assert!(matches!(
        block_on(s.consumer("writer", Start::Now, Select::Ids(vec![g]))),
        Err(ConsumerError::NotSupportedYet { .. })
    ));
    let c = block_on(s.consumer("quiet", Start::Now, Select::None)).unwrap();
    let ack = block_on(c.try_emit(&[num(g, 0, 1.0)]).unwrap()).unwrap();
    assert_eq!(refused(&ack), vec![(0, Refusal::NotDeclared)]);
    assert_eq!(s.series_stats(g).unwrap().refused[&Refusal::NotDeclared], 1);
}

#[test]
fn reads_of_unknown_and_retired_series() {
    for b in BACKENDS {
        reads_of_unknown_and_retired_series_on(b);
    }
}

fn reads_of_unknown_and_retired_series_on(b: Backend) {
    let (s, clock) = store_on(b, "unknown-retired");
    let g = block_on(s.define_series(gauge("a/b/old", 1))).unwrap();
    block_on(s.emit(&[num(g, -10, 1.0), num(g, -5, 3.0)])).unwrap();
    block_on(s.retire(g, at(-1))).unwrap();
    clock.advance(Duration::from_secs(1));
    let r = s.reader();
    let unknown = SeriesId(99);
    assert!(matches!(r.live(unknown), Err(QueryError::UnknownSeries)));
    assert!(matches!(
        r.window(
            unknown,
            Window::rolling(Duration::from_secs(60)),
            Aggregate::Avg
        ),
        Err(QueryError::UnknownSeries)
    ));
    assert!(matches!(
        r.buckets(unknown, at(-60)..at(0), Resolution::Auto { max_points: 10 }),
        Err(QueryError::UnknownSeries)
    ));
    // A retired series keeps its facts and their results.
    let w = r
        .window(g, Window::absolute(at(-20)..at(0)), Aggregate::Count)
        .unwrap();
    assert_eq!(w.number(), Some(2.0));
    match r.live(g).unwrap() {
        Live::Value(v) => assert_eq!(v.fact.number(), Some(3.0)),
        other => panic!("{other:?}"),
    }
    match r
        .buckets(g, at(-60)..at(0), Resolution::Step(Duration::from_secs(30)))
        .unwrap()
    {
        ChartData::Buckets { buckets, .. } => {
            let counts: Vec<u64> = buckets.iter().map(|b| b.count).collect();
            assert_eq!(counts, vec![0, 2]);
        }
        other => panic!("{other:?}"),
    }
}

/// Q-13028.
#[test]
fn a_cold_path_is_refused_as_not_supported_yet() {
    for b in BACKENDS {
        let mut tiers = kvik::TierConfig::default();
        tiers.cold = Some("cold".into());
        let dir = std::env::temp_dir().join(format!("kvik-cold-path-{b:?}-{}", std::process::id()));
        let refused = kvik::StoreConfig::new(&dir, "Etc/UTC")
            .create_if_missing(true)
            .backend(b)
            .tiers(tiers.clone());
        match block_on(Store::open(refused)) {
            Err(OpenError::Config { key, reason }) => {
                assert_eq!((key, &*reason), ("tiers.cold", "not supported yet"));
            }
            other => panic!("{b:?}: {other:?}"),
        }
        assert!(!dir.exists(), "{b:?}: nothing is created");
        let cfg = config_on(b, "cold-path", &ManualClock::new(start()));
        // Accepted and not used (Q-13235).
        tiers.cold = None;
        tiers.eviction_age = Duration::ZERO;
        tiers.fill_threshold = 2.0;
        for tiers in [tiers, kvik::TierConfig::default()] {
            let s = block_on(Store::open(cfg.clone().tiers(tiers))).unwrap();
            block_on(s.shutdown()).unwrap();
        }
    }
}

#[test]
fn a_reset_ceiling_off_the_parts_per_million_grid_is_refused() {
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "reset-ceiling");
        let with = |name: &str, ceiling: f64| {
            counter(name).counter(kvik::CounterRules::new(None, ceiling))
        };
        // The log keeps whole parts per million (`format.md` A.6, Q-142).
        assert!(matches!(
            block_on(s.define_series(with("a/b/off", 0.333_333_5))),
            Err(DefineError::Invalid {
                field: "counter",
                ..
            })
        ));
        block_on(s.define_series(with("a/b/on", 0.333_333))).unwrap();
    }
}

#[test]
fn a_state_name_declared_twice_is_refused() {
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "twice");
        let spec = SeriesSpec::new(
            "a/b/switch",
            Kind::State {
                values: StateValues::Named(vec!["on".into(), "on".into()]),
            },
            "",
        );
        assert!(
            matches!(
                block_on(s.define_series(spec)),
                Err(DefineError::Invalid { .. })
            ),
            "{b:?}"
        );
    }
}

/// A store on either backend that can be stopped with a fault in between: the durable one on a [`World`], the model
/// one through [`kvik::model_fault`].
struct Rig {
    b: Backend,
    w: World,
    model: kvik::StoreConfig,
}

#[test]
fn a_model_fault_naming_an_unknown_consumer_is_refused() {
    let rig = Rig::new(Backend::Model, "fault-unknown");
    drop(rig.open());
    assert!(!kvik::model_fault(
        &rig.model.dir,
        kvik::ModelFault::LoseCursorFile("nobody".into())
    ));
}

impl Rig {
    fn new(b: Backend, name: &str) -> Rig {
        let w = World::new(name);
        let model = config_on(Backend::Model, &format!("rig/{name}"), &w.clock);
        Rig { b, w, model }
    }

    fn open(&self) -> Store {
        match self.b {
            Backend::Model => block_on(Store::open(self.model.clone())).unwrap(),
            _ => self.w.open(),
        }
    }

    fn power_loss(&mut self, s: Store, cs: Vec<Consumer>) {
        match self.b {
            Backend::Model => {
                drop(cs);
                block_on(s.shutdown()).unwrap();
                assert!(kvik::model_fault(
                    &self.model.dir,
                    kvik::ModelFault::PowerLoss
                ));
            }
            _ => self.w.crash(s, cs, true),
        }
    }

    /// The consumer's cursor file is unreadable at the next start; the store is shut down.
    fn lose_cursor(&self, name: &str) {
        match self.b {
            Backend::Model => assert!(kvik::model_fault(
                &self.model.dir,
                kvik::ModelFault::LoseCursorFile(name.into())
            )),
            _ => {
                let path = self
                    .w
                    .path_with(std::path::Path::new("cursors").join(format!("{name}.cur")))
                    .unwrap();
                self.w.fs.poke(&path, 0, &[0; 16]);
            }
        }
    }
}

fn four_facts(rig: &Rig, s: &Store, g: SeriesId, v: f64) -> Vec<Position> {
    (0..4)
        .map(|i| {
            let p = block_on(s.emit(&[num(g, i, v)])).unwrap().last().unwrap();
            rig.w.clock.advance(Duration::from_secs(1));
            p
        })
        .collect()
}

fn stamp0(position: Position) -> SavedPoint {
    SavedPoint {
        position,
        stamp: kvik::ResetStamp::default(),
    }
}

fn cursor_of(s: &Store, name: &str) -> Position {
    s.consumer_stats(name).unwrap().cursor
}

/// Q-131: a new consumer is sent no resync and starts after the position before its start: the last position for
/// `start: now`, the position before the first fact at or after T for `start: time`, and for `start: position` the
/// saved point, kept or void above the position a later reset kept.
#[test]
fn a_new_consumer_starts_after_the_position_before_its_start_with_no_resync() {
    for b in BACKENDS {
        a_new_consumer_starts_after_the_position_before_its_start_with_no_resync_on(b);
    }
}

fn a_new_consumer_starts_after_the_position_before_its_start_with_no_resync_on(b: Backend) {
    let mut rig = Rig::new(b, "start-kinds");
    let s = rig.open();
    let g = block_on(s.define_series(gauge("plant/a/power", 1))).unwrap();
    let ps = four_facts(&rig, &s, g, 1.0);
    let mut now = new_consumer(&s, "now");
    assert!(now.try_next().unwrap().is_none(), "{b:?}");
    assert!(cursor_of(&s, "now") >= ps[3], "{b:?}");
    let mut time = block_on(s.consumer("time", Start::Time(at(2)), Select::None)).unwrap();
    assert!(time.try_next().unwrap().is_none(), "{b:?}");
    assert!(
        ps[1] <= cursor_of(&s, "time") && cursor_of(&s, "time") < ps[2],
        "{b:?}"
    );
    let kept = block_on(s.consumer("kept", Start::Position(stamp0(ps[1])), Select::None)).unwrap();
    assert_eq!(cursor_of(&s, "kept"), ps[1], "{b:?}");
    let head = s.stats().log.durable;
    let above = Position {
        generation: head.generation,
        sequence: head.sequence + 5,
    };
    // Q-1401: a kept point above the last position starts there.
    let high = block_on(s.consumer("high", Start::Position(stamp0(above)), Select::None)).unwrap();
    assert_eq!(cursor_of(&s, "high"), head, "{b:?}");
    block_on(now.route(Funnel::facts(Select::Ids(vec![g])))).unwrap();
    let p = block_on(s.emit(&[num(g, 9, 9.0)])).unwrap().last().unwrap();
    let ds = drain(&mut now);
    assert!(
        matches!(&ds[..], [d] if matches!(&d.kind, DeliveryKind::Fact(f) if f.position == p)),
        "{b:?}"
    );
    let durable = s.stats().log.durable;
    let beyond = Position {
        generation: durable.generation,
        sequence: durable.sequence + 3,
    };
    rig.power_loss(s, vec![now, time, kept, high]);
    let s = rig.open();
    let mut void =
        block_on(s.consumer("void", Start::Position(stamp0(beyond)), Select::None)).unwrap();
    assert_eq!(cursor_of(&s, "void"), durable, "{b:?}");
    let d = void.try_next().unwrap().unwrap();
    let r = common::world::resync(&d).unwrap();
    assert_eq!(
        (r.cause, r.forget_above),
        (ResyncCause::ResetPoint, Some(durable)),
        "{b:?}"
    );
    assert!(r.funnels.is_empty(), "{b:?}");
    let _again =
        block_on(s.consumer("kept-again", Start::Position(stamp0(ps[1])), Select::None)).unwrap();
    assert_eq!(cursor_of(&s, "kept-again"), ps[1], "{b:?}");
    block_on(s.shutdown()).unwrap();
}

/// Q-131: a consumer whose cursor file is unreadable at the start is named in the recovery entry and, when taken, is
/// first sent a resync of cause `NoCursor` carrying each funnel's state, a transition since its latch is lost, with
/// `forget_above` the position before its start, by start kind.
#[test]
fn a_lost_cursor_file_gives_a_resync_with_funnel_states_by_start_kind() {
    for b in BACKENDS {
        a_lost_cursor_file_gives_a_resync_with_funnel_states_by_start_kind_on(b);
    }
}

fn a_lost_cursor_file_gives_a_resync_with_funnel_states_by_start_kind_on(b: Backend) {
    let rig = Rig::new(b, "lost-cursor");
    let s = rig.open();
    let g = block_on(s.define_series(gauge("plant/a/power", 1))).unwrap();
    let names = ["now", "time", "pos"];
    let mut cs: Vec<Consumer> = names.iter().map(|n| new_consumer(&s, n)).collect();
    let mut ids = Vec::new();
    for c in &cs {
        ids.push(
            block_on(c.route(Funnel {
                series: Select::Ids(vec![g]),
                operator: None,
                condition: Some(Condition::above(10.0)),
            }))
            .unwrap(),
        );
    }
    let ps = four_facts(&rig, &s, g, 20.0);
    for c in &mut cs {
        assert!(triggers(&drain(c)).contains(&ConditionState::True), "{b:?}");
    }
    block_on(s.shutdown()).unwrap();
    drop((cs, s));
    for n in names {
        rig.lose_cursor(n);
    }
    let s = rig.open();
    let starts = [
        Start::Now,
        Start::Time(at(2)),
        Start::Position(stamp0(ps[0])),
    ];
    for ((n, start), id) in names.iter().zip(starts).zip(&ids) {
        let mut c = block_on(s.consumer(n, start, Select::None)).unwrap();
        let ds = common::world::ready(&mut c);
        let d: &Delivery = &ds[0];
        let r = common::world::resync(d).unwrap();
        assert_eq!(r.cause, ResyncCause::NoCursor, "{b:?} {n}");
        assert!(r.last);
        let forget = r.forget_above.unwrap();
        match *n {
            "now" => assert!(forget >= ps[3], "{b:?}"),
            "time" => assert!(ps[1] <= forget && forget < ps[2], "{b:?} {forget:?} {ps:?}"),
            _ => assert_eq!(forget, ps[0], "{b:?}"),
        }
        let f = r.funnels.iter().find(|f| f.funnel == *id).unwrap();
        assert_eq!(f.condition, Some(ConditionState::True), "{b:?}");
        assert!(f.transition, "{b:?}: no latch to compare");
        assert_eq!(ds.len(), 1, "{b:?}: nothing before it is confirmed");
        block_on(c.confirm(d.id)).unwrap();
        assert_eq!(cursor_of(&s, n), d.position, "{b:?}");
    }
    block_on(s.shutdown()).unwrap();
}
