//! Gates on the durable backend (spec §6 Gates): `watch` and `unwatch` are routing changes 4 and 5 (`format.md`
//! A.6) and the routing view keeps the gates in force; the deliverer judges them (`deliver::gates`). `watch`
//! writes its entry only when [`LIVE`] (or a test) allows it, and refuses `NotSupportedYet` otherwise.

use std::sync::atomic::Ordering;

use kvik_log::entries::{
    Entry, GateKind as EntryKind, GateLevel, GateSelector, GateSpec, GateValue, GateWindow,
    RouteGate, RouteOp, Routing, StateArg,
};

use kvik_model as km;

use super::registry::Registry;
use super::routing::View;
use super::{Decided, Writer};
use crate::backend::gates::state_member;
use crate::backend::{Error, convert};
use crate::gate::{
    Gate, GateError, GateId, GateKind, Input, InputWindow, Level, MAX_GATES_PER_CONSUMER,
    MAX_GATES_PER_STORE, check_name,
};
use crate::read::Aggregate;
use crate::series::{SeriesKey, StateValues};
use crate::types::{SeriesId, Value};

/// The least cadence of a gate's window on this backend (Q-8153).
const MIN_CADENCE: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether durable gates are judged (Q-1583).
pub(crate) const LIVE: bool = true;

/// The gate as its watch entry carries it, its series resolved now (`docs/api.md` Gates, Inputs).
pub(crate) fn entry_spec(registry: &Registry, name: &str, gate: &Gate) -> Result<GateSpec, Error> {
    let (selector, series) = match (&gate.each, &gate.input.series) {
        (Some(p), None) => (GateSelector::Each(p.clone()), None),
        (None, Some(SeriesKey::Id(id))) => {
            let s = registry
                .get(id.0)
                .ok_or_else(|| Error::UnknownSeries(id.to_string()))?;
            (GateSelector::One(id.0), Some(s))
        }
        (None, Some(SeriesKey::Name(n))) => {
            let s = registry
                .resolve(n)
                .ok_or_else(|| Error::UnknownSeries(n.clone()))?;
            (GateSelector::One(s.def.id), Some(s))
        }
        _ => return Err(Error::Gate(GateError::Selector)),
    };
    let ns = convert::dur_nanos;
    let window = match &gate.input.window {
        None => None,
        Some(w) => {
            if let Some(s) = series {
                convert::aggregate(&w.aggregate, Some(&s.spec))?;
            }
            let (aggregate, state) = aggregate_code(&w.aggregate, series.map(|s| &s.spec))?;
            Some(GateWindow {
                width: ns(w.width, "window width")?,
                aggregate,
                state,
                min_coverage: w.min_coverage,
                cadence: ns(w.cadence, "window cadence")?,
            })
        }
    };
    let kind = match &gate.kind {
        GateKind::Levels(ls) => EntryKind::Levels(
            ls.iter()
                .map(|l| {
                    Ok(GateLevel {
                        at: l.at,
                        clear: l.clear,
                        hold_up: ns(l.hold_up, "hold_up")?,
                        hold_down: ns(l.hold_down, "hold_down")?,
                    })
                })
                .collect::<Result<_, Error>>()?,
        ),
        GateKind::Set {
            members,
            hold_on,
            hold_off,
        } => EntryKind::Set {
            members: members
                .iter()
                .map(|m| {
                    Ok(match m {
                        Value::F64(x) => GateValue::F64(*x),
                        Value::Decimal { units, scale } => GateValue::Decimal {
                            units: *units,
                            scale: *scale,
                        },
                        Value::State(i) => {
                            state_member(*i, series.map(|s| &s.spec))?;
                            GateValue::State(u32::from(*i))
                        }
                        Value::Bool(b) => GateValue::Bool(*b),
                        Value::Text(t) => GateValue::Text(t.clone()),
                        Value::Absent => return Err(Error::Gate(GateError::Set)),
                    })
                })
                .collect::<Result<_, Error>>()?,
            hold_on: ns(*hold_on, "hold_on")?,
            hold_off: ns(*hold_off, "hold_off")?,
        },
        GateKind::Change { deadband } => EntryKind::Change {
            deadband: *deadband,
        },
    };
    Ok(GateSpec {
        name: name.to_string(),
        selector,
        window,
        kind,
        stale_after: gate.stale_after.map(|d| ns(d, "stale_after")).transpose()?,
    })
}

/// The gate a watch entry carries, as the interface shows it (series by id).
pub(crate) fn gate_out(spec: &GateSpec) -> Gate {
    let d = |n: i64| convert::dur(i128::from(n));
    let (mut input, each) = match &spec.selector {
        GateSelector::One(id) => (Input::value(SeriesId(*id)), None),
        GateSelector::Each(p) => (Input::value_each(), Some(p.clone())),
    };
    input.window = spec.window.map(|w| InputWindow {
        width: d(w.width),
        aggregate: match w.aggregate {
            1 => Aggregate::Avg,
            2 => Aggregate::Sum,
            3 => Aggregate::Integral,
            4 => Aggregate::Min,
            5 => Aggregate::Max,
            6 => Aggregate::Count,
            7 => Aggregate::Increase,
            8 => Aggregate::Rate,
            9 => Aggregate::Last,
            _ => Aggregate::TimeInState(match w.state {
                Some(StateArg::Bool(b)) => Value::Bool(b),
                // Field 80 holds an index the watch checked against the names (below 65,536).
                Some(StateArg::State(i)) => Value::State(u16::try_from(i).unwrap_or(u16::MAX)),
                None => Value::Absent,
            }),
        },
        min_coverage: w.min_coverage,
        cadence: d(w.cadence),
    });
    let kind = match &spec.kind {
        EntryKind::Levels(ls) => GateKind::Levels(
            ls.iter()
                .map(|l| {
                    Level::above(l.at)
                        .clear(l.clear)
                        .hold_up(d(l.hold_up))
                        .hold_down(d(l.hold_down))
                })
                .collect(),
        ),
        EntryKind::Set {
            members,
            hold_on,
            hold_off,
        } => GateKind::Set {
            members: members
                .iter()
                .map(|m| match m {
                    GateValue::F64(x) => Value::F64(*x),
                    GateValue::Decimal { units, scale } => Value::Decimal {
                        units: *units,
                        scale: *scale,
                    },
                    // Field 74 holds an index below 65,536 (Q-1810).
                    GateValue::State(i) => Value::State(*i as u16),
                    GateValue::Bool(b) => Value::Bool(*b),
                    GateValue::Text(t) => Value::Text(t.clone()),
                })
                .collect(),
            hold_on: d(*hold_on),
            hold_off: d(*hold_off),
        },
        EntryKind::Change { deadband } => GateKind::Change {
            deadband: *deadband,
        },
    };
    let mut g = match kind {
        GateKind::Levels(ls) => Gate::levels(input, ls),
        GateKind::Set {
            members,
            hold_on,
            hold_off,
        } => Gate::set(input, members)
            .hold_on(hold_on)
            .hold_off(hold_off),
        GateKind::Change { deadband } => Gate::change(input).deadband(deadband),
    };
    if let Some(n) = spec.stale_after {
        g = g.stale_after(d(n));
    }
    if let Some(p) = each {
        g = g.each(p);
    }
    g
}

fn named(spec: Option<&crate::series::SeriesSpec>, i: u32) -> km::types::Value {
    let name = match spec.map(|s| &s.kind) {
        Some(crate::series::Kind::State {
            values: StateValues::Named(names),
        }) => usize::try_from(i).ok().and_then(|i| names.get(i)).cloned(),
        _ => None,
    };
    // An index past the names cannot reach here: `watch` and the writer check it (Q-1812).
    km::types::Value::Str(name.unwrap_or_else(|| format!("#{i}")))
}

/// A stored value as the gates core reads it: named states by name, as the model has them.
pub(crate) fn core_value(
    v: &kvik_log::facts::Value,
    spec: Option<&crate::series::SeriesSpec>,
) -> km::types::Value {
    use kvik_log::facts::Value as L;
    match v {
        L::F64(bits) => km::types::Value::Num(f64::from_bits(*bits)),
        L::Decimal { units, scale } => {
            km::types::Value::Num(*units as f64 / 10f64.powi(i32::from(*scale)))
        }
        L::State(i) => named(spec, u32::from(*i)),
        L::Bool(b) => km::types::Value::Bool(*b),
        L::Text(t) => km::types::Value::Str(t.clone()),
        L::Absent { .. } => km::types::Value::Absent,
    }
}

/// The gate a watch entry carries, as the gates core judges it.
pub(crate) fn core_gate(spec: &GateSpec, registry: &Registry) -> km::gate::Gate {
    let series = match &spec.selector {
        GateSelector::One(id) => registry.get(*id).map(|s| &s.spec),
        GateSelector::Each(_) => None,
    };
    let kind = match &spec.kind {
        EntryKind::Levels(ls) => km::gate::Kind::Levels(
            ls.iter()
                .map(|l| km::gate::Level {
                    at: l.at,
                    clear: l.clear,
                    hold_up: l.hold_up,
                    hold_down: l.hold_down,
                })
                .collect(),
        ),
        EntryKind::Set {
            members,
            hold_on,
            hold_off,
        } => km::gate::Kind::Set {
            members: members
                .iter()
                .map(|m| match m {
                    GateValue::F64(x) => km::types::Value::Num(*x),
                    GateValue::Decimal { units, scale } => {
                        km::types::Value::Num(*units as f64 / 10f64.powi(i32::from(*scale)))
                    }
                    GateValue::State(i) => named(series, *i),
                    GateValue::Bool(b) => km::types::Value::Bool(*b),
                    GateValue::Text(t) => km::types::Value::Str(t.clone()),
                })
                .collect(),
            hold_on: *hold_on,
            hold_off: *hold_off,
        },
        EntryKind::Change { deadband } => km::gate::Kind::Change {
            deadband: *deadband,
        },
    };
    km::gate::Gate {
        selector: match &spec.selector {
            GateSelector::One(id) => km::gate::Selector::Series(km::types::SeriesId(*id)),
            GateSelector::Each(p) => km::gate::Selector::Each(p.clone()),
        },
        input: match &spec.window {
            None => km::gate::Input::Value,
            Some(w) => km::gate::Input::Window(core_window(w, series)),
        },
        kind,
        stale_after: spec.stale_after,
    }
}

/// An aggregate's entry encoding (field 56, and field 58 for time in state).
pub(crate) fn aggregate_code(
    agg: &Aggregate,
    spec: Option<&crate::series::SeriesSpec>,
) -> Result<(u8, Option<StateArg>), Error> {
    Ok(match agg {
        Aggregate::Avg => (1, None),
        Aggregate::Sum => (2, None),
        Aggregate::Integral => (3, None),
        Aggregate::Min => (4, None),
        Aggregate::Max => (5, None),
        Aggregate::Count => (6, None),
        Aggregate::Increase => (7, None),
        Aggregate::Rate => (8, None),
        Aggregate::Last => (9, None),
        Aggregate::TimeInState(Value::Bool(b)) => (10, Some(StateArg::Bool(*b))),
        Aggregate::TimeInState(Value::State(i)) => {
            state_member(*i, spec)?;
            (10, Some(StateArg::State(u32::from(*i))))
        }
        Aggregate::TimeInState(_) => {
            return Err(Error::AggregateRefused(
                "time in state needs a state value of the series".into(),
            ));
        }
    })
}

/// A watch entry's window as the gates core judges it (Q-8390: never as a value gate).
fn core_window(w: &GateWindow, series: Option<&crate::series::SeriesSpec>) -> km::gate::Window {
    km::gate::Window {
        width: w.width,
        aggregate: model_aggregate(w.aggregate, w.state, series),
        min_coverage: w.min_coverage,
        // Q-8822: replayed, reseeded or restored bytes bypass `Writer::watch`'s refusal.
        cadence: w.cadence.max(MIN_CADENCE.as_nanos() as i64),
    }
}

/// The model's aggregate for an entry's codes (fields 56 and 58).
pub(crate) fn model_aggregate(
    code: u8,
    state: Option<StateArg>,
    series: Option<&crate::series::SeriesSpec>,
) -> km::summary::Aggregate {
    use km::summary::Aggregate as A;
    match (code, state) {
        (1, _) => A::Avg,
        (2, _) => A::Sum,
        (3, _) => A::Integral,
        (4, _) => A::Min,
        (5, _) => A::Max,
        (6, _) => A::Count,
        (7, _) => A::Increase,
        (8, _) => A::Rate,
        (9, _) => A::Last,
        (_, Some(StateArg::Bool(b))) => A::TimeInState(km::types::StateKey::Bool(b)),
        (_, Some(StateArg::State(i))) => {
            A::TimeInState(km::types::StateKey::Name(match named(series, i) {
                km::types::Value::Str(s) => s,
                _ => format!("#{i}"),
            }))
        }
        // The reader refuses an aggregate code outside 1 to 10 and code 10 without field 80 (`format.md` A.6).
        (_, None) => unreachable!("reader admits no other aggregate code (format.md A.6)"),
    }
}

/// The id of one more gate on `consumer`, within the limits (`docs/api.md` Gates, Limits).
fn admit(view: &View, consumer: &str) -> Result<u32, Error> {
    let routes = view.consumers.get(consumer);
    let total: usize = view.consumers.values().map(|r| r.gates.len()).sum();
    if routes.map_or(0, |r| r.gates.len()) >= MAX_GATES_PER_CONSUMER || total >= MAX_GATES_PER_STORE
    {
        return Err(Error::Gate(GateError::TooMany));
    }
    routes
        .map_or(0, |r| r.max_gate)
        .checked_add(1)
        .ok_or(Error::Gate(GateError::TooMany))
}

impl Writer {
    /// Lets `watch` write its entry before gates are judged.
    #[cfg(test)]
    pub(crate) fn allow_gates(&self) {
        self.gates_live.store(true, Ordering::SeqCst);
    }

    /// Turns gates off, as before they were judged.
    #[cfg(test)]
    pub(crate) fn forbid_gates(&self) {
        self.gates_live.store(false, Ordering::SeqCst);
    }

    /// Watches a gate: routing change 4, at its position. An equal spec under the name is the gate in force and
    /// writes nothing (Q-91 (c)). Returns once the gate is judged, a window's off the writer's lock (Q-13449).
    pub(crate) fn watch(&self, consumer: &str, name: &str, gate: &Gate) -> Result<GateId, Error> {
        check_name(name).map_err(Error::Gate)?;
        gate.check().map_err(Error::Gate)?;
        let hub = self.hub()?.clone();
        self.writable()?;
        let mut starter = hub.starter(consumer);
        if gate
            .input
            .window
            .as_ref()
            .is_some_and(|w| w.cadence < MIN_CADENCE)
        {
            return Err(Error::NotSupportedYet(
                "a window input to a gate with a cadence below 1 s on the durable backend (Q-8153)",
            ));
        }
        let id = self.commit_prepared(|| {
            hub.run_quiet(|dl, c| {
                dl.pump(c);
                if !dl.is_bound(consumer) {
                    return Err(Error::Closed);
                }
                let view = dl.view();
                let spec = entry_spec(&view.registry, name, gate)?;
                let routes = view.consumers.get(consumer);
                if let Some((id, g)) =
                    routes.and_then(|r| r.gates.iter().find(|(_, g)| g.spec.name == name))
                {
                    return if g.spec == spec {
                        Ok(Decided::Done(GateId(*id)))
                    } else {
                        Err(Error::Gate(GateError::NameInUse))
                    };
                }
                let id = admit(view, consumer)?;
                if !self.gates_live.load(Ordering::SeqCst) {
                    return Err(Error::NotSupportedYet(
                        "gates on the durable backend while its gate engine is off",
                    ));
                }
                let change = Routing {
                    consumer: consumer.to_string(),
                    op: RouteOp::Watch,
                    funnel: None,
                    selection: None,
                    operator: None,
                    emits: view.emits(consumer),
                    condition: None,
                    gate: Some(Box::new(RouteGate {
                        id,
                        spec: Some(spec),
                    })),
                };
                Ok(Decided::Entry(Entry::Routing(Box::new(change)), GateId(id)))
            })
        })?;
        // In force in the view since its entry was acknowledged; one unwatched meanwhile has nothing left to judge.
        let watched = hub.run_quiet(|dl, _| {
            let routes = dl.view().consumers.get(consumer)?;
            routes.gates.get(&id.0).map(|g| g.watched_at)
        });
        if let Some(at) = watched {
            starter.judge(Some(at));
        }
        hub.run(|_, _| ());
        Ok(id)
    }

    /// Unwatches a gate by name: routing change 5, at its position.
    pub(crate) fn unwatch(&self, consumer: &str, name: &str) -> Result<(), Error> {
        let hub = self.hub()?.clone();
        self.writable()?;
        self.commit_prepared(|| {
            hub.run_quiet(|dl, c| {
                dl.pump(c);
                if !dl.is_bound(consumer) {
                    return Err(Error::Closed);
                }
                let view = dl.view();
                let id = view
                    .consumers
                    .get(consumer)
                    .and_then(|r| r.gates.iter().find(|(_, g)| g.spec.name == name))
                    .map(|(id, _)| *id)
                    .ok_or(Error::Gate(GateError::NoSuchGate))?;
                let change = Routing {
                    consumer: consumer.to_string(),
                    op: RouteOp::Unwatch,
                    funnel: None,
                    selection: None,
                    operator: None,
                    emits: view.emits(consumer),
                    condition: None,
                    gate: Some(Box::new(RouteGate { id, spec: None })),
                };
                Ok(Decided::Entry(Entry::Routing(Box::new(change)), ()))
            })
        })?;
        hub.run(|_, _| ());
        Ok(())
    }

    /// The gates in force, by id, with their names.
    pub(crate) fn gates(&self, consumer: &str) -> Result<Vec<(GateId, String, Gate)>, Error> {
        self.hub()?.run(|dl, c| {
            dl.pump(c);
            if !dl.is_bound(consumer) {
                return Err(Error::Closed);
            }
            Ok(dl
                .view()
                .consumers
                .get(consumer)
                .map(|r| {
                    r.gates
                        .iter()
                        .map(|(id, g)| (GateId(*id), g.spec.name.clone(), gate_out(&g.spec)))
                        .collect()
                })
                .unwrap_or_default())
        })
    }
}

#[cfg(test)]
mod overflow_tests;
#[cfg(test)]
mod start_tests;
#[cfg(test)]
mod tests;
