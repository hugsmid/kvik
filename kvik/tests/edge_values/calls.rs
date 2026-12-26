//! Generated calls with values biased to the edges of their types.

use std::time::Duration;

use kvik::{
    Aggregate, CalendarPeriod, CalendarWindow, ChangedAtKind, CounterRules, IntervalLength, Kind,
    LiveOptions, LocalDate, ParameterChange, Position, Quality, Reading, RetentionClass, SeriesId,
    SeriesSpec, Span, StateValues, TimeSource, Timestamp, Timing, Value, ValueType, View, Window,
    ZoneName,
};
use proptest::prelude::*;

use super::deliveries::{Opened, Route, Watch, opened, route, watch};
use crate::common::start;

const MINUTE: i64 = 60_000_000_000;
const QUARTER: i64 = 15 * MINUTE;
const DAY: i64 = 96 * QUARTER;
const YEAR: i64 = 365 * DAY;
const NAMES: [&str; 3] = ["p/x/a", "p/x/b", "p/x/c"];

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

pub fn edge_f64() -> impl Strategy<Value = f64> {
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
    pub fn reading(&self, known: &[(SeriesId, SeriesSpec)]) -> Reading {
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
    Route(prop::sample::Index, Route),
    Unroute(prop::sample::Index),
    Watch(prop::sample::Index, u8, Watch),
    Unwatch(u8),
    /// Takes every delivery ready and confirms one of them, or none.
    Poll(Option<prop::sample::Index>),
    /// The first batch of a session with one live read.
    Live(prop::sample::Index, (Opened, LiveOptions)),
    /// Stops the store and opens it again this much later.
    Reopen(Duration),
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

pub fn aggregate() -> impl Strategy<Value = Aggregate> {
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

pub fn window() -> impl Strategy<Value = Window> {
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
        3 => (series(), route()).prop_map(|(s, r)| Step::Route(s, r)),
        1 => series().prop_map(Step::Unroute),
        3 => (series(), 0u8..3, watch()).prop_map(|(s, n, w)| Step::Watch(s, n, w)),
        1 => (0u8..3).prop_map(Step::Unwatch),
        3 => prop::option::of(series()).prop_map(Step::Poll),
        1 => (series(), opened()).prop_map(|(s, o)| Step::Live(s, o)),
        1 => (0u64..900).prop_map(|s| Step::Reopen(Duration::from_secs(s))),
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
    (ordinary(), prop::collection::vec(step(), 1..14)).prop_map(|(first, mut rest)| {
        rest.insert(0, Step::Define(first));
        rest
    })
}
