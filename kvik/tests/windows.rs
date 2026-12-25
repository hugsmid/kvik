//! Live state, windows, chart buckets and calendar results of the durable backend against the model backend over
//! generated histories (roadmap 5.4), in the writer's process and in a reader process.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{at, block_on, start};
use kvik::env::{Clock, Env, ManualClock, MemFs, Monotonic};
use kvik::{
    Aggregate, Backend, CalendarPeriod, CalendarWindow, ChangedAtKind, ChartData, CounterRules,
    Intent, IntervalLength, Kind, Live, LocalDate, LogConfig, Position, Quality, QueryError,
    Reader, ReaderConfig, Reading, Resolution, SeriesId, SeriesSpec, Span, StateValues, Store,
    StoreConfig, Timestamp, Timing, Value, ValueType, Window, ZoneName,
};
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

fn number(kind: Kind) -> SeriesSpec {
    SeriesSpec::new("", kind, "")
}

fn gauge() -> Kind {
    Kind::Gauge {
        value: ValueType::F64,
    }
}

fn counter() -> Kind {
    Kind::Counter {
        value: ValueType::F64,
    }
}

fn interval(d: u64, phase: u64) -> Kind {
    Kind::Interval {
        value: ValueType::F64,
        length: IntervalLength::Fixed {
            d: Duration::from_secs(d),
            phase: Duration::from_secs(phase),
        },
    }
}

/// The series of every history: each kind and timing, with and without stored levels in the model.
fn specs() -> Vec<SeriesSpec> {
    let secs = Duration::from_secs;
    vec![
        number(gauge())
            .name("w/g/sparse")
            .expected_interval(secs(10))
            .staleness(secs(30)),
        number(gauge()).name("w/g/dense").expected_interval(secs(1)),
        number(counter()).name("w/c/plain").staleness(secs(30)),
        number(counter())
            .name("w/c/wraps")
            .counter(CounterRules::new(Some(100.0), 0.25)),
        number(counter())
            .name("w/c/third")
            .counter(CounterRules::new(None, 0.333_333)),
        number(Kind::State {
            values: StateValues::Named(vec!["off".into(), "on".into(), "auto".into()]),
        })
        .name("w/s/mode")
        .staleness(secs(60)),
        number(Kind::State {
            values: StateValues::Bool,
        })
        .name("w/s/door"),
        number(Kind::Text).name("w/t/note"),
        number(gauge())
            .name("w/p/price")
            .expected_interval(secs(900))
            .timing(Timing::Scheduled)
            .versioned(ChangedAtKind::Version),
        number(gauge())
            .name("w/f/forecast")
            .expected_interval(secs(900))
            .timing(Timing::Forecast)
            .versioned(ChangedAtKind::Time),
        number(interval(60, 0)).name("w/i/minute"),
        number(interval(7, 3)).name("w/i/odd"),
        number(interval(900, 0))
            .name("w/i/scheduled")
            .timing(Timing::Scheduled),
    ]
}

#[derive(Clone, Debug)]
enum Step {
    /// Readings, each (series index, seconds after the start, value code, quality code, `changed_at`), with revise
    /// intent or not.
    Emit(Vec<(usize, i64, u8, u8, u64)>, bool),
    Advance(u64),
    /// The wall clock steps back by this many seconds.
    WallBack(u64),
    SiteZone(usize, i64),
}

const ZONES: [&str; 4] = [
    "Europe/London",
    "Asia/Kolkata",
    "America/New_York",
    "America/Havana",
];

/// Where a history starts, in which site zone, and the local day and month it starts in: so that windows and
/// calendar results cross a change to summer time (`Europe/London`, 29 March 2026 at 01:00Z), a month edge (1 February 2026
/// at 00:00Z), and a local midnight that occurs twice (Havana, 2 November 2025: the day starts at 04:00Z; New York
/// leaves summer time at 06:00Z).
const STARTS: [(&str, &str, (i16, u8, u8)); 4] = [
    ("2026-01-05T12:00:00Z", "Europe/London", (2026, 1, 5)),
    ("2026-03-29T00:30:00Z", "Europe/London", (2026, 3, 29)),
    ("2026-02-01T00:10:00Z", "Europe/London", (2026, 2, 1)),
    ("2025-11-02T05:00:00Z", "America/Havana", (2025, 11, 2)),
];

/// A history's start.
#[derive(Clone, Copy, Debug)]
struct Case {
    base: Timestamp,
    zone: &'static str,
    date: (i16, u8, u8),
}

impl Case {
    fn of(i: usize) -> Self {
        let (base, zone, date) = STARTS[i];
        Case {
            base: base.parse().unwrap(),
            zone,
            date,
        }
    }

    /// Seconds after the start.
    fn at(&self, secs: i64) -> Timestamp {
        self.base + Span::from_secs(secs)
    }
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let reading = (
        0usize..13,
        // Mostly the last two hours, some ahead of the clock (future facts) and some far behind (late facts).
        prop_oneof![
            8 => -7_200i64..120,
            1 => 120i64..7_200,
            1 => -90_000i64..-80_000,
        ],
        any::<u8>(),
        any::<u8>(),
        0u64..4,
    );
    let step = prop_oneof![
        8 => (prop::collection::vec(reading, 1..12), prop::bool::weighted(0.1))
            .prop_map(|(r, rev)| Step::Emit(r, rev)),
        3 => prop_oneof![1u64..30, 30u64..4_000].prop_map(Step::Advance),
        1 => (1u64..120).prop_map(Step::WallBack),
        1 => (0usize..ZONES.len(), -7_200i64..7_200).prop_map(|(z, t)| Step::SiteZone(z, t)),
    ];
    prop::collection::vec(step, 1..14)
}

/// A reading of series `i` from its codes: values that rise, fall back (counter resets and regressions), carry no
/// value or are bad, at a `t` on the series' phase.
fn reading(
    case: &Case,
    id: SeriesId,
    spec: &SeriesSpec,
    secs: i64,
    v: u8,
    q: u8,
    changed: u64,
) -> Reading {
    let mut t = secs;
    if let Kind::Interval {
        length: IntervalLength::Fixed { d, phase },
        ..
    } = &spec.kind
    {
        let (d, phase) = (d.as_secs() as i64, phase.as_secs() as i64);
        let base = case.base.as_nanos() / 1_000_000_000;
        t -= (base + t - phase).rem_euclid(d);
    }
    let value = match (&spec.kind, v % 16) {
        (_, 15) => Value::Absent,
        (
            Kind::State {
                values: StateValues::Named(_),
            },
            _,
        ) => Value::State(u16::from(v % 3)),
        (Kind::State { .. }, _) => Value::Bool(v.is_multiple_of(2)),
        (Kind::Text, _) => Value::Text(format!("n{}", v % 4)),
        (Kind::Counter { .. }, 14) => Value::F64(-1.0),
        (_, k) => Value::F64(f64::from(k) * 7.5 + f64::from(v / 16) * 0.25),
    };
    let quality = [
        Quality::Good,
        Quality::Good,
        Quality::Estimated,
        Quality::Bad,
    ][usize::from(q % 4)];
    let mut r = Reading::new(id, case.at(t), value).with_quality(quality);
    if spec.versioned.is_some() {
        r = r.changed_at(changed);
    }
    r
}

/// How [`queries`] treats what differs between the backends by design.
#[derive(Clone, Copy)]
struct Compare {
    /// The wall clock stepped back in the history: `received_at` differs (Q-141) and is cleared in facts.
    wall_back: bool,
    /// The live staleness of an observed series is replaced by its value at this `now` counted from the live fact's
    /// commit time, as a reader process measures it (Q-140), so that the reader process's own is checked against it.
    since_receipt: Option<Timestamp>,
}

/// Every query result, in a comparable form. Positions and `late` differ between the backends by design
/// (`tests/durable.rs`) and are cleared in facts.
fn queries(
    r: &Reader,
    case: &Case,
    ids: &[SeriesId],
    specs: &[SeriesSpec],
    cmp: Compare,
) -> Vec<String> {
    let at = |secs| case.at(secs);
    let mut out = Vec::new();
    let clean = |mut f: kvik::Fact| {
        f.position = Position::ORIGIN;
        f.flags.late = false;
        if cmp.wall_back {
            f.received_at = Timestamp(0);
        }
        f
    };
    let (year, month, day) = case.date;
    let today = CalendarPeriod::Day(LocalDate::new(year, month, day));
    let windows = [
        Window::rolling(Duration::from_secs(60)),
        Window::rolling(Duration::from_secs(3_600)),
        Window::between(Span::from_secs(-7_000), Span::from_secs(-3_599)),
        Window::between(Span::from_secs(-30), Span::from_secs(1_800)),
        Window::between(Span::from_secs(100), Span::from_secs(4_000)),
        Window::absolute(at(-3_617)..at(-1_000)),
        Window::absolute(at(-86_000)..at(0)),
        Window::calendar(CalendarWindow::SinceMidnight),
        Window::calendar(CalendarWindow::ThisMonth),
        Window::calendar(CalendarWindow::Day(1)),
        Window::calendar(CalendarWindow::Day(-1)),
        Window::calendar(CalendarWindow::Month(-1)),
        Window::calendar(CalendarWindow::Period(today)),
        Window::Calendar {
            window: CalendarWindow::Period(today),
            zone: Some(ZoneName::new("Asia/Kolkata")),
        },
        Window::Calendar {
            window: CalendarWindow::Day(-1),
            zone: Some(ZoneName::new("America/New_York")),
        },
        Window::Calendar {
            window: CalendarWindow::Day(0),
            zone: Some(ZoneName::new("Not/AZone")),
        },
    ];
    for (id, spec) in ids.iter().zip(specs) {
        let mut aggs = vec![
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
        match &spec.kind {
            Kind::State {
                values: StateValues::Named(_),
            } => aggs.push(Aggregate::TimeInState(Value::State(1))),
            Kind::State { .. } => aggs.push(Aggregate::TimeInState(Value::Bool(true))),
            _ => {}
        }
        let live = match r.live(*id) {
            Ok(Live::Value(mut v)) => {
                if let Some(now) = cmp.since_receipt
                    && spec.timing == Timing::Observed
                {
                    let limit = r.series(*id).unwrap().staleness;
                    v.stale =
                        limit.is_some_and(|s| now.0 - v.fact.received_at.0 > s.as_nanos() as i64);
                }
                v.fact = clean(v.fact);
                format!("{v:?}")
            }
            other => format!("{other:?}"),
        };
        out.push(format!("{id} live {live}"));
        for w in &windows {
            for a in &aggs {
                out.push(format!(
                    "{id} {w:?} {a:?} {:?}",
                    r.window(*id, w.clone(), a.clone())
                ));
            }
        }
        for res in [
            Resolution::Auto { max_points: 4 },
            Resolution::Auto { max_points: 2_000 },
            Resolution::Step(Duration::from_secs(300)),
            Resolution::Step(Duration::from_secs(7)),
        ] {
            let got = match r.buckets(*id, at(-7_230)..at(3_600), res) {
                Ok(ChartData::Facts(fs)) => {
                    format!("{:?}", fs.into_iter().map(clean).collect::<Vec<_>>())
                }
                other => format!("{other:?}"),
            };
            out.push(format!("{id} buckets {res:?} {got}"));
        }
        out.push(format!(
            "{id} month {:?}",
            r.calendar(*id, CalendarPeriod::Month { year, month }, Aggregate::Count)
        ));
    }
    out
}

/// A history on a store: the series ids and the results of every query at the middle and at the end.
fn run(
    s: &Store,
    clock: &ManualClock,
    case: &Case,
    history: &[Step],
    reader: impl Fn() -> Reader,
) -> (Vec<SeriesId>, Vec<String>) {
    let specs = specs();
    let ids: Vec<SeriesId> = specs
        .iter()
        .map(|spec| block_on(s.define_series(spec.clone())).unwrap())
        .collect();
    // A reset ceiling the log cannot keep exactly is refused on both backends (Q-142).
    let off_grid = number(counter())
        .name("w/c/off-grid")
        .counter(CounterRules::new(None, 0.333_333_5));
    let mut out = vec![format!(
        "off-grid {:?}",
        block_on(s.define_series(off_grid))
    )];
    let cmp = Compare {
        wall_back: history.iter().any(|s| matches!(s, Step::WallBack(_))),
        since_receipt: None,
    };
    for (k, step) in history.iter().enumerate() {
        match step {
            Step::Emit(rs, revise) => {
                let readings: Vec<Reading> = rs
                    .iter()
                    .map(|(i, t, v, q, c)| reading(case, ids[*i], &specs[*i], *t, *v, *q, *c))
                    .collect();
                let intent = if *revise {
                    Intent::Revise
                } else {
                    Intent::Normal
                };
                let ack = block_on(s.emit_with(&readings, intent)).unwrap();
                out.push(format!("emit {}", ack.recorded()));
            }
            Step::Advance(secs) => clock.advance(Duration::from_secs(*secs)),
            Step::WallBack(secs) => clock.jump_wall(Span::from_secs(-(*secs as i64))),
            Step::SiteZone(z, t) => {
                block_on(s.set_site_zone(&ZoneName::new(ZONES[*z]), case.at(*t))).unwrap();
            }
        }
        if k == history.len() / 2 {
            out.extend(queries(&reader(), case, &ids, &specs, cmp));
        }
    }
    out.extend(queries(&reader(), case, &ids, &specs, cmp));
    (ids, out)
}

fn next() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::SeqCst)
}

#[test]
fn durable_results_equal_the_model_s() {
    // Each case opens a durable store and runs some thousands of queries on each backend: an eighth of the
    // configured cases, at most 1,000, keeps the deep runs inside their time limit (`.github/workflows/ci.yml`, the
    // `deep` job).
    let cases = (ProptestConfig::default().cases / 8).clamp(16, 1_000);
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner
        .run(&(0..STARTS.len(), steps()), |(start, history)| {
            let case = Case::of(start);
            let n = next();
            let m_clock = ManualClock::new(case.base);
            let model = block_on(Store::open(
                StoreConfig::new(format!("kvik-test/windows/{n}"), case.zone)
                    .create_if_missing(true)
                    .backend(Backend::Model)
                    .env(Env::test(m_clock.clone())),
            ))
            .unwrap();
            let d_clock = ManualClock::new(case.base);
            let mut env = Env::test(d_clock.clone());
            env.fs = Arc::new(MemFs::new());
            let dir = format!("windows/{n}");
            let mut log = LogConfig::default();
            log.segment_size = 16 << 20;
            log.min_sync_interval = Duration::ZERO;
            let durable = block_on(Store::open(
                StoreConfig::new(&dir, case.zone)
                    .create_if_missing(true)
                    .env(env.clone())
                    .log(log),
            ))
            .unwrap();
            let (m_ids, m) = run(&model, &m_clock, &case, &history, || model.reader());
            let (ids, d) = run(&durable, &d_clock, &case, &history, || durable.reader());
            prop_assert_eq!(&m_ids, &ids);
            prop_assert_eq!(m.len(), d.len());
            for (a, b) in m.iter().zip(&d) {
                prop_assert_eq!(a, b);
            }
            // A reader process gives the same results; the live staleness of an observed series it counts from
            // the commit time (Q-140), checked against the model's live-state fact. Its window clock starts at its own
            // open, so it is compared only where the wall clock never stepped back (its `now` is then the wall clock).
            if !history.iter().any(|s| matches!(s, Step::WallBack(_))) {
                let process = Reader::open(ReaderConfig::new(&dir).env(env.clone())).unwrap();
                let cmp = Compare {
                    wall_back: false,
                    since_receipt: None,
                };
                let model_cmp = Compare {
                    since_receipt: Some(d_clock.wall()),
                    ..cmp
                };
                let want = queries(&model.reader(), &case, &ids, &specs(), model_cmp);
                let got = queries(&process, &case, &ids, &specs(), cmp);
                prop_assert_eq!(want.len(), got.len());
                for (a, b) in want.iter().zip(&got) {
                    prop_assert_eq!(a, b);
                }
            }
            block_on(durable.shutdown()).unwrap();
            block_on(model.shutdown()).unwrap();
            Ok(())
        })
        .unwrap();
}

/// A manual clock that, once armed with `(n, d)`, steps both readings by `d` right after the `n`th read of either
/// from then on: a step landing between two reads, as a `ManualClock::advance` on another thread can.
#[derive(Debug)]
struct StepAfterRead {
    clock: ManualClock,
    armed: Mutex<Option<(u32, Duration)>>,
}

impl StepAfterRead {
    fn then_step<T>(&self, read: T) -> T {
        let mut armed = self.armed.lock().unwrap();
        if let Some((n, d)) = armed.as_mut() {
            *n -= 1;
            if *n == 0 {
                self.clock.advance(*d);
                *armed = None;
            }
        }
        read
    }
}

impl Clock for StepAfterRead {
    fn wall(&self) -> Timestamp {
        self.then_step(self.clock.wall())
    }
    fn monotonic(&self) -> Monotonic {
        self.then_step(Clock::monotonic(&self.clock))
    }
    fn synchronised(&self) -> bool {
        true
    }
}

/// The 3,932 s gap of a deep run's counterexample: the window clock (spec §6 `now`) counted a step of both clocks
/// twice when the step fell between its reads of the monotonic and the wall clock.
#[test]
fn a_clock_step_between_any_two_clock_reads_moves_now_once_as_on_the_model() {
    let case = Case::of(3);
    let step = Duration::from_secs(3_932);
    for n in 1..=24 {
        let stepped = Arc::new(StepAfterRead {
            clock: ManualClock::new(case.base),
            armed: Mutex::new(None),
        });
        let mut env = Env::test(ManualClock::new(case.base));
        env.clock = stepped.clone();
        env.fs = Arc::new(MemFs::new());
        env.background_timers = false;
        let durable = block_on(Store::open(
            StoreConfig::new(format!("windows/stepped-{n}"), case.zone)
                .create_if_missing(true)
                .env(env),
        ))
        .unwrap();
        let m_clock = ManualClock::new(case.base);
        let model = block_on(Store::open(
            StoreConfig::new(format!("kvik-test/windows/stepped-{}", next()), case.zone)
                .create_if_missing(true)
                .backend(Backend::Model)
                .env(Env::test(m_clock.clone())),
        ))
        .unwrap();
        let d = block_on(durable.define_series(number(gauge()).name("w/g/stepped"))).unwrap();
        let m = block_on(model.define_series(number(gauge()).name("w/g/stepped"))).unwrap();
        // A step during a read may outlive its cut; the read is then asked again.
        let span = |s: &Store, id| loop {
            match s
                .reader()
                .window(id, Window::rolling(Duration::from_secs(60)), Aggregate::Avg)
            {
                Err(QueryError::CutExpired) => continue,
                w => break w.map(|w| (w.from, w.to)).unwrap(),
            }
        };
        span(&durable, d);
        *stepped.armed.lock().unwrap() = Some((n, step));
        m_clock.advance(step);
        for _ in 0..3 {
            span(&durable, d);
        }
        assert!(stepped.armed.lock().unwrap().is_none(), "read {n}: no step");
        assert_eq!(span(&durable, d), span(&model, m), "step after read {n}");
        assert_eq!(span(&durable, d).1, case.at(3_932), "step after read {n}");
        block_on(durable.shutdown()).unwrap();
        block_on(model.shutdown()).unwrap();
    }
}

#[test]
fn a_reader_process_answers_after_shutdown_and_power_loss() {
    let clock = ManualClock::new(start());
    let mut env = Env::test(clock.clone());
    let fs = Arc::new(MemFs::new());
    let boot = Arc::new(kvik::env::FixedBootId::new(Some([1; 16])));
    env.fs = fs.clone();
    env.boot = boot.clone();
    let config = || {
        let mut log = LogConfig::default();
        log.segment_size = 16 << 20;
        StoreConfig::new("windows/process", "Europe/London")
            .create_if_missing(true)
            .env(env.clone())
            .log(log)
    };
    let s = block_on(Store::open(config())).unwrap();
    let g = block_on(
        s.define_series(
            number(gauge())
                .name("w/g/power")
                .expected_interval(Duration::from_secs(1))
                .staleness(Duration::from_secs(3)),
        ),
    )
    .unwrap();
    let readings: Vec<Reading> = [(-10, 100.0), (-2, 200.0)]
        .iter()
        .map(|(t, v)| Reading::new(g, at(*t), Value::F64(*v)))
        .collect();
    block_on(s.emit(&readings)).unwrap();
    let process = Reader::open(ReaderConfig::new("windows/process").env(env.clone())).unwrap();
    let avg = |r: &Reader| {
        r.window(g, Window::absolute(at(-20)..at(0)), Aggregate::Avg)
            .unwrap()
    };
    let stale = |r: &Reader| match r.live(g).unwrap() {
        Live::Value(v) => (v.fact.number(), v.stale),
        other => panic!("{other:?}"),
    };
    let want = avg(&s.reader());
    // Held for S = 3 s: 100 from -10 s to -7 s, 200 from -2 s to 0 s.
    assert_eq!(want.number(), Some((300.0 + 400.0) / 5.0));
    assert_eq!(want.coverage, Duration::from_secs(5));
    assert_eq!(avg(&process), want);
    clock.advance(Duration::from_secs(2));
    // Received at 0 s, with S = 3 s: 2 s old in either process (Q-140), though stamped 4 s ago.
    assert_eq!(stale(&s.reader()), (Some(200.0), false));
    assert_eq!(stale(&process), (Some(200.0), false));
    // After a shutdown the reader keeps answering.
    block_on(s.shutdown()).unwrap();
    assert_eq!(avg(&process), want);
    // A store opened again has no commit instant either until its next commit: 4 s since the receipt.
    let s = block_on(Store::open(config())).unwrap();
    clock.advance(Duration::from_secs(2));
    assert_eq!(stale(&s.reader()), (Some(200.0), true));
    assert_eq!(stale(&process), (Some(200.0), true));
    // Received at 4 s.
    block_on(s.emit(&[Reading::new(g, at(-1), Value::F64(300.0))])).unwrap();
    assert_eq!(stale(&s.reader()), (Some(300.0), false));
    clock.advance(Duration::from_secs(3));
    // A power loss keeps what was acknowledged: after the next start's recovery, a reader process answers from
    // it, as does the writer's own reader, both at 7 s, not more than S since the receipt.
    fs.crash_after(0);
    drop(s);
    fs.power_loss();
    boot.set(Some([2; 16]));
    let s = block_on(Store::open(config())).unwrap();
    let after = Reader::open(ReaderConfig::new("windows/process").env(env.clone())).unwrap();
    for r in [&after, &s.reader()] {
        let w = r
            .window(g, Window::absolute(at(-20)..at(0)), Aggregate::Count)
            .unwrap();
        assert_eq!(w.number(), Some(3.0));
        assert_eq!(stale(r), (Some(300.0), false));
    }
    clock.advance(Duration::from_nanos(1));
    assert_eq!(stale(&after), (Some(300.0), true));
    assert_eq!(stale(&s.reader()), (Some(300.0), true));
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_commit_nobody_awaits_refreshes_live_staleness() {
    let clock = ManualClock::new(start());
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(MemFs::new());
    let mut log = LogConfig::default();
    log.segment_size = 16 << 20;
    let s = block_on(Store::open(
        StoreConfig::new("windows/unawaited", "Europe/London")
            .create_if_missing(true)
            .env(env)
            .log(log),
    ))
    .unwrap();
    let g = block_on(
        s.define_series(
            number(gauge())
                .name("w/g/unawaited")
                .expected_interval(Duration::from_secs(1))
                .staleness(Duration::from_secs(3)),
        ),
    )
    .unwrap();
    // Its acknowledgement is dropped unawaited; the commit still refreshes live staleness once the log acknowledges
    // it. The wall clock then jumps 10 s: stale by its commit time, fresh on the monotonic clock since the commit.
    drop(
        s.try_emit(&[Reading::new(g, at(-10), Value::F64(1.0))])
            .unwrap(),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut jumped = false;
    loop {
        match s.reader().live(g).unwrap() {
            Live::Value(v) if jumped && !v.stale => {
                assert_eq!(v.fact.number(), Some(1.0));
                break;
            }
            Live::Value(_) if !jumped => {
                clock.jump_wall(Span::from_secs(10));
                jumped = true;
                continue;
            }
            _ => {}
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the commit did not refresh live staleness"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    block_on(s.shutdown()).unwrap();
}

#[test]
fn buckets_carry_a_counters_increase_resets_and_regressions_and_a_gauges_sum() {
    for backend in [Backend::Model, Backend::Durable] {
        let clock = ManualClock::new(at(600));
        let mut env = Env::test(clock.clone());
        env.fs = Arc::new(MemFs::new());
        let s = block_on(Store::open(
            StoreConfig::new(format!("windows/fields-{}", next()), "Europe/London")
                .create_if_missing(true)
                .backend(backend)
                .env(env),
        ))
        .unwrap();
        let c = block_on(s.define_series(number(counter()).name("w/c/energy"))).unwrap();
        let g = block_on(s.define_series(number(gauge()).name("w/g/power"))).unwrap();
        // 100 → 150 → 5 is a reset (below a tenth), 5 → 4 a regression, 4 → 10 a rise: 50 + 5 + 6.
        let mut readings: Vec<Reading> = [100.0, 150.0, 5.0, 4.0, 10.0]
            .iter()
            .enumerate()
            .map(|(k, v)| Reading::new(c, at(k as i64), Value::F64(*v)))
            .collect();
        readings.extend((1..=3).map(|k| Reading::new(g, at(k), Value::F64(k as f64))));
        block_on(s.emit(&readings)).unwrap();
        let r = s.reader();
        let only = |id| match r
            .buckets(id, at(0)..at(60), Resolution::Step(Duration::from_secs(60)))
            .unwrap()
        {
            ChartData::Buckets { buckets, .. } => buckets.into_iter().next().unwrap(),
            other => panic!("{other:?}"),
        };
        let b = only(c);
        assert_eq!(
            (b.increase, b.resets, b.regressions, b.sum),
            (Some(61.0), Some(1), Some(1), None),
            "{backend:?}"
        );
        let b = only(g);
        assert_eq!(
            (b.sum, b.increase, b.resets, b.regressions),
            (Some(6.0), None, None, None),
            "{backend:?}"
        );
        block_on(s.shutdown()).unwrap();
    }
}

#[test]
fn many_series_calls_equal_one_call_per_series_and_the_model() {
    let mut shown: Vec<Vec<String>> = Vec::new();
    for backend in [Backend::Model, Backend::Durable] {
        let mut out = Vec::new();
        let clock = ManualClock::new(at(600));
        let mut env = Env::test(clock.clone());
        env.fs = Arc::new(MemFs::new());
        let s = block_on(Store::open(
            StoreConfig::new(format!("windows/many-{}", next()), "Europe/London")
                .create_if_missing(true)
                .backend(backend)
                .env(env),
        ))
        .unwrap();
        let c = block_on(s.define_series(number(counter()).name("w/c/energy"))).unwrap();
        let g = block_on(s.define_series(number(gauge()).name("w/g/power"))).unwrap();
        let i = block_on(s.define_series(number(interval(4, 0)).name("w/i/use"))).unwrap();
        // Its reading before the ranges lies further back than the first span searched for it; a counter's step from
        // it is credited whatever the staleness limit.
        let o = block_on(s.define_series(number(counter()).name("w/c/old"))).unwrap();
        let mut readings: Vec<Reading> = (0..40)
            .map(|k| Reading::new(c, at(k * 3), Value::F64((k * k % 50) as f64)))
            .collect();
        readings.extend((0..30).map(|k| Reading::new(g, at(k * 5 + 1), Value::F64(k as f64))));
        readings.extend((0..20).map(|k| Reading::new(i, at(k * 4), Value::F64(1.0 + k as f64))));
        readings.push(Reading::new(o, at(-9_000), Value::F64(100.0)));
        readings.extend(
            (0..10).map(|k| Reading::new(o, at(k * 10 + 10), Value::F64(110.0 + k as f64))),
        );
        let ack = block_on(s.emit(&readings)).unwrap();
        assert_eq!(ack.refused().count(), 0, "{backend:?}");
        clock.advance(Duration::from_secs(30));
        let r = s.reader();
        let ids = [g, c, i, o, g];
        // The second range starts inside an interval, whose reading before the range reaches into it.
        for range in [at(-20)..at(130), at(2)..at(130)] {
            for res in [
                Resolution::Auto { max_points: 3 },
                Resolution::Auto { max_points: 35 },
                Resolution::Auto { max_points: 2_000 },
                Resolution::Step(Duration::from_secs(7)),
            ] {
                let each: Vec<String> = ids
                    .iter()
                    .map(|id| format!("{:?}", r.buckets(*id, range.clone(), res).unwrap()))
                    .collect();
                let many: Vec<String> = r
                    .buckets_of(&ids, range.clone(), res)
                    .unwrap()
                    .iter()
                    .map(|c| format!("{c:?}"))
                    .collect();
                assert_eq!(many, each, "{backend:?} {res:?}");
                out.extend(many.into_iter().filter(|c| c.starts_with("Buckets")));
            }
        }
        let w = Window::rolling(Duration::from_secs(100));
        for a in [Aggregate::Last, Aggregate::Max, Aggregate::Count] {
            let each: Vec<String> = ids
                .iter()
                .map(|id| format!("{:?}", r.window(*id, w.clone(), a.clone()).unwrap()))
                .collect();
            let many: Vec<String> = r
                .window_of(&ids, w.clone(), a.clone())
                .unwrap()
                .iter()
                .map(|x| format!("{x:?}"))
                .collect();
            assert_eq!(many, each, "{backend:?} {a:?}");
            out.extend(many);
        }
        // Refused on an interval series alone, so refused for the call.
        assert!(r.window_of(&[g, i], w.clone(), Aggregate::Avg).is_err());
        let range = at(-20)..at(130);
        let mut each: Vec<_> = [c, g, i]
            .iter()
            .flat_map(|id| r.facts(*id, range.clone(), kvik::View::Current).unwrap())
            .map(Result::unwrap)
            .collect();
        each.sort_by_key(|f| (f.t, f.series, f.position));
        let many: Vec<_> = r
            .facts_of(&[i, c, g, c], range.clone(), kvik::View::Current)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(many, each, "{backend:?}");
        assert!(
            r.buckets_of(
                &[g, SeriesId(9_999)],
                range.clone(),
                Resolution::Auto { max_points: 3 }
            )
            .is_err()
        );
        // Of several failing ids the call fails as the least id fails alone, whatever order they come in. Two
        // unknown ids fail alike; an unknown id after a series that fails on its own does not decide the error.
        let (low, high) = (SeriesId(9_998), SeriesId(9_999));
        let res = Resolution::Auto { max_points: 3 };
        let view = kvik::View::Current;
        let unknown = format!("{:?}", QueryError::UnknownSeries);
        for ids in [[high, low], [low, high]] {
            let got = r.buckets_of(&ids, range.clone(), res).unwrap_err();
            assert_eq!(format!("{got:?}"), unknown, "{backend:?} {ids:?}");
            let got = r.window_of(&ids, w.clone(), Aggregate::Last).unwrap_err();
            assert_eq!(format!("{got:?}"), unknown, "{backend:?} {ids:?}");
            let got = r.facts_of(&ids, range.clone(), view).err().unwrap();
            assert_eq!(format!("{got:?}"), unknown, "{backend:?} {ids:?}");
        }
        let inverted = at(130)..at(-20);
        let alone = format!("{:?}", r.buckets(g, inverted.clone(), res).unwrap_err());
        assert_ne!(alone, unknown, "{backend:?}");
        let alone_window = format!("{:?}", r.window(i, w.clone(), Aggregate::Avg).unwrap_err());
        assert_ne!(alone_window, unknown, "{backend:?}");
        for ids in [[high, g], [g, high]] {
            let got = r.buckets_of(&ids, inverted.clone(), res).unwrap_err();
            assert_eq!(format!("{got:?}"), alone, "{backend:?} {ids:?}");
        }
        for ids in [[high, i], [i, high]] {
            let got = r.window_of(&ids, w.clone(), Aggregate::Avg).unwrap_err();
            assert_eq!(format!("{got:?}"), alone_window, "{backend:?} {ids:?}");
        }
        block_on(s.shutdown()).unwrap();
        shown.push(out);
    }
    assert_eq!(shown[0], shown[1], "the durable backend against the model");
}
