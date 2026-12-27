use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::super::Writer;
use super::super::routing::{ConsumerRoutes, GateRec, View};
use super::*;
use crate::config::{LogConfig, StoreConfig};
use crate::consume::{Select, Start};
use crate::env::{Env, ManualClock, MemFs};
use crate::gate::{GateState, Input};
use crate::series::{Kind, SeriesSpec, StateValues, ValueType};

mod judging;
mod seed_cost;

fn open(name: &str) -> (Arc<Writer>, StoreConfig) {
    let (w, c, _) = open_clocked(name);
    (w, c)
}

pub(super) fn open_clocked(name: &str) -> (Arc<Writer>, StoreConfig, ManualClock) {
    open_with(name, crate::config::Limits::default().consumer_queue)
}

pub(super) fn open_with(name: &str, queue: usize) -> (Arc<Writer>, StoreConfig, ManualClock) {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(MemFs::new());
    env.background_timers = false;
    let mut config = StoreConfig::new(PathBuf::from(format!("durable-unit/{name}")), "UTC")
        .create_if_missing(true)
        .env(env)
        .log(LogConfig {
            segment_size: 16 << 20,
            ..LogConfig::default()
        });
    config.limits.consumer_queue = queue;
    (Writer::open(&config).unwrap(), config, clock)
}

pub(super) fn gauge(w: &Writer, name: &str) -> SeriesId {
    let spec = SeriesSpec::new(
        name,
        Kind::Gauge {
            value: ValueType::F64,
        },
        "%",
    );
    w.define(&spec).unwrap()
}

pub(super) fn humidity(series: impl Into<SeriesKey>) -> Gate {
    Gate::levels(
        Input::value(series),
        [
            Level::above(70.0)
                .clear(65.0)
                .hold_up(Duration::from_secs(120)),
            Level::above(85.0).clear(80.0),
        ],
    )
    .stale_after(Duration::from_secs(600))
}

pub(super) fn head(w: &Writer) -> crate::types::Position {
    w.stats().log.durable
}

#[test]
fn watch_validates_first_and_refuses_not_supported_yet_with_gates_off() {
    let (w, _) = open("gates-not-live");
    let s = gauge(&w, "hall/air/humidity");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    w.forbid_gates();
    let before = head(&w);
    assert!(matches!(
        w.watch("c", "humidity", &humidity(s)),
        Err(Error::NotSupportedYet(_))
    ));
    // Validation comes first.
    assert!(matches!(
        w.watch("c", "a/b", &humidity(s)),
        Err(Error::Gate(GateError::Name))
    ));
    assert!(matches!(
        w.watch(
            "c",
            "humidity",
            &Gate::change(Input::value(s)).deadband(-1.0)
        ),
        Err(Error::Gate(GateError::Deadband))
    ));
    assert!(matches!(
        w.watch("c", "humidity", &humidity(SeriesId(99))),
        Err(Error::UnknownSeries(_))
    ));
    assert_eq!(head(&w), before, "nothing is written");
    assert!(w.gates("c").unwrap().is_empty());
}

#[test]
fn an_each_gate_is_written_with_its_pattern() {
    let (w, _) = open("gates-each");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    let before = head(&w);
    let pump = Gate::set(Input::value_each(), [Value::F64(0.0)]).each("plant/*/code");
    w.watch("c", "pump", &pump).unwrap();
    assert!(head(&w) > before);
    let gates = w.gates("c").unwrap();
    assert_eq!(gates.len(), 1);
    assert_eq!(gates[0].2.each.as_deref(), Some("plant/*/code"));
}

#[test]
fn an_equal_spec_under_the_name_returns_the_id_in_force_and_writes_nothing() {
    let (w, config) = open("gates-equal");
    let s = gauge(&w, "hall/air/humidity");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    w.allow_gates();
    let id = w.watch("c", "humidity", &humidity(s)).unwrap();
    assert_eq!(id, GateId(1));
    let after = head(&w);
    // By name or by id, the same gate.
    assert_eq!(w.watch("c", "humidity", &humidity(s)).unwrap(), id);
    assert_eq!(
        w.watch("c", "humidity", &humidity("hall/air/humidity"))
            .unwrap(),
        id
    );
    assert_eq!(head(&w), after);
    // A different spec under the name is refused.
    assert!(matches!(
        w.watch(
            "c",
            "humidity",
            &humidity(s).stale_after(Duration::from_secs(60))
        ),
        Err(Error::Gate(GateError::NameInUse))
    ));
    assert_eq!(head(&w), after);
    let listed = w.gates("c").unwrap();
    assert_eq!(listed, vec![(id, "humidity".to_string(), humidity(s))]);
    // The entry survives a restart and is read back the same.
    w.release("c");
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&config).unwrap();
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    assert_eq!(w.gates("c").unwrap(), listed);
}

#[test]
fn unwatch_frees_the_name_and_gate_ids_are_never_reused() {
    let (w, _) = open("gates-unwatch");
    let s = gauge(&w, "hall/air/humidity");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    w.allow_gates();
    assert!(matches!(
        w.unwatch("c", "humidity"),
        Err(Error::Gate(GateError::NoSuchGate))
    ));
    assert_eq!(w.watch("c", "humidity", &humidity(s)).unwrap(), GateId(1));
    let pump = Gate::set(Input::value(s), [Value::F64(0.0)])
        .hold_on(Duration::from_secs(5))
        .hold_off(Duration::from_secs(9));
    assert_eq!(w.watch("c", "pump", &pump).unwrap(), GateId(2));
    let moved = Gate::change(Input::value(s)).deadband(0.5);
    assert_eq!(w.watch("c", "moved", &moved).unwrap(), GateId(3));
    w.unwatch("c", "humidity").unwrap();
    assert_eq!(
        w.gates("c").unwrap(),
        vec![
            (GateId(2), "pump".to_string(), pump),
            (GateId(3), "moved".to_string(), moved),
        ]
    );
    assert_eq!(w.watch("c", "humidity", &humidity(s)).unwrap(), GateId(4));
    assert!(matches!(
        w.unwatch("c", "missing"),
        Err(Error::Gate(GateError::NoSuchGate))
    ));
}

#[test]
fn a_named_state_member_is_checked_against_the_series_names_as_on_the_model() {
    let (w, _) = open("gates-state");
    let spec = SeriesSpec::new(
        "plant/pump/code",
        Kind::State {
            values: StateValues::Named(vec!["off".into(), "on".into(), "fault".into()]),
        },
        "",
    );
    let p = w.define(&spec).unwrap();
    let g = gauge(&w, "hall/air/humidity");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    w.allow_gates();
    let set = |series: SeriesId, i| Gate::set(Input::value(series), [Value::State(i)]);
    assert_eq!(w.watch("c", "fault", &set(p, 2)).unwrap(), GateId(1));
    assert!(matches!(
        w.watch("c", "past", &set(p, 3)),
        Err(Error::Gate(GateError::Set))
    ));
    assert!(matches!(
        w.watch("c", "gauge", &set(g, 0)),
        Err(Error::NotSupportedYet(_))
    ));
    let each = Gate::set(Input::value_each(), [Value::State(0)]).each("plant/*/code");
    assert!(matches!(
        w.watch("c", "each", &each),
        Err(Error::NotSupportedYet(_))
    ));
    assert_eq!(w.gates("c").unwrap().len(), 1);
}

#[test]
fn a_window_cadence_below_one_second_is_refused_and_one_second_is_taken() {
    let (w, _) = open("gates-window");
    let s = gauge(&w, "hall/air/humidity");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    w.allow_gates();
    let g = |ms| {
        Gate::levels(
            Input::window(s, Duration::from_secs(600), crate::read::Aggregate::Avg)
                .cadence(Duration::from_millis(ms)),
            [Level::above(1.0)],
        )
    };
    assert!(matches!(
        w.watch("c", "fast", &g(999)),
        Err(Error::NotSupportedYet(_))
    ));
    assert!(w.watch("c", "w", &g(1_000)).is_ok());
}

/// Q-12930: from facts alone, whatever its width.
#[test]
fn a_gate_window_wider_than_a_day_is_taken_and_in_force_after_a_second_watch() {
    let (w, _) = open("gates-wide");
    let s = gauge(&w, "hall/air/humidity");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    let day = Duration::from_secs(86_400);
    for (name, width) in [("over", day + Duration::from_nanos(1)), ("month", 30 * day)] {
        let g = Gate::levels(
            Input::window(s, width, crate::read::Aggregate::Avg),
            [Level::above(1.0)],
        );
        let id = w.watch("c", name, &g).unwrap();
        let before = head(&w);
        assert_eq!(w.watch("c", name, &g).unwrap(), id);
        assert_eq!(head(&w), before, "nothing is written");
    }
}

/// Q-8390: a reader must never judge a watch entry with a window as a value gate.
#[test]
fn a_watch_entry_with_a_window_is_judged_as_a_window_never_as_a_value() {
    use crate::read::Aggregate as A;
    let reg = Registry::default();
    let cases = [
        (A::Avg, km::summary::Aggregate::Avg),
        (A::Sum, km::summary::Aggregate::Sum),
        (A::Integral, km::summary::Aggregate::Integral),
        (A::Min, km::summary::Aggregate::Min),
        (A::Max, km::summary::Aggregate::Max),
        (A::Count, km::summary::Aggregate::Count),
        (A::Increase, km::summary::Aggregate::Increase),
        (A::Rate, km::summary::Aggregate::Rate),
        (A::Last, km::summary::Aggregate::Last),
        (
            A::TimeInState(Value::Bool(false)),
            km::summary::Aggregate::TimeInState(km::types::StateKey::Bool(false)),
        ),
    ];
    for (agg, want) in cases {
        let g = Gate::change(
            Input::window_each(Duration::from_secs(300), agg)
                .min_coverage(750)
                .cadence(Duration::from_secs(2)),
        )
        .each("hall/*");
        let spec = entry_spec(&reg, "w", &g).unwrap();
        assert_eq!(
            core_gate(&spec, &reg).input,
            km::gate::Input::Window(km::gate::Window {
                width: 300_000_000_000,
                aggregate: want,
                min_coverage: 750,
                cadence: 2_000_000_000,
            })
        );
    }
    let value = entry_spec(&reg, "v", &Gate::change(Input::value_each()).each("hall/*")).unwrap();
    assert_eq!(core_gate(&value, &reg).input, km::gate::Input::Value);
}

#[test]
fn a_window_input_maps_to_its_entry_fields_and_back_for_every_aggregate() {
    use crate::read::Aggregate as A;
    let reg = Registry::default();
    let aggs = [
        (A::Avg, 1, None),
        (A::Sum, 2, None),
        (A::Integral, 3, None),
        (A::Min, 4, None),
        (A::Max, 5, None),
        (A::Count, 6, None),
        (A::Increase, 7, None),
        (A::Rate, 8, None),
        (A::Last, 9, None),
        (
            A::TimeInState(Value::Bool(true)),
            10,
            Some(StateArg::Bool(true)),
        ),
    ];
    for (agg, code, state) in aggs {
        let g = Gate::change(
            Input::window_each(Duration::from_secs(300), agg)
                .min_coverage(750)
                .cadence(Duration::from_secs(2)),
        )
        .each("hall/*");
        let spec = entry_spec(&reg, "w", &g).unwrap();
        assert_eq!(
            spec.window,
            Some(GateWindow {
                width: 300_000_000_000,
                aggregate: code,
                state,
                min_coverage: 750,
                cadence: 2_000_000_000,
            })
        );
        assert_eq!(gate_out(&spec), g);
    }
    let named = Gate::change(Input::window_each(
        Duration::from_secs(300),
        A::TimeInState(Value::State(3)),
    ))
    .each("hall/*");
    assert!(matches!(
        entry_spec(&reg, "w", &named),
        Err(Error::NotSupportedYet(_))
    ));
    let text = Gate::change(Input::window_each(
        Duration::from_secs(300),
        A::TimeInState(Value::F64(1.0)),
    ))
    .each("hall/*");
    assert!(matches!(
        entry_spec(&reg, "w", &text),
        Err(Error::AggregateRefused(_))
    ));
}

#[test]
fn a_named_state_window_input_keeps_its_state_index_through_entry_spec_and_gate_out() {
    use crate::read::Aggregate as A;
    use kvik_log::entries::{Definition, Entry, Kind as LogKind, Retention, Timing, Versioning};
    use kvik_log::facts::ValueType as LogType;
    let mut reg = Registry::default();
    reg.apply(&Entry::Definition(Box::new(Definition {
        id: 1,
        name: "plant/pump/code".into(),
        kind: LogKind::State,
        value_type: LogType::State,
        scale: None,
        unit: String::new(),
        expected_interval: None,
        staleness: None,
        record_on_change: false,
        counter: None,
        lateness_bound: 0,
        state_names: vec!["off".into(), "on".into(), "fault".into()],
        versioning: Versioning::None,
        timing: Timing::Observed,
        interval: None,
        retention: Retention::LongTerm,
        excess_precision: None,
        staleness_set: false,
    })));
    for n in [1u16, 2] {
        let g = Gate::change(Input::window(
            SeriesId(1),
            Duration::from_secs(300),
            A::TimeInState(Value::State(n)),
        ));
        let spec = entry_spec(&reg, "w", &g).unwrap();
        assert_eq!(
            spec.window.and_then(|w| w.state),
            Some(StateArg::State(u32::from(n)))
        );
        assert_eq!(gate_out(&spec), g);
        let name = ["off", "on", "fault"][usize::from(n)];
        assert!(matches!(
            core_gate(&spec, &reg).input,
            km::gate::Input::Window(w)
                if w.aggregate == km::summary::Aggregate::TimeInState(
                    km::types::StateKey::Name(name.into())
                )
        ));
    }
}

fn spec(name: &str) -> GateSpec {
    GateSpec {
        name: name.into(),
        selector: GateSelector::One(1),
        window: None,
        kind: EntryKind::Change { deadband: 0.0 },
        stale_after: None,
    }
}

fn view_with(per_consumer: &[usize]) -> View {
    let mut v = View::default();
    for (k, n) in per_consumer.iter().enumerate() {
        let mut r = ConsumerRoutes::default();
        for i in 0..*n {
            let id = u32::try_from(i + 1).unwrap();
            r.gates.insert(
                id,
                GateRec {
                    watched_at: Default::default(),
                    spec: spec(&format!("g{i}")),
                },
            );
            r.max_gate = id;
        }
        v.consumers.insert(format!("c{k}"), r);
    }
    v
}

#[test]
fn the_gate_limits_admit_the_last_gate_and_refuse_one_more() {
    let n = MAX_GATES_PER_CONSUMER;
    assert_eq!(admit(&view_with(&[n - 1]), "c0").unwrap(), 4_096);
    assert!(matches!(
        admit(&view_with(&[n]), "c0"),
        Err(Error::Gate(GateError::TooMany))
    ));
    // 16 consumers of 4,096 fill the store: one more anywhere is refused.
    let mut full = vec![n; MAX_GATES_PER_STORE / n];
    full.push(0);
    assert!(matches!(
        admit(&view_with(&full), "c16"),
        Err(Error::Gate(GateError::TooMany))
    ));
    full[0] = n - 1;
    assert_eq!(admit(&view_with(&full), "c16").unwrap(), 1);
    assert_eq!(admit(&view_with(&[]), "new").unwrap(), 1);
}

pub(super) fn emit(w: &Arc<Writer>, clock: &ManualClock, s: SeriesId, v: f64) {
    emit_all(
        w,
        &[crate::types::Reading::new(s, clock.wall(), Value::F64(v))],
    );
}

pub(super) fn emit_all(w: &Arc<Writer>, rs: &[crate::types::Reading]) {
    match w.emit(rs, crate::types::Intent::Normal, true) {
        Ok(crate::durable::Emitted::Ready(_)) => {}
        Ok(crate::durable::Emitted::Queued(mut q)) => {
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            loop {
                if let std::task::Poll::Ready(r) = q.poll(&mut cx) {
                    q.finish(r).unwrap();
                    break;
                }
                std::thread::sleep(Duration::from_micros(50));
            }
        }
        Err(e) => panic!("{e:?}"),
    }
}

fn transitions(w: &Writer, confirm: bool) -> Vec<crate::gate::Transition> {
    let mut out = Vec::new();
    while let Some(d) = w.poll_delivery("c", None).unwrap() {
        if confirm {
            w.confirm("c", d.id).unwrap();
        }
        if let crate::consume::DeliveryKind::Transition(t) = d.kind {
            out.push(t);
        }
    }
    out
}

fn states(ts: &[crate::gate::Transition]) -> Vec<Option<crate::gate::GateState>> {
    ts.iter().map(|t| t.to.clone()).collect()
}

pub(super) fn cursor(
    w: &Writer,
) -> (
    Option<super::super::deliver::GatePoint>,
    Option<crate::gates::Frontier>,
    usize,
) {
    w.hub().unwrap().run(|d, _| d.gate_cursor("c")).unwrap()
}

/// Q-8822: replayed or restored bytes with a cadence below 1 s are judged at 1 s.
#[test]
fn core_gate_floors_a_decoded_window_cadence_at_one_second() {
    let reg = Registry::default();
    let g = Gate::change(Input::window_each(
        Duration::from_secs(300),
        crate::read::Aggregate::Count,
    ))
    .each("hall/*");
    let mut spec = entry_spec(&reg, "w", &g).unwrap();
    spec.window.as_mut().unwrap().cadence = 1;
    let km::gate::Input::Window(w) = core_gate(&spec, &reg).input else {
        panic!("not a window input");
    };
    assert_eq!(w.cadence, 1_000_000_000);
}
