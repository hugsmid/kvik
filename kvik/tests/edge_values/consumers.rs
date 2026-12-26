//! Consumers, funnels, gates and waits at the edges of their values, on both backends.

use std::fmt::Debug;
use std::time::{Duration, Instant};

use kvik::{
    Aggregate, Backend, ChangedAtKind, CompactedFile, Condition, Consumer, ConsumerError,
    DeliveryId, Funnel, FunnelId, Gate, GateError, Input, IntervalLength, Kind, Level, Live,
    LiveEvent, LiveOptions, LiveSession, LostRefusal, Operator, PointCheck, Position,
    ProvisionalOptions, Query, QueryError, Reading, ResetStamp, SavedPoint, Select, SeriesId,
    SeriesSpec, SessionOptions, Start, StateValues, Store, Timestamp, Timing, Value, ValueType,
};

use crate::common::durable::{gauge, num};
use crate::common::{BACKENDS, at, block_on, config_on, forget_env, start, store_on};
use crate::deliveries::{refused, told};
use crate::{LONGEST, MAX, MIN, both, ns, plain};

pub const TEN_YEARS: Duration = kvik::MAX_GATE_DURATION;
pub const DAY: Duration = Duration::from_secs(86_400);

fn take(s: &Store, name: &str) -> Consumer {
    block_on(s.consumer(name, Start::Now, Select::None)).unwrap()
}

fn on(id: SeriesId, operator: Option<Operator>, condition: Condition) -> Funnel {
    Funnel {
        series: Select::Ids(vec![id]),
        operator,
        condition: Some(condition),
    }
}

fn routed(c: &Consumer, f: Funnel) -> Result<(), String> {
    let shown = f.clone();
    let id = block_on(c.route(f)).map_err(refused)?;
    let kept = c.routes().unwrap();
    assert!(kept.contains(&(id, shown)), "{kept:?}");
    Ok(())
}

#[test]
fn a_condition_that_is_not_finite_is_refused_alike() {
    let got = both("not-finite", |s| {
        let id = block_on(s.define_series(plain("p/g/a").staleness(ns(5)))).unwrap();
        let c = take(s, "c");
        let mut got = Vec::new();
        for x in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for condition in [
                Condition::above(x),
                Condition::above(1.0).clear_below(x),
                Condition::on_change(x),
                Condition::held_for(x, ns(1)),
            ] {
                got.push(routed(&c, on(id, None, condition)));
            }
        }
        got.push(routed(&c, on(id, None, Condition::on_change(-5e-324))));
        assert_eq!(c.routes().unwrap(), []);
        for condition in [
            Condition::above(f64::MAX).clear_below(f64::MIN),
            Condition::on_change(-0.0),
            Condition::on_change(f64::MAX),
            Condition::held_for(f64::MIN, ns(0)),
        ] {
            assert_eq!(routed(&c, on(id, None, condition)), Ok(()));
        }
        got
    });
    let texts: Vec<_> = got
        .iter()
        .map(|r| r.as_ref().unwrap_err().as_str())
        .collect();
    let above = "the clear level is above the activation level";
    let level = "the activation level is not finite";
    let clear = "the clear level is not finite";
    let band = "the dead-band is not finite";
    let held = "the level is not finite";
    assert_eq!(
        texts,
        [
            [level, clear, band, held],
            [level, above, band, held],
            [level, clear, band, held],
        ]
        .concat()
        .into_iter()
        .chain(["the dead-band is negative"])
        .collect::<Vec<_>>()
    );
}

#[test]
fn a_funnel_duration_past_292_years_is_refused_alike() {
    both("funnel-long", |s| {
        let id = block_on(s.define_series(plain("p/g/a").staleness(ns(LONGEST)))).unwrap();
        let mut c = take(s, "c");
        let over = |d| Some(Operator::rolling(Aggregate::Count, d));
        for d in [ns(LONGEST + 1), Duration::MAX] {
            let n = Err("invalid n: a time of at most 292 years".to_string());
            assert_eq!(routed(&c, on(id, None, Condition::held_for(1.0, d))), n);
            assert_eq!(routed(&c, on(id, None, Condition::stale_for(d))), n);
            assert_eq!(
                routed(&c, on(id, over(d), Condition::above(1.0))),
                Err("invalid width: a time of at most 292 years".into())
            );
        }
        assert_eq!(
            routed(&c, on(id, over(ns(0)), Condition::above(1.0))),
            Err("the window width is zero".into())
        );
        for d in [ns(0), ns(1), ns(LONGEST)] {
            assert_eq!(
                routed(&c, on(id, None, Condition::held_for(1.0, d))),
                Ok(())
            );
            assert_eq!(routed(&c, on(id, None, Condition::stale_for(d))), Ok(()));
        }
        for d in [ns(1), DAY] {
            assert_eq!(routed(&c, on(id, over(d), Condition::above(1.0))), Ok(()));
        }
        block_on(s.emit(&[num(id, 0, 2.0)])).unwrap();
        s.tick().unwrap();
        while c.try_next().unwrap().is_some() {}
    });
}

/// Q-8112: the durable backend holds a funnel's window to 400 days, the model backend to the time range.
#[test]
fn a_funnel_window_over_400_days_is_refused_by_the_durable_backend_only() {
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "edge-funnel-wide");
        let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
        let c = take(&s, "c");
        for d in [DAY + ns(1), 400 * DAY] {
            let wide = Operator::rolling(Aggregate::Count, d);
            let got = routed(&c, on(id, Some(wide), Condition::above(1.0)));
            assert_eq!(got, Ok(()), "{d:?}");
        }
        for d in [400 * DAY + ns(1), ns(LONGEST)] {
            let wide = Operator::rolling(Aggregate::Count, d);
            let got = routed(&c, on(id, Some(wide), Condition::above(1.0)));
            match b {
                Backend::Durable => assert_eq!(got, Err("not supported yet".into())),
                _ => assert_eq!(got, Ok(())),
            }
        }
        block_on(s.emit(&[num(id, 0, 2.0)])).unwrap();
        s.tick().unwrap();
    }
    forget_env("edge-funnel-wide");
}

fn watched(c: &Consumer, name: &str, g: Gate) -> Result<(), String> {
    let shown = g.clone();
    let id = block_on(c.watch(name, g)).map_err(refused)?;
    assert!(
        c.gates()
            .unwrap()
            .contains(&(id, name.to_string(), shown.clone())),
        "{shown:?}"
    );
    Ok(())
}

#[test]
fn a_gate_duration_at_ten_years_is_taken_and_past_it_refused() {
    type Of = fn(SeriesId, Duration) -> Gate;
    // Whether zero is taken: a hold may be zero, a span may not.
    let fields: [(&str, Of, bool); 7] = [
        (
            "hold_up",
            |id, d| Gate::levels(Input::value(id), [Level::above(1.0).hold_up(d)]),
            true,
        ),
        (
            "hold_down",
            |id, d| Gate::levels(Input::value(id), [Level::above(1.0).hold_down(d)]),
            true,
        ),
        (
            "hold_on",
            |id, d| Gate::set(Input::value(id), [Value::F64(1.0)]).hold_on(d),
            true,
        ),
        (
            "hold_off",
            |id, d| Gate::set(Input::value(id), [Value::F64(1.0)]).hold_off(d),
            true,
        ),
        (
            "stale_after",
            |id, d| Gate::change(Input::value(id)).stale_after(d),
            false,
        ),
        (
            "width",
            |id, d| Gate::levels(Input::window(id, d, Aggregate::Count), [Level::above(1.0)]),
            false,
        ),
        (
            "cadence",
            |id, d| {
                let w = Input::window(id, Duration::from_secs(60), Aggregate::Count);
                Gate::levels(w.cadence(d), [Level::above(1.0)])
            },
            false,
        ),
    ];
    both("gate-times", |s| {
        let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
        let mut c = take(s, "c");
        let past = Err(format!("{:?}", ConsumerError::Gate(GateError::Duration)));
        for (field, of, zero) in fields {
            for d in [
                TEN_YEARS + ns(1),
                ns(LONGEST),
                ns(LONGEST + 1),
                Duration::MAX,
            ] {
                assert_eq!(watched(&c, field, of(id, d)), past, "{field} {d:?}");
            }
            if !zero {
                assert_eq!(watched(&c, field, of(id, ns(0))), past, "{field}");
            }
            let least = match field {
                "cadence" => Duration::from_secs(1),
                _ if zero => ns(0),
                _ => ns(1),
            };
            // The durable backend holds a gate's window to a day: the test below.
            let most = if field == "width" { DAY } else { TEN_YEARS };
            for (i, d) in [least, most].into_iter().enumerate() {
                let name = format!("{field}-{i}");
                assert_eq!(watched(&c, &name, of(id, d)), Ok(()), "{field} {d:?}");
            }
        }
        for (i, share) in [0, 1, 1_000, 1_001, u16::MAX].into_iter().enumerate() {
            let w = Input::window(id, Duration::from_secs(60), Aggregate::Count);
            let g = Gate::levels(w.min_coverage(share), [Level::above(1.0)]);
            let want = match share {
                0..=1_000 => Ok(()),
                _ => Err(format!("{:?}", ConsumerError::Gate(GateError::Coverage))),
            };
            assert_eq!(watched(&c, &format!("coverage-{i}"), g), want, "{share}");
        }
        for i in 0..3 {
            block_on(s.emit(&[num(id, i, 2.0)])).unwrap();
            s.tick().unwrap();
        }
        while c.try_next().unwrap().is_some() {}
    });
}

/// Q-12930.
#[test]
fn a_gate_window_over_a_day_is_refused_by_the_durable_backend_only() {
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "edge-gate-wide");
        let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
        let c = take(&s, "c");
        for d in [DAY + ns(1), TEN_YEARS] {
            let w = Input::window(id, d, Aggregate::Count);
            let g = Gate::levels(w, [Level::above(1.0)]);
            let got = watched(&c, &format!("g{}", d.as_nanos()), g);
            match b {
                Backend::Durable => assert_eq!(got, Err("not supported yet".into())),
                _ => assert_eq!(got, Ok(())),
            }
        }
    }
    forget_env("edge-gate-wide");
}

/// Q-8153.
#[test]
fn a_gate_cadence_below_a_second_is_refused_by_the_durable_backend_only() {
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "edge-cadence");
        let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
        let c = take(&s, "c");
        for d in [ns(1), Duration::from_secs(1) - ns(1)] {
            let w = Input::window(id, Duration::from_secs(60), Aggregate::Count);
            let g = Gate::levels(w.cadence(d), [Level::above(1.0)]);
            let got = watched(&c, &format!("g{}", d.as_nanos()), g);
            match b {
                Backend::Durable => assert_eq!(got, Err("not supported yet".into())),
                _ => assert_eq!(got, Ok(())),
            }
        }
    }
    forget_env("edge-cadence");
}

/// The kinds and places of the deliveries ready, confirmed as they come.
fn drained(c: &mut Consumer) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(d) = c.try_next().unwrap() {
        out.push(told(&d));
        block_on(c.confirm(d.id)).unwrap();
    }
    out
}

#[test]
fn gates_and_conditions_run_over_readings_at_both_ends_of_time() {
    for (i, order) in [[MIN, at(0), MAX], [MAX, MIN, at(0)], [at(0), MAX, MIN]]
        .into_iter()
        .enumerate()
    {
        let got = BACKENDS.map(|b| {
            let name = format!("edge-ends-{i}");
            let (s, clock) = store_on(b, &name);
            forget_env(&name);
            let spec = plain("p/g/a").staleness(Duration::from_secs(60));
            let id = block_on(s.define_series(spec)).unwrap();
            let mut c = take(&s, "c");
            block_on(c.route(Funnel::facts(Select::Ids(vec![id])))).unwrap();
            for condition in [
                Condition::above(1.0),
                Condition::on_change(0.0),
                Condition::held_for(1.0, ns(LONGEST)),
                Condition::stale_for(ns(LONGEST)),
                Condition::stale_for(ns(0)),
            ] {
                block_on(c.route(on(id, None, condition))).unwrap();
            }
            let day = Operator::rolling(Aggregate::Max, DAY);
            block_on(c.route(on(id, Some(day), Condition::above(1.0)))).unwrap();
            let long = Input::window(id, DAY, Aggregate::Max)
                .min_coverage(0)
                .cadence(TEN_YEARS);
            let held = Level::above(1.0).hold_up(TEN_YEARS).hold_down(ns(1));
            let gates = [
                Gate::levels(Input::value(id), [held]).stale_after(TEN_YEARS),
                Gate::levels(Input::value(id), [Level::above(1.0)]).stale_after(ns(1)),
                Gate::change(Input::value(id)),
                Gate::levels(long, [Level::above(1.0)]),
            ];
            for (i, g) in gates.into_iter().enumerate() {
                block_on(c.watch(&format!("g{i}"), g)).unwrap();
            }
            let mut out = drained(&mut c);
            for (k, t) in order.into_iter().enumerate() {
                let r = Reading::new(id, t, Value::F64(k as f64 * 2.0));
                block_on(s.emit(&[r])).unwrap();
                clock.advance(Duration::from_secs(61));
                s.tick().unwrap();
                out.extend(drained(&mut c));
            }
            block_on(s.shutdown()).unwrap();
            // The backends may hand out a fact and the transitions it caused at one position in either order.
            out.sort();
            out
        });
        assert!(got[0].len() > 6, "{:?}", got[0]);
        assert_eq!(got[0], got[1], "model, then durable, order {i}");
    }
}

/// `call` returns at once: a wait of the longest time whose sum overflowed would panic, or never end.
fn soon<R>(what: &str, call: impl FnOnce() -> R) -> R {
    let began = Instant::now();
    let got = call();
    assert!(began.elapsed() < Duration::from_secs(5), "{what}");
    got
}

#[test]
fn a_wait_of_the_longest_duration_returns_a_pending_event() {
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "edge-waits");
        let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
        let mut c = take(&s, "c");
        block_on(c.route(Funnel::facts(Select::Ids(vec![id])))).unwrap();
        let mut session = s.reader().session();
        let latest = Query::Latest(Select::Ids(vec![id]).into());
        session
            .open(latest, LiveOptions::default().max_backlog(0, 0))
            .unwrap();
        assert!(
            soon("opened", || session.next(Duration::MAX))
                .unwrap()
                .is_some()
        );
        assert!(soon("nothing", || session.next(ns(0))).unwrap().is_none());
        let stream = match b {
            Backend::Durable => {
                let mut o = ProvisionalOptions::default();
                o.max_behind = 1;
                Some(s.provisional(o).unwrap())
            }
            _ => None,
        };
        block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
        if let Some(mut p) = stream {
            assert!(soon("provisional", || p.next(Duration::MAX)).is_some());
            while p.next(ns(0)).is_some() {}
        }
        assert!(soon("consumer", || block_on(c.next())).is_some());
        block_on(s.shutdown()).unwrap();
    }
    forget_env("edge-waits");
}

#[test]
fn a_session_paced_at_the_longest_interval_gives_its_first_batch_and_no_other() {
    let (s, clock) = store_on(Backend::Durable, "edge-pace");
    let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
    let open = |o: SessionOptions| -> LiveSession {
        let mut l = s.reader().session_with(o).unwrap();
        l.open(Query::Latest(Select::All.into()), LiveOptions::default())
            .unwrap();
        l
    };
    let mut slow = open(SessionOptions::new(Duration::MAX, Duration::MAX));
    let mut polled = open(SessionOptions::new(
        Duration::from_millis(20),
        Duration::MAX,
    ));
    for l in [&mut slow, &mut polled] {
        assert!(soon("first", || l.next(Duration::MAX)).unwrap().is_some());
    }
    block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
    let tenth = Duration::from_millis(100);
    // Each step is shorter than `cut_max_age`, past which a session left uncalled is closed.
    for step in 0..100 {
        clock.advance(Duration::from_secs(30));
        assert!(soon("paced", || slow.next(ns(0))).unwrap().is_none());
        if step == 0 {
            let b = soon("woken", || polled.next(Duration::MAX))
                .unwrap()
                .unwrap();
            assert!(
                matches!(b.events[..], [(_, LiveEvent::Updated(_))]),
                "{b:?}"
            );
        }
    }
    assert!(soon("paced", || slow.next(tenth)).unwrap().is_none());
    for (batch, poll) in [(0, 100), (19, 100), (20, 9), (20, 0)] {
        let o = SessionOptions::new(Duration::from_millis(batch), Duration::from_millis(poll));
        let got = s.reader().session_with(o);
        assert!(matches!(got, Err(QueryError::Invalid { .. })), "{o:?}");
    }
    block_on(s.shutdown()).unwrap();
    forget_env("edge-pace");
}

#[test]
fn a_tail_takes_any_limit_but_no_rows() {
    let (s, _clock) = store_on(Backend::Durable, "edge-tail");
    let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
    block_on(s.emit(&[num(id, 0, 1.0), num(id, 1, 2.0)])).unwrap();
    let tail = |start| Query::Tail {
        sel: Select::All.into(),
        start,
    };
    let mut l = s.reader().session();
    let none = l.open(tail(Start::Now), LiveOptions::default().max_rows(0));
    assert!(matches!(none, Err(QueryError::Invalid { .. })));
    for t in [MIN, Timestamp(0), start(), MAX] {
        for rows in [1, usize::MAX] {
            for backlog in [0, 1, u64::MAX] {
                let o = LiveOptions::default()
                    .max_rows(rows)
                    .max_backlog(backlog, backlog);
                l.open(tail(Start::Time(t)), o).unwrap();
            }
        }
    }
    assert!(soon("tail", || l.next(Duration::MAX)).unwrap().is_some());
    while l.next(Duration::from_millis(300)).unwrap().is_some() {}
    block_on(s.shutdown()).unwrap();
    forget_env("edge-tail");
}

/// The model backend takes only `Start::Now`. A point past the log is lowered to its last position (Q-1401).
#[test]
fn a_consumer_starts_at_any_time_or_position_and_is_sent_what_comes_next() {
    let (s, _clock) = store_on(Backend::Durable, "edge-start");
    let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
    block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
    let mut starts: Vec<_> = [MIN, Timestamp(0), start(), MAX].map(Start::Time).to_vec();
    for generation in [0, 1, u32::MAX] {
        for sequence in [0, 1, u64::MAX] {
            for (stamp, nonce) in [(0, 0), (1, 0), (u64::MAX, u64::MAX)] {
                let point = SavedPoint {
                    position: Position::new(generation, sequence),
                    stamp: ResetStamp {
                        sequence: stamp,
                        nonce,
                    },
                };
                let judged = s.reader().check(point).unwrap();
                let want = match (generation, stamp) {
                    (0, 0) => PointCheck::Kept,
                    _ => PointCheck::VoidAbove(point.position),
                };
                assert_eq!(judged, want, "{point:?}");
                starts.push(Start::Position(point));
            }
        }
    }
    for (i, from) in starts.into_iter().enumerate() {
        let got = block_on(s.consumer(&format!("c{i}"), from, Select::None));
        let mut c = got.unwrap_or_else(|e| panic!("{from:?}: {e}"));
        block_on(c.route(Funnel::facts(Select::All))).unwrap();
        while let Some(d) = c.try_next().unwrap() {
            block_on(c.confirm(d.id)).unwrap();
        }
        block_on(s.emit(&[num(id, i as i64 + 1, 1.0)])).unwrap();
        assert_eq!(drained(&mut c).len(), 1, "{from:?}");
    }
    block_on(s.shutdown()).unwrap();
    forget_env("edge-start");
}

#[test]
fn edge_values_survive_a_restart() {
    fn shown(s: &Store) -> impl Debug + PartialEq + use<> {
        let r = s.reader();
        let series = [1, 2].map(|i| r.series(SeriesId(i)).unwrap());
        let facts = [1, 2]
            .map(|i| [MIN, at(0), MAX].map(|t| r.at(SeriesId(i), t, kvik::View::Current).unwrap()));
        (series, facts)
    }
    for b in BACKENDS {
        let (s, clock) = store_on(b, "edge-restart");
        let long = plain("p/g/a").staleness(ns(LONGEST));
        let long = long
            .expected_interval(ns(LONGEST))
            .lateness_bound(ns(LONGEST));
        let short = plain("p/g/b").staleness(ns(1)).lateness_bound(ns(1));
        for spec in [long, short.expected_interval(ns(1))] {
            let id = block_on(s.define_series(spec)).unwrap();
            let r = |t, x| Reading::new(id, t, Value::F64(x));
            block_on(s.emit(&[r(MIN, f64::MIN), r(MAX, f64::MAX), r(at(0), 5e-324)])).unwrap();
        }
        let mut c = take(&s, "c");
        for n in [0, LONGEST] {
            let f = on(SeriesId(1), None, Condition::stale_for(ns(n)));
            block_on(c.route(f)).unwrap();
            let f = on(SeriesId(1), None, Condition::held_for(f64::MIN, ns(n)));
            block_on(c.route(f)).unwrap();
        }
        let g = Gate::levels(
            Input::value(SeriesId(1)),
            [Level::above(f64::MAX).clear(f64::MIN).hold_up(TEN_YEARS)],
        );
        block_on(c.watch("g", g.stale_after(TEN_YEARS))).unwrap();
        while c.try_next().unwrap().is_some() {}
        let (routes, gates) = (c.routes().unwrap(), c.gates().unwrap());
        let before = shown(&s);
        block_on(s.shutdown()).unwrap();
        drop((c, s));
        clock.advance(Duration::from_secs(1));
        let s = block_on(Store::open(config_on(b, "edge-restart", &clock))).unwrap();
        assert_eq!(shown(&s), before, "{b:?}");
        let c = take(&s, "c");
        assert_eq!(c.routes().unwrap(), routes, "{b:?}");
        assert_eq!(c.gates().unwrap(), gates, "{b:?}");
        block_on(s.shutdown()).unwrap();
    }
    forget_env("edge-restart");
}

/// Each answers "nothing" or refuses with no panic; what a later store may hold is not this call's to judge.
#[test]
fn a_call_naming_what_no_store_holds_finds_nothing() {
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "edge-unknown");
        let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
        block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
        let ends = [0, 1, u32::MAX]
            .into_iter()
            .flat_map(|g| [0, 1, u64::MAX].map(|n| Position::new(g, n)));
        for p in ends.clone() {
            for q in ends.clone() {
                let got = s.export_orphaned(p..=q);
                match b {
                    Backend::Durable => assert_eq!(got.unwrap(), [], "{p:?} {q:?}"),
                    _ => assert!(matches!(got, Err(QueryError::NotAvailable { .. }))),
                }
            }
            let file = CompactedFile {
                generation: p.generation,
                file_id: p.sequence,
            };
            for abandon in [false, true] {
                let got = s.lost_check(file, abandon);
                assert!(matches!(got, Err(LostRefusal::NotCompacted)), "{file:?}");
            }
            block_on(s.acknowledge_losses(&[p])).unwrap();
            let _ = block_on(s.repair_done(p));
            let _ = block_on(s.acknowledge_manifest_rebuild(p.sequence));
        }
        for unknown in [0, u32::MAX] {
            assert!(s.series_stats(SeriesId(unknown)).is_none());
            let got = s.reader().live(SeriesId(unknown));
            assert!(matches!(got, Err(QueryError::UnknownSeries)));
        }
        assert_eq!(s.losses(), []);
        block_on(s.emit(&[num(id, 1, 1.0)])).unwrap();
        block_on(s.shutdown()).unwrap();
    }
    forget_env("edge-unknown");
}

/// Before and after a restart, which starts condition sequences at 1 again.
#[test]
fn confirming_an_id_at_the_edges_of_its_type_is_answered_alike() {
    let mut ids: Vec<_> = [0, u32::MAX].map(|part| DeliveryId::Resync { part }).into();
    for n in [0, u64::MAX - 1, u64::MAX] {
        for g in [0, 1, u32::MAX] {
            ids.push(DeliveryId::Fact(Position::new(g, n)));
            ids.push(DeliveryId::Condition {
                funnel: FunnelId(g),
                sequence: n,
            });
        }
    }
    let got = BACKENDS.map(|b| {
        let (mut s, clock) = store_on(b, "edge-confirm");
        let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
        let mut out = Vec::new();
        for run in 0..2 {
            let mut c = take(&s, "c");
            if run == 0 {
                block_on(c.route(on(id, None, Condition::above(1.0)))).unwrap();
            }
            for (i, x) in [2.0, 0.0].into_iter().enumerate() {
                block_on(s.emit(&[num(id, run * 2 + i as i64, x)])).unwrap();
            }
            for i in &ids {
                let got = block_on(c.confirm(*i)).map_err(refused);
                out.push(format!("{i:?} {got:?}"));
            }
            out.extend(drained(&mut c));
            block_on(s.shutdown()).unwrap();
            drop((c, s));
            s = block_on(Store::open(config_on(b, "edge-confirm", &clock))).unwrap();
        }
        out
    });
    assert_eq!(got[0], got[1], "model, then durable");
    forget_env("edge-confirm");
}

#[test]
fn a_reading_at_the_first_instant_has_a_live_value_after_a_restart() {
    for b in BACKENDS {
        let (s, clock) = store_on(b, "edge-stale");
        let spec = plain("p/g/a").staleness(ns(LONGEST));
        let id = block_on(s.define_series(spec)).unwrap();
        block_on(s.emit(&[Reading::new(id, MIN, Value::F64(1.0))])).unwrap();
        block_on(s.shutdown()).unwrap();
        drop(s);
        let s = block_on(Store::open(config_on(b, "edge-stale", &clock))).unwrap();
        let live = s.reader().live(id).unwrap();
        assert!(matches!(live, Live::Value(_)), "{b:?} {live:?}");
        block_on(s.shutdown()).unwrap();
    }
    forget_env("edge-stale");
}

/// `spec.md` §4 Future facts.
#[test]
fn a_stale_for_condition_on_a_forecast_series_is_refused_with_an_operator_too() {
    both("edge-forecast", |s| {
        let spec = plain("p/g/a").versioned(ChangedAtKind::Time);
        let spec = spec.timing(Timing::Forecast).staleness(ns(5));
        let id = block_on(s.define_series(spec)).unwrap();
        let c = take(s, "c");
        let day = Operator::rolling(Aggregate::Max, DAY);
        for operator in [None, Some(day)] {
            let got = routed(&c, on(id, operator, Condition::stale_for(ns(0))));
            assert!(got.is_err(), "{got:?}");
        }
    });
}

#[test]
fn a_funnel_on_time_in_a_state_the_series_has_not_is_refused_alike() {
    both("edge-state-route", |s| {
        let kind = Kind::State {
            values: StateValues::Named(vec!["on".into(), "off".into()]),
        };
        let observed = SeriesSpec::new("p/s/a", kind.clone(), "");
        let forecast = SeriesSpec::new("p/s/f", kind, "")
            .versioned(ChangedAtKind::Time)
            .timing(Timing::Forecast)
            .staleness(ns(5));
        let c = take(s, "c");
        [
            (observed, Condition::above(1.0)),
            (forecast, Condition::stale_for(ns(1))),
        ]
        .map(|(spec, condition)| {
            let id = block_on(s.define_series(spec)).unwrap();
            let of = |v| Some(Operator::rolling(Aggregate::TimeInState(v), DAY));
            [Value::State(2), Value::State(u16::MAX), Value::Bool(true)]
                .map(|v| routed(&c, on(id, of(v), condition.clone())).unwrap_err())
        })
    });
}

/// Every aggregate at four widths under six conditions, on each kind and timing of series.
#[test]
fn a_funnel_is_taken_or_refused_for_the_same_reason_on_both_backends() {
    let value = ValueType::F64;
    let named = || Kind::State {
        values: StateValues::Named(vec!["on".into(), "off".into()]),
    };
    let interval = || Kind::Interval {
        value,
        length: IntervalLength::Fixed {
            d: Duration::from_secs(1_800),
            phase: ns(0),
        },
    };
    let boolean = Kind::State {
        values: StateValues::Bool,
    };
    let forecast = |s: SeriesSpec| s.versioned(ChangedAtKind::Time).timing(Timing::Forecast);
    let specs = [
        plain("p/g/a"),
        plain("p/g/b").staleness(ns(5)),
        forecast(plain("p/g/c")).staleness(ns(5)),
        plain("p/g/d").timing(Timing::Scheduled),
        SeriesSpec::new("p/c/a", Kind::Counter { value }, "kWh"),
        SeriesSpec::new("p/i/a", interval(), "kWh"),
        forecast(SeriesSpec::new("p/i/b", interval(), "kWh")),
        SeriesSpec::new("p/s/a", named(), ""),
        forecast(SeriesSpec::new("p/s/f", named(), "")).staleness(ns(5)),
        SeriesSpec::new("p/s/l", named(), "").staleness(ns(5)),
        SeriesSpec::new("p/s/b", boolean, ""),
        SeriesSpec::new("p/t/a", Kind::Text, ""),
    ];
    let states = [
        Value::Bool(true),
        Value::State(0),
        Value::State(2),
        Value::State(u16::MAX),
        Value::F64(1.0),
        Value::Absent,
    ];
    let mut aggregates = vec![
        Aggregate::Avg,
        Aggregate::Sum,
        Aggregate::Integral,
        Aggregate::Min,
        Aggregate::Max,
        Aggregate::Count,
        Aggregate::Increase,
        Aggregate::Rate,
        Aggregate::Last,
    ];
    aggregates.extend(states.map(Aggregate::TimeInState));
    let conditions = [
        Condition::above(1.0),
        Condition::above(f64::NAN),
        Condition::on_change(0.5),
        Condition::stale_for(ns(1)),
        Condition::stale_for(ns(LONGEST + 1)),
        Condition::held_for(1.0, ns(1)),
    ];
    for spec in specs {
        both("edge-routes", |s| {
            let id = block_on(s.define_series(spec.clone())).unwrap();
            let c = take(s, "c");
            let mut got = Vec::new();
            for a in &aggregates {
                for width in [ns(0), ns(1), DAY, ns(LONGEST + 1)] {
                    for condition in &conditions {
                        let operator = Operator::rolling(a.clone(), width);
                        let f = on(id, Some(operator), condition.clone());
                        let r = block_on(c.route(f)).map(|_| ());
                        let r = r.map_err(|e| format!("{e:?}"));
                        got.push(format!("{a:?} {width:?} {condition:?}: {r:?}"));
                    }
                }
            }
            got
        });
    }
}

#[test]
fn a_gate_on_time_in_a_state_the_series_has_not_is_refused_alike() {
    both("edge-state", |s| {
        let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
        let c = take(s, "c");
        [Value::Bool(true), Value::State(0), Value::State(u16::MAX)].map(|v| {
            let w = Input::window(id, Duration::from_secs(60), Aggregate::TimeInState(v));
            let got = watched(&c, "g", Gate::levels(w, [Level::above(1.0)]));
            assert_eq!(c.gates().unwrap(), []);
            got.unwrap_err()
        })
    });
}
