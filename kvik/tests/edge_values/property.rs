//! Generated calls with values biased to the edges of their types, made on a store of each backend.

use std::fmt::Debug;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use kvik::env::ManualClock;
use kvik::{
    Aggregate, CalendarPeriod, CalendarWindow, ChangedAtKind, CounterRules, DefineError, EmitError,
    Health, Intent, IntervalLength, Kind, LocalDate, Outcome, ParameterChange, Position, Quality,
    QueryError, Reading, Resolution, RetentionClass, SeriesId, SeriesSpec, Span, StateValues,
    Store, TimeSource, Timestamp, Timing, Value, ValueType, View, Window, ZoneName,
};
use proptest::prelude::*;

use crate::common::{BACKENDS, block_on, config_on, forget_env, start};

const MINUTE: i64 = 60_000_000_000;
const QUARTER: i64 = 15 * MINUTE;
const DAY: i64 = 96 * QUARTER;
const YEAR: i64 = 365 * DAY;
const NAMES: [&str; 3] = ["p/x/a", "p/x/b", "p/x/c"];
/// The most buckets a generated chart asks for, unless it asks for more than the limit.
const BUCKETS: i128 = 200;

pub fn edge_i64() -> impl Strategy<Value = i64> {
    let edges = vec![
        0,
        1,
        -1,
        i64::MIN,
        i64::MIN + 1,
        i64::MAX,
        i64::MAX - 1,
        i64::MIN + MINUTE,
        i64::MIN + QUARTER,
        i64::MIN + DAY,
        i64::MAX - MINUTE,
        i64::MAX - QUARTER,
        i64::MAX - DAY,
        i64::MIN / MINUTE * MINUTE,
        i64::MAX / MINUTE * MINUTE,
        i64::MIN / DAY * DAY,
        i64::MAX / DAY * DAY,
        97 * YEAR,
        -97 * YEAR,
        146 * YEAR,
        -146 * YEAR,
        292 * YEAR,
        -292 * YEAR,
    ];
    prop_oneof![
        3 => prop::sample::select(edges),
        2 => (-600i64..600).prop_map(|s| start().0 + s * 1_000_000_000),
        1 => (-3i64..3, 0i64..DAY).prop_map(|(d, n)| start().0 + d * DAY + n),
        1 => (0i64..3 * DAY).prop_map(|n| i64::MIN + n),
        1 => (0i64..3 * DAY).prop_map(|n| i64::MAX - n),
    ]
}

/// An offset from `now`.
fn edge_span() -> impl Strategy<Value = Span> {
    prop_oneof![
        2 => edge_i64(),
        1 => (-3_600i64..3_600).prop_map(|s| s * 1_000_000_000),
        // To either end of time from the start, and a step past it.
        1 => (0i64..3).prop_map(|k| i64::MAX - start().0 - 1 + k),
    ]
    .prop_map(Span)
}

pub fn edge_duration() -> impl Strategy<Value = Duration> {
    const MOST: u64 = i64::MAX as u64;
    let edges = vec![
        Duration::ZERO,
        Duration::from_nanos(1),
        Duration::from_nanos(MOST / 3),
        Duration::from_nanos(MOST / 3 + 1),
        Duration::from_nanos(MOST / 2),
        Duration::from_nanos(MOST / 2 + 1),
        Duration::from_nanos(MOST),
        Duration::from_nanos(MOST + 1),
        Duration::MAX,
    ];
    prop_oneof![
        1 => prop::sample::select(edges),
        1 => prop::sample::select(vec![1u64, 5, 60, 900, 3_600, 86_400]).prop_map(Duration::from_secs),
    ]
}

fn edge_f64() -> impl Strategy<Value = f64> {
    prop_oneof![
        prop::sample::select(vec![
            0.0,
            -0.0,
            1.0,
            -1.0,
            f64::MIN_POSITIVE,
            5e-324,
            f64::MAX,
            f64::MIN,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ]),
        (0i32..100).prop_map(f64::from),
    ]
}

fn kind() -> impl Strategy<Value = Kind> {
    let value = ValueType::F64;
    let named = |n: &[&str]| Kind::State {
        values: StateValues::Named(n.iter().map(ToString::to_string).collect()),
    };
    prop_oneof![
        4 => Just(Kind::Gauge { value }),
        3 => Just(Kind::Counter { value }),
        1 => Just(Kind::State { values: StateValues::Bool }),
        1 => prop::sample::select(vec![
            named(&["on", "off"]),
            named(&[]),
            named(&["on", "on"]),
        ]),
        1 => Just(Kind::Text),
        3 => (edge_duration(), prop_oneof![3 => Just(Duration::ZERO), 1 => edge_duration()])
            .prop_map(move |(d, phase)| Kind::Interval {
                value,
                length: IntervalLength::Fixed { d, phase },
            }),
    ]
}

fn retention() -> impl Strategy<Value = RetentionClass> {
    prop_oneof![
        2 => Just(RetentionClass::LongTerm),
        1 => edge_duration().prop_map(|period| RetentionClass::Diagnostic { period }),
    ]
}

fn rules() -> impl Strategy<Value = CounterRules> {
    let ceilings = vec![0.0, 1.0, 0.1, 0.5, 1e-6, 1e-7, -0.1, 1.5, f64::NAN];
    (prop::option::of(edge_f64()), prop::sample::select(ceilings))
        .prop_map(|(w, c)| CounterRules::new(w, c))
}

fn seldom<S: Strategy>(s: S) -> impl Strategy<Value = Option<S::Value>>
where
    S::Value: Clone,
{
    prop::option::weighted(0.35, s)
}

fn spec() -> impl Strategy<Value = SeriesSpec> {
    let timing = prop_oneof![
        4 => Just((Timing::Observed, None)),
        1 => Just((Timing::Observed, Some(ChangedAtKind::Time))),
        1 => Just((Timing::Observed, Some(ChangedAtKind::Version))),
        1 => Just((Timing::Scheduled, None)),
        1 => Just((Timing::Forecast, Some(ChangedAtKind::Time))),
    ];
    (
        prop::sample::select(NAMES.to_vec()),
        kind(),
        seldom(edge_duration()),
        seldom(edge_duration()),
        seldom(edge_duration()),
        prop::option::weighted(0.2, rules()),
        retention(),
        timing,
        prop::bool::weighted(0.1),
    )
        .prop_map(
            |(name, kind, every, limit, bound, counter, retention, (timing, versioned), roc)| {
                let mut s = SeriesSpec::new(name, kind, "u");
                s.expected_interval = every;
                s.staleness = limit;
                s.lateness_bound = bound;
                s.counter = counter.filter(|_| matches!(s.kind, Kind::Counter { .. }));
                s.retention = retention;
                s.timing = timing;
                s.versioned = versioned;
                s.record_on_change = roc;
                s
            },
        )
}

/// A reading before its series is known: `fits` gives it the value type, phase and `changed_at` its series asks for.
#[derive(Clone, Debug)]
pub struct Draft {
    series: prop::sample::Index,
    t: i64,
    x: f64,
    fits: bool,
    changed_at: u64,
    quality: Quality,
    host: bool,
}

fn draft() -> impl Strategy<Value = Draft> {
    let most = i64::MAX as u64;
    (
        any::<prop::sample::Index>(),
        edge_i64(),
        edge_f64(),
        prop::bool::weighted(0.9),
        prop::sample::select(vec![0, 1, most, most + 1, u64::MAX]),
        prop_oneof![4 => Just(Quality::Good), 1 => Just(Quality::Suspect), 1 => Just(Quality::Bad)],
        prop::bool::weighted(0.2),
    )
        .prop_map(|(series, t, x, fits, changed_at, quality, host)| Draft {
            series,
            t,
            x,
            fits,
            changed_at,
            quality,
            host,
        })
}

impl Draft {
    fn reading(&self, known: &[(SeriesId, SeriesSpec)]) -> Reading {
        let mut t = self.t;
        let (id, value) = if known.is_empty() {
            (SeriesId(1), Value::F64(self.x))
        } else {
            let (id, spec) = self.series.get(known);
            if self.fits
                && let Kind::Interval {
                    length: IntervalLength::Fixed { d, phase },
                    ..
                } = spec.kind
            {
                let (d, phase) = (d.as_nanos() as i128, phase.as_nanos() as i128);
                let start = (i128::from(t) - phase).div_euclid(d) * d + phase;
                t = i64::try_from(start).unwrap_or(t);
            }
            let value = match (&spec.kind, self.fits) {
                (
                    Kind::State {
                        values: StateValues::Bool,
                    },
                    true,
                ) => Value::Bool(self.x > 0.0),
                (Kind::State { .. }, _) => Value::State(if self.fits {
                    u16::from(self.x > 0.0)
                } else {
                    u16::MAX
                }),
                (Kind::Text, true) => Value::Text(self.x.to_string()),
                _ => Value::F64(self.x),
            };
            (*id, value)
        };
        let versioned = known.iter().any(|(i, s)| *i == id && s.versioned.is_some());
        let mut r = Reading::new(id, Timestamp(t), value).with_quality(self.quality);
        r.changed_at = (versioned == self.fits).then_some(self.changed_at);
        if self.host {
            r.source = TimeSource::Host;
        }
        r
    }
}

#[derive(Clone, Debug)]
pub enum Emit {
    Normal,
    Revise,
    Try,
}

#[derive(Clone, Debug)]
pub enum Read {
    Live,
    Series,
    At(i64, View),
    Facts(i64, i64, View),
    Window(Window, Aggregate),
    Auto(i64, i64, usize),
    Step(i64, i64, Duration),
    Interval(i64),
}

#[derive(Clone, Debug)]
pub enum Step {
    Define(SeriesSpec),
    Change(prop::sample::Index, i64, ParameterChange),
    Retire(prop::sample::Index, i64),
    Zone(&'static str, i64),
    Emit(Vec<Draft>, Emit),
    Advance(Duration),
    Read(prop::sample::Index, Read),
}

fn change() -> impl Strategy<Value = ParameterChange> {
    (
        seldom(edge_duration()),
        prop::option::weighted(0.1, edge_duration()),
        seldom(edge_duration()),
        prop::option::weighted(0.1, rules()),
        seldom(retention()),
    )
        .prop_map(|(every, limit, bound, counter, retention)| {
            let mut c = ParameterChange::default();
            c.expected_interval = every;
            c.staleness = limit;
            c.lateness_bound = bound;
            c.counter = counter;
            c.retention = retention;
            c
        })
}

fn view() -> impl Strategy<Value = View> {
    let position = (
        prop::sample::select(vec![0, 1, u32::MAX]),
        prop::sample::select(vec![0, 1, 3, u64::MAX]),
    );
    prop_oneof![
        Just(View::Current),
        Just(View::History),
        position.prop_map(|(g, s)| View::AsOf(Position::new(g, s))),
        edge_i64().prop_map(|t| View::AsOfTime(Timestamp(t))),
    ]
}

fn aggregate() -> impl Strategy<Value = Aggregate> {
    prop::sample::select(vec![
        Aggregate::Avg,
        Aggregate::Sum,
        Aggregate::Integral,
        Aggregate::Min,
        Aggregate::Max,
        Aggregate::Count,
        Aggregate::Increase,
        Aggregate::Rate,
        Aggregate::Last,
        Aggregate::TimeInState(Value::Bool(true)),
        Aggregate::TimeInState(Value::State(0)),
        Aggregate::TimeInState(Value::State(u16::MAX)),
    ])
}

fn calendar() -> impl Strategy<Value = CalendarWindow> {
    let k = || prop::sample::select(vec![0, 1, -1, 1_200, 100_000, i32::MIN, i32::MAX]);
    let year = || {
        prop::sample::select(vec![
            2026,
            1677,
            1678,
            2261,
            2262,
            0,
            9999,
            i16::MIN,
            i16::MAX,
        ])
    };
    prop_oneof![
        Just(CalendarWindow::SinceMidnight),
        Just(CalendarWindow::ThisMonth),
        k().prop_map(CalendarWindow::Day),
        k().prop_map(CalendarWindow::Month),
        (
            year(),
            prop::sample::select(vec![0u8, 1, 4, 9, 12, 13, u8::MAX])
        )
            .prop_map(
                |(year, month)| CalendarWindow::Period(CalendarPeriod::Month { year, month })
            ),
        (
            year(),
            prop::sample::select(vec![0u8, 1, 4, 9, 12, u8::MAX]),
            prop::sample::select(vec![0u8, 1, 5, 11, 12, 21, 22, 31, u8::MAX])
        )
            .prop_map(|(y, m, d)| {
                CalendarWindow::Period(CalendarPeriod::Day(LocalDate::new(y, m, d)))
            }),
    ]
}

fn window() -> impl Strategy<Value = Window> {
    let zone = prop::option::weighted(
        0.3,
        prop::sample::select(vec!["UTC", "Pacific/Auckland", "No/Where"]),
    );
    prop_oneof![
        2 => (edge_span(), edge_span()).prop_map(|(a, b)| Window::between(a, b)),
        2 => (edge_i64(), edge_i64())
            .prop_map(|(a, b)| Window::absolute(Timestamp(a)..Timestamp(b))),
        1 => (edge_i64(), edge_i64())
            .prop_map(|(a, b)| Window::absolute(Timestamp(a.min(b))..Timestamp(a.max(b)))),
        2 => (calendar(), zone).prop_map(|(window, zone)| Window::Calendar {
            window,
            zone: zone.map(ZoneName::from),
        }),
    ]
}

fn read() -> impl Strategy<Value = Read> {
    let range = || {
        prop_oneof![
            1 => (edge_i64(), edge_i64()),
            4 => (edge_i64(), edge_i64()).prop_map(|(a, b)| (a.min(b), a.max(b))),
        ]
    };
    prop_oneof![
        1 => Just(Read::Live),
        1 => Just(Read::Series),
        2 => (edge_i64(), view()).prop_map(|(t, v)| Read::At(t, v)),
        2 => (range(), view()).prop_map(|((a, b), v)| Read::Facts(a, b, v)),
        5 => (window(), aggregate()).prop_map(|(w, a)| Read::Window(w, a)),
        2 => (range(), prop::sample::select(vec![0, 1, 2, 100, usize::MAX]))
            .prop_map(|((a, b), n)| Read::Auto(a, b, n)),
        2 => (range(), edge_duration()).prop_map(|((a, b), d)| Read::Step(a, b, d)),
        1 => edge_i64().prop_map(Read::Interval),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    let series = any::<prop::sample::Index>;
    let how = prop_oneof![3 => Just(Emit::Normal), 1 => Just(Emit::Revise), 1 => Just(Emit::Try)];
    prop_oneof![
        4 => spec().prop_map(Step::Define),
        1 => (series(), edge_i64(), change()).prop_map(|(s, t, c)| Step::Change(s, t, c)),
        1 => (series(), change()).prop_map(|(s, c)| Step::Change(s, i64::MIN, c)),
        1 => (series(), edge_i64()).prop_map(|(s, t)| Step::Retire(s, t)),
        1 => (prop::sample::select(vec!["UTC", "Pacific/Auckland", "No/Where"]), edge_i64())
            .prop_map(|(z, t)| Step::Zone(z, t)),
        6 => (prop::collection::vec(draft(), 1..6), how).prop_map(|(d, h)| Step::Emit(d, h)),
        1 => (0u64..900).prop_map(|s| Step::Advance(Duration::from_secs(s))),
        8 => (series(), read()).prop_map(|(s, r)| Step::Read(s, r)),
    ]
}

/// A definition every store takes: the values at the edges come after it.
fn ordinary() -> impl Strategy<Value = SeriesSpec> {
    let value = ValueType::F64;
    let of = |secs| Kind::Interval {
        value,
        length: IntervalLength::Fixed {
            d: Duration::from_secs(secs),
            phase: Duration::ZERO,
        },
    };
    let kinds = vec![
        Kind::Gauge { value },
        Kind::Counter { value },
        of(5),
        of(3_600),
        Kind::State {
            values: StateValues::Bool,
        },
    ];
    (prop::sample::select(kinds), 0..4, 0..4).prop_map(|(kind, timing, every)| {
        let mut s = SeriesSpec::new("p/x/first", kind, "u");
        (s.timing, s.versioned) = match timing {
            0 | 1 => (Timing::Observed, None),
            2 => (Timing::Scheduled, None),
            _ => (Timing::Forecast, Some(ChangedAtKind::Time)),
        };
        // Both stored levels, one, the kind's default, and a limit past 146 years.
        match every {
            0 => s.expected_interval(Duration::from_secs(5)),
            1 => s.expected_interval(Duration::from_secs(60)),
            2 => s,
            _ => s.staleness(Duration::from_nanos(i64::MAX as u64)),
        }
    })
}

pub fn steps() -> impl Strategy<Value = Vec<Step>> {
    (ordinary(), prop::collection::vec(step(), 1..9)).prop_map(|(first, mut rest)| {
        rest.insert(0, Step::Define(first));
        rest
    })
}

/// The error's variant: its name in the `Debug` text, which holds paths and wording that may differ.
fn variant(e: &impl Debug) -> String {
    let text = format!("{e:?}");
    text.split([' ', '{', '(']).next().unwrap_or("").to_string()
}

fn defined<T: Debug>(r: Result<T, DefineError>) -> String {
    match r {
        Err(DefineError::Invalid { field, .. }) => format!("invalid {field}"),
        Err(DefineError::Conflict { field }) => format!("conflict {field}"),
        Err(e) => variant(&e),
        Ok(v) => format!("{v:?}"),
    }
}

fn queried<T: Debug>(r: Result<T, QueryError>) -> String {
    r.map_or_else(|e| variant(&e), |v| format!("{v:?}"))
}

fn emitted<T: Debug>(r: Result<T, EmitError>) -> String {
    r.map_or_else(|e| variant(&e), |v| format!("{v:?}"))
}

/// What a store shows after a definition or change it took: each value given, exactly.
fn shown(s: &Store, id: SeriesId, given: &SeriesSpec) {
    let info = s.series(id).unwrap();
    let kept = |name: &str, given: Option<Duration>, shown: Option<Duration>| {
        assert!(
            given.is_none() || given == shown,
            "{name}: {given:?} is shown as {shown:?}"
        );
    };
    kept(
        "expected_interval",
        given.expected_interval,
        info.spec.expected_interval,
    );
    kept("staleness", given.staleness, info.staleness);
    kept(
        "lateness_bound",
        given.lateness_bound,
        info.spec.lateness_bound,
    );
    if given.staleness.is_none()
        && let Some(e) = given.expected_interval
    {
        assert_eq!(info.staleness, e.checked_mul(3));
    }
    assert!(given.counter.is_none() || given.counter == info.spec.counter);
    assert_eq!(
        (&given.kind, given.retention),
        (&info.spec.kind, info.spec.retention)
    );
}

struct Run {
    store: Store,
    clock: ManualClock,
    /// The series defined, with the definition that made each.
    known: Vec<(SeriesId, SeriesSpec)>,
    /// The positions of the facts recorded, in order: the model's definitions may take two positions, so facts are
    /// compared by their place in this list.
    recorded: Vec<Position>,
}

impl Run {
    fn series(&self, i: &prop::sample::Index) -> SeriesId {
        match self.known.as_slice() {
            [] => SeriesId(1),
            known => i.get(known).0,
        }
    }

    fn step(&mut self, step: &Step) -> String {
        let s = &self.store;
        match step {
            Step::Define(spec) => {
                let got = block_on(s.define_series(spec.clone()));
                if let Ok(id) = got {
                    if self.known.iter().all(|(k, _)| *k != id) {
                        self.known.push((id, spec.clone()));
                        shown(s, id, spec);
                    }
                    return format!("{id:?} {:?}", s.series(id).unwrap());
                }
                defined(got)
            }
            Step::Change(i, from, change) => {
                let id = self.series(i);
                let before = queried(s.series(id));
                let got = block_on(s.set_parameters(id, Timestamp(*from), change.clone()));
                if got.is_ok() {
                    let info = s.series(id).unwrap();
                    let mut given = info.spec.clone();
                    given.staleness = info.staleness;
                    given.expected_interval = change.expected_interval.or(given.expected_interval);
                    given.lateness_bound = change.lateness_bound.or(given.lateness_bound);
                    given.retention = change.retention.unwrap_or(given.retention);
                    shown(s, id, &given);
                } else {
                    assert_eq!(queried(s.series(id)), before, "a refused change");
                }
                format!("{} {}", defined(got), queried(s.series(id)))
            }
            Step::Retire(i, t) => defined(block_on(s.retire(self.series(i), Timestamp(*t)))),
            Step::Zone(z, t) => defined(block_on(
                s.set_site_zone(&ZoneName::from(*z), Timestamp(*t)),
            )),
            Step::Emit(drafts, how) => {
                let rs: Vec<_> = drafts.iter().map(|d| d.reading(&self.known)).collect();
                let ack = match how {
                    Emit::Normal => block_on(s.emit(&rs)),
                    Emit::Revise => block_on(s.emit_with(&rs, Intent::Revise)),
                    Emit::Try => s.try_emit(&rs).and_then(block_on),
                };
                for o in ack.iter().flat_map(|a| &a.outcomes) {
                    if let Outcome::Recorded { position, .. } = o {
                        self.recorded.push(*position);
                    }
                }
                emitted(ack)
            }
            Step::Advance(d) => {
                self.clock.advance(*d);
                String::new()
            }
            Step::Read(i, read) => self.read(self.series(i), read),
        }
    }

    fn read(&self, id: SeriesId, read: &Read) -> String {
        let r = self.store.reader();
        let range = |a: &i64, b: &i64| Timestamp(*a)..Timestamp(*b);
        match read {
            Read::Live => queried(r.live(id)),
            Read::Series => queried(r.series(id)),
            Read::At(t, view) => queried(r.at(id, Timestamp(*t), self.view(*view))),
            Read::Facts(a, b, view) => queried(
                r.facts(id, range(a, b), self.view(*view))
                    .and_then(Iterator::collect::<Result<Vec<_>, _>>),
            ),
            Read::Window(w, a) => queried(r.window(id, w.clone(), a.clone())),
            Read::Auto(a, b, max_points) => {
                let max_points = *max_points;
                queried(r.buckets(id, range(a, b), Resolution::Auto { max_points }))
            }
            Read::Step(a, b, d) => {
                let wide = (i128::from(*b) - i128::from(*a)).max(0);
                let few = wide / BUCKETS;
                let d = match d.as_nanos() as i128 {
                    n if n > 0 && n < few && wide / n <= 1_000_000 => {
                        Duration::from_nanos(few as u64)
                    }
                    _ => *d,
                };
                queried(r.buckets(id, range(a, b), Resolution::Step(d)))
            }
            Read::Interval(t) => queried(r.interval(id, Timestamp(*t))),
        }
    }

    /// `text` with each position of a recorded fact as its place in the order.
    fn placed(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (i, p) in self.recorded.iter().enumerate() {
            out = out.replace(&format!("{p:?}"), &format!("fact {i}"));
        }
        out
    }

    /// The view, with a small sequence as the position of that recorded fact.
    fn view(&self, v: View) -> View {
        match v {
            View::AsOf(p) if (1..100).contains(&p.sequence) => {
                let fact = self.recorded.get(p.sequence as usize - 1);
                View::AsOf(fact.map_or(Position::new(p.generation, u64::MAX), |f| {
                    Position::new(p.generation, f.sequence)
                }))
            }
            v => v,
        }
    }

    /// Everything recorded, read back over all of time.
    fn all(&self) -> Vec<String> {
        let all = [
            Read::Live,
            Read::Series,
            Read::At(i64::MAX, View::Current),
            Read::Facts(i64::MIN, i64::MAX, View::History),
            Read::Window(
                Window::absolute(Timestamp::MIN..Timestamp(i64::MAX)),
                Aggregate::Count,
            ),
            Read::Window(
                Window::absolute(Timestamp::MIN..Timestamp(i64::MAX)),
                Aggregate::Last,
            ),
        ];
        let of = |(id, _): &(SeriesId, SeriesSpec)| {
            all.iter().map(|r| self.read(*id, r)).collect::<Vec<_>>()
        };
        self.known.iter().flat_map(of).collect()
    }
}

/// A store's name; its file system is dropped with it, also after a failed case, of which shrinking makes hundreds.
struct Name(String);

impl Drop for Name {
    fn drop(&mut self) {
        forget_env(&self.0);
    }
}

/// Runs the steps on a new store of each backend, side by side: no call panics, every value taken is shown as given,
/// both give the same answers, and both stop cleanly.
pub fn check(steps: &[Step]) {
    static CASE: AtomicU64 = AtomicU64::new(0);
    let case = CASE.fetch_add(1, Ordering::Relaxed);
    let names = BACKENDS.map(|b| Name(format!("edge-case-{case}-{b:?}")));
    let mut runs = [0, 1].map(|i| {
        let clock = ManualClock::new(start());
        let store = block_on(Store::open(config_on(BACKENDS[i], &names[i].0, &clock))).unwrap();
        Run {
            store,
            clock,
            known: Vec::new(),
            recorded: Vec::new(),
        }
    });
    let mut both = |what: &dyn Debug, call: &dyn Fn(&mut Run) -> Vec<String>| {
        let [model, durable] = [0, 1].map(|i| {
            let run = &mut runs[i];
            let got = catch_unwind(AssertUnwindSafe(|| call(run)))
                .unwrap_or_else(|_| panic!("{:?} panicked at {what:?} of {steps:?}", BACKENDS[i]));
            got.iter().map(|text| run.placed(text)).collect::<Vec<_>>()
        });
        assert_eq!(
            model, durable,
            "model, then durable, at {what:?} of {steps:?}"
        );
    };
    for step in steps {
        both(step, &|run| vec![run.step(step)]);
    }
    both(&"the reads of everything", &|run| run.all());
    both(&"the stop", &|run| {
        let writes = !matches!(run.store.health(), Health::ReadOnly { .. });
        vec![format!("{writes} {:?}", block_on(run.store.shutdown()))]
    });
}

proptest! {
    #[test]
    fn edge_calls_neither_panic_nor_differ(steps in steps()) {
        check(&steps);
    }
}
