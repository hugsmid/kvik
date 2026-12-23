//! Generated funnels and gates with values at the edges of their types, and deliveries in a form both backends share.

use std::time::Duration;

use kvik::{
    Aggregate, Condition, ConsumerError, Delivery, DeliveryId, DeliveryKind, Funnel, Gate, Input,
    Level, Live, LiveOptions, Operator, Query, Select, SeriesId, Timestamp, TransitionCause, Value,
    View,
};
use proptest::prelude::*;

use super::calls::{aggregate, edge_duration, edge_f64, edge_i64, window};
use super::consumers::{DAY, TEN_YEARS};
use super::ns;

/// A funnel before its series is known. Its window is at most a day or past the time range: between the two only the
/// durable backend refuses it (Q-8112).
#[derive(Clone, Debug)]
pub struct Route {
    operator: Option<(Aggregate, Duration)>,
    condition: Option<Condition>,
}

impl Route {
    pub fn on(&self, id: SeriesId) -> Funnel {
        let rolling = |(a, d): &(Aggregate, Duration)| Operator::rolling(a.clone(), *d);
        Funnel {
            series: Select::Ids(vec![id]),
            operator: self.operator.as_ref().map(rolling),
            condition: self.condition.clone(),
        }
    }
}

fn level() -> impl Strategy<Value = f64> {
    prop_oneof![1 => edge_f64(), 1 => (0i32..100).prop_map(f64::from)]
}

pub fn route() -> impl Strategy<Value = Route> {
    let n = || {
        let past = prop::sample::select(vec![ns(super::LONGEST + 1), Duration::MAX]);
        prop_oneof![3 => edge_duration(), 1 => past]
    };
    let condition = prop_oneof![
        2 => level().prop_map(Condition::above),
        2 => (level(), level()).prop_map(|(on, c)| Condition::above(on).clear_below(c)),
        2 => (level(), any::<bool>())
            .prop_map(|(x, n)| Condition::on_change(if n { -x } else { x.abs() })),
        2 => (level(), n()).prop_map(|(x, n)| Condition::held_for(x, n)),
        2 => n().prop_map(Condition::stale_for),
    ];
    let widths = vec![
        Duration::ZERO,
        ns(1),
        Duration::from_secs(60),
        DAY,
        ns(super::LONGEST + 1),
        Duration::MAX,
    ];
    let operator = (aggregate(), prop::sample::select(widths));
    (
        prop::option::weighted(0.4, operator),
        prop::option::weighted(0.8, condition),
    )
        .prop_map(|(operator, condition)| Route {
            operator,
            condition,
        })
}

/// A duration of a gate: at the edges of a time and of the ten years it may be.
fn gate_duration() -> impl Strategy<Value = Duration> {
    prop_oneof![
        2 => edge_duration(),
        2 => prop::sample::select(vec![ns(0), ns(1), TEN_YEARS, TEN_YEARS + ns(1)]),
        2 => (1u64..120).prop_map(Duration::from_secs),
    ]
}

type Of = std::rc::Rc<dyn Fn(SeriesId) -> Gate>;

/// A gate before its series is known.
#[derive(Clone)]
pub struct Watch(Of);

impl std::fmt::Debug for Watch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.on(SeriesId(0)))
    }
}

impl Watch {
    pub fn on(&self, id: SeriesId) -> Gate {
        (self.0)(id)
    }
}

/// The input is the live value, or a window with a cadence of zero or a second and up: below that only the durable
/// backend refuses it (Q-8153). Over a window of more than a day the cadence is an hour at least, for the cost of a
/// hold's look-back (Q-13449).
pub fn watch() -> impl Strategy<Value = Watch> {
    let cadence = gate_duration().prop_map(|d| match d.as_nanos() {
        1..1_000_000_000 => Duration::from_secs(1),
        _ => d,
    });
    let share = prop::sample::select(vec![0, 1, 500, 1_000, 1_001, u16::MAX]);
    let input = prop_oneof![
        2 => Just(None),
        1 => (gate_duration(), aggregate(), share, cadence).prop_map(|(width, a, share, cadence)| {
            let hour = Duration::from_secs(3_600);
            let short = width > DAY && !cadence.is_zero() && cadence < hour;
            Some((width, a, share, if short { hour } else { cadence }))
        }),
    ];
    let hold = gate_duration;
    let kind = prop_oneof![
        3 => (level(), level(), hold(), hold()).prop_map(|(at, clear, up, down)| {
            let l = Level::above(at).clear(clear).hold_up(up).hold_down(down);
            Kinds::Levels(l)
        }),
        1 => (level(), hold(), hold()).prop_map(|(x, on, off)| Kinds::Set(x, on, off)),
        1 => level().prop_map(Kinds::Change),
    ];
    let stale = prop::option::weighted(0.4, gate_duration());
    (input, kind, stale).prop_map(|(input, kind, stale)| {
        Watch(std::rc::Rc::new(move |id| {
            let input = match input.clone() {
                None => Input::value(id),
                Some((width, a, share, cadence)) => Input::window(id, width, a)
                    .min_coverage(share)
                    .cadence(cadence),
            };
            let g = match &kind {
                Kinds::Levels(l) => Gate::levels(input, [*l]),
                Kinds::Set(x, on, off) => Gate::set(input, [Value::F64(*x)])
                    .hold_on(*on)
                    .hold_off(*off),
                Kinds::Change(x) => Gate::change(input).deadband(*x),
            };
            match stale {
                Some(d) => g.stale_after(d),
                None => g,
            }
        }))
    })
}

#[derive(Clone, Debug)]
enum Kinds {
    Levels(Level),
    Set(f64, Duration, Duration),
    Change(f64),
}

/// A live read before its series is known, with its options.
#[derive(Clone, Debug)]
pub enum Opened {
    Latest,
    At(i64),
    Window(kvik::Window, Aggregate),
}

impl Opened {
    pub fn on(&self, id: SeriesId) -> Query {
        match self {
            Opened::Latest => Query::Latest(Select::Ids(vec![id]).into()),
            Opened::At(t) => Query::At {
                series: id,
                t: Timestamp(*t),
                view: View::Current,
            },
            Opened::Window(w, a) => Query::Window {
                series: id,
                window: w.clone(),
                aggregate: a.clone(),
            },
        }
    }
}

pub fn opened() -> impl Strategy<Value = (Opened, LiveOptions)> {
    let query = prop_oneof![
        1 => Just(Opened::Latest),
        1 => edge_i64().prop_map(Opened::At),
        2 => (window(), aggregate()).prop_map(|(w, a)| Opened::Window(w, a)),
    ];
    let rows = prop::sample::select(vec![0, 1, usize::MAX]);
    let backlog = || prop::sample::select(vec![0, 1, u64::MAX]);
    (query, rows, backlog(), backlog()).prop_map(|(q, n, r, b)| {
        let o = LiveOptions::default().max_rows(n).max_backlog(r, b);
        (q, o)
    })
}

/// What refuses a call: the error's variant, with its text where that names the value.
pub fn refused(e: ConsumerError) -> String {
    match e {
        ConsumerError::Route(text) => text,
        ConsumerError::NotSupportedYet { .. } => "not supported yet".into(),
        e => format!("{e:?}"),
    }
}

/// A delivery without the positions of entries that are not facts, which differ between the backends.
pub fn told(d: &Delivery) -> String {
    let replayed = d.flags.replayed;
    match &d.kind {
        DeliveryKind::Fact(f) => format!("fact {:?} {:?}", f, d.flags),
        DeliveryKind::Trigger(t) => {
            let sequence = match d.id {
                DeliveryId::Condition { sequence, .. } => sequence,
                _ => 0,
            };
            let what = (t.funnel.0, sequence, &t.state, t.cause);
            format!("trigger {what:?} replayed {replayed}")
        }
        DeliveryKind::Transition(t) => {
            let cause = match &t.cause {
                TransitionCause::Fact { t, .. } => format!("fact {}", t.0),
                TransitionCause::Timer { due, kind } => format!("timer {} {kind:?}", due.0),
                TransitionCause::Entry { .. } => "entry".into(),
                c => format!("{c:?}"),
            };
            let what = (&t.name, t.series, &t.from, &t.to, &t.value, t.event_time);
            format!(
                "transition {what:?} {cause} at {:?} replayed {replayed}",
                t.now
            )
        }
        DeliveryKind::Resync(r) => {
            // Staleness is left out: the model backend judges it when it hands the resync out, the durable backend
            // when it evaluates it.
            let live = |l: &Live| match l {
                Live::Value(v) => format!("{} {:?}", v.fact.t.0, v.fact.value),
                l => format!("{l:?}"),
            };
            let funnels: Vec<_> = r
                .funnels
                .iter()
                .map(|f| (f.funnel, live(&f.live), &f.condition, f.transition))
                .collect();
            let gates: Vec<_> = r
                .gates
                .iter()
                .map(|g| (g.condition, g.series, &g.state))
                .collect();
            let what = (r.cause, r.forget_above, r.part, r.last);
            format!("resync {what:?} {funnels:?} {gates:?}")
        }
        k => format!("{k:?}"),
    }
}
