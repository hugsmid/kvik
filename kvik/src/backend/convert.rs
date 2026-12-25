//! Conversions between the interface's types and the reference model's.

use std::time::Duration;

use kvik_model as km;

use super::error::Error;
use crate::consume::{ConditionState, TriggerCause};
use crate::error::{Refusal, Wait};
use crate::read::{Aggregate, Aggregated};
use crate::series::{
    ChangedAtKind, IntervalLength, Kind, RetentionClass, SeriesSpec, StateValues, Timing, ValueType,
};
use crate::time::Timestamp;
use crate::types::{Fact, FactFlags, Position, Quality, SeriesId, Value};

/// UTC nanoseconds of a timestamp.
pub(crate) fn nanos(t: Timestamp) -> i64 {
    t.0
}

/// The timestamp of UTC nanoseconds.
pub(crate) fn ts(n: i64) -> Timestamp {
    Timestamp(n)
}

/// Nanoseconds of a duration, refused by the name of its field.
pub(crate) fn dur_nanos(d: Duration, field: &'static str) -> Result<i64, Error> {
    i64::try_from(d.as_nanos()).map_err(|_| Error::Invalid {
        field,
        reason: "a time of at most 292 years".into(),
    })
}

/// [`dur_nanos`] of a duration that may not be zero.
pub(crate) fn positive(d: Duration, field: &'static str) -> Result<i64, Error> {
    match dur_nanos(d, field) {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(Error::Invalid {
            field,
            reason: "a positive time of at most 292 years".into(),
        }),
    }
}

/// The staleness limit an expected interval gives, 3 times it (spec §2.1), refused by the name of the field it
/// comes from.
pub(crate) fn staleness_of(expected: i64, field: &'static str) -> Result<i64, Error> {
    expected.checked_mul(3).ok_or_else(|| Error::Invalid {
        field,
        reason: "the staleness limit, 3 times it, is over 292 years".into(),
    })
}

/// The duration of a non-negative count of nanoseconds (negative counts as
/// zero).
pub(crate) fn dur(n: i128) -> Duration {
    Duration::from_nanos(u64::try_from(n.max(0)).unwrap_or(u64::MAX))
}

pub(crate) fn pos(p: km::types::Position) -> Position {
    Position::new(p.generation, p.sequence)
}

pub(crate) fn mpos(p: Position) -> km::types::Position {
    km::types::Position::new(p.generation, p.sequence)
}

pub(crate) fn sid(s: km::types::SeriesId) -> SeriesId {
    SeriesId(s.0)
}

pub(crate) fn msid(s: SeriesId) -> km::types::SeriesId {
    km::types::SeriesId(s.0)
}

pub(crate) fn quality(q: km::types::Quality) -> Quality {
    match q {
        km::types::Quality::Good => Quality::Good,
        km::types::Quality::Estimated => Quality::Estimated,
        km::types::Quality::Suspect => Quality::Suspect,
        km::types::Quality::Bad => Quality::Bad,
    }
}

pub(crate) fn mquality(q: Quality) -> km::types::Quality {
    match q {
        Quality::Good => km::types::Quality::Good,
        Quality::Estimated => km::types::Quality::Estimated,
        Quality::Suspect => km::types::Quality::Suspect,
        Quality::Bad => km::types::Quality::Bad,
    }
}

/// A model value as the interface shows it, given the series' definition.
pub(crate) fn value_out(v: &km::types::Value, spec: Option<&SeriesSpec>) -> Value {
    match v {
        km::types::Value::Num(x) => Value::F64(*x),
        km::types::Value::Bool(b) => Value::Bool(*b),
        km::types::Value::Str(s) => match spec.map(|s| &s.kind) {
            Some(Kind::State {
                values: StateValues::Named(names),
            }) => names
                .iter()
                .position(|n| n == s)
                .and_then(|i| u16::try_from(i).ok())
                .map_or(Value::Absent, Value::State),
            _ => Value::Text(s.clone()),
        },
        km::types::Value::Absent => Value::Absent,
    }
}

pub(crate) fn fact_out(f: &km::types::Fact, spec: Option<&SeriesSpec>) -> Fact {
    let fl = f.flags;
    Fact {
        series: sid(f.series),
        t: ts(f.t),
        position: pos(f.position),
        received_at: ts(f.received_at),
        value: value_out(&f.value, spec),
        quality: quality(f.quality),
        supplied_quality: quality(f.supplied_quality),
        changed_at: f.changed_at,
        flags: FactFlags {
            future: fl.future,
            late: fl.late,
            revise: fl.revise,
            host_time: fl.host_time,
            unsynced_clock: fl.unsynced_clock,
            no_value: fl.no_value,
            rounded: false,
        },
    }
}

/// A model refusal; `None` for the two that concern the whole store.
pub(crate) fn refusal(r: &km::engine::Refusal) -> Option<Refusal> {
    use km::engine::Refusal as R;
    Some(match r {
        R::Down | R::ReadOnly => return None,
        R::UnknownSeries => Refusal::UnknownSeries,
        R::Retired => Refusal::Retired,
        R::WrongType => Refusal::WrongType,
        R::TextTooLong => Refusal::TextTooLong,
        R::ChangedAtMissing => Refusal::ChangedAtMissing,
        R::ChangedAtUnexpected => Refusal::ChangedAtUnexpected,
        R::ReviseOnVersioned => Refusal::ReviseOnVersioned,
        R::ChangedAtOutOfRange => Refusal::ChangedAtOutOfRange,
        R::OffPhase => Refusal::OffPhase,
    })
}

pub(crate) fn wait(w: &km::engine::Wait) -> Wait {
    match w {
        km::engine::Wait::DiskFull => Wait::DiskFull,
        km::engine::Wait::QueueFull => Wait::QueueFull,
        km::engine::Wait::UnsyncedClock => Wait::UnsyncedClock,
        km::engine::Wait::SealBlocked => Wait::SealBlocked,
    }
}

/// The model's wait for the interface's; it commits an entry in one step, so nothing waits for one there.
pub(crate) fn mwait(b: Wait) -> Option<km::engine::Wait> {
    Some(match b {
        Wait::DiskFull => km::engine::Wait::DiskFull,
        Wait::QueueFull => km::engine::Wait::QueueFull,
        Wait::UnsyncedClock => km::engine::Wait::UnsyncedClock,
        Wait::SealBlocked => km::engine::Wait::SealBlocked,
        Wait::EntryInProgress => return None,
    })
}

/// The longest name (`format.md` A.6 field 2).
const MAX_NAME: usize = 255;

/// A name given to `define_series` or `alias`: 1 to 255 bytes, then three non-empty `/`-separated segments (spec
/// §2.1 `name`, Q-670), checked alike on both backends.
pub(crate) fn check_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name.len() > MAX_NAME {
        return Err(Error::Invalid {
            field: "name",
            reason: "1 to 255 bytes".into(),
        });
    }
    if km::registry::name_has_three_segments(name) {
        Ok(())
    } else {
        Err(name_refused())
    }
}

fn name_refused() -> Error {
    Error::Invalid {
        field: "name",
        reason: "three non-empty segments separated by '/'".into(),
    }
}

/// A model error as an interface error.
pub(crate) fn error(e: km::engine::Error) -> Error {
    use km::engine::Error as E;
    use km::registry::RegistryError as R;
    match e {
        E::Crashed => Error::Closed,
        E::ReadOnly => Error::ReadOnly("a write or sync failed earlier".into()),
        E::SyncFailed => Error::SyncFailed,
        E::Registry(R::Ceiling(n)) => Error::Ceiling(n),
        E::Registry(R::NameInUse(n)) => Error::NameInUse(n),
        E::Registry(R::Unknown(s)) => Error::UnknownSeries(sid(s).to_string()),
        E::Registry(R::Retired(s)) => Error::Retired(sid(s)),
        E::Registry(R::BadName(_)) => name_refused(),
        E::Registry(other) => Error::Invalid {
            field: "definition",
            reason: other.to_string(),
        },
        E::Tree(km::tree::TreeError::UnknownZone(z)) => Error::UnknownZone(z),
        E::Tree(km::tree::TreeError::Calendar(reason)) => Error::InvalidQuery(reason),
        E::BadConfirm => Error::BadConfirm,
        E::UnknownPoint => Error::UnknownPoint,
        E::Restoring => Error::Restoring,
        // What the model does not support is refused before it is called
        // (`Slot::route`); every other refusal is the specification's.
        E::BadRoute(msg) => Error::Route(msg.to_string()),
        E::SiteZoneMismatch { store, configured } => Error::SiteZoneMismatch {
            in_force: store,
            configured,
        },
        other => Error::Internal(other.to_string()),
    }
}

fn number_type(v: ValueType) -> Result<km::types::ValueType, Error> {
    match v {
        ValueType::F64 => Ok(km::types::ValueType::Number),
        ValueType::Decimal { .. } => Err(Error::NotSupportedYet(
            "decimal series (ValueType::Decimal): the reference model has no exact decimal values",
        )),
    }
}

/// What the model needs to define a series.
pub(crate) struct ModelDefinition {
    pub(crate) kind: km::types::Kind,
    pub(crate) value_type: km::types::ValueType,
    pub(crate) staleness: Option<i64>,
    pub(crate) options: km::registry::SeriesOptions,
    pub(crate) retention: km::registry::RetentionClass,
}

pub(crate) fn definition(spec: &SeriesSpec) -> Result<ModelDefinition, Error> {
    use km::types::{Kind as K, ValueType as V};
    let mut interval = None;
    let (kind, value_type) = match &spec.kind {
        Kind::Gauge { value } => (K::Gauge, number_type(*value)?),
        Kind::Counter { value } => (K::Counter, number_type(*value)?),
        Kind::State {
            values: StateValues::Bool,
        } => (K::State, V::Boolean),
        Kind::State {
            values: StateValues::Named(names),
        } => {
            if names.is_empty() || names.len() > usize::from(u16::MAX) + 1 {
                return Err(Error::Invalid {
                    field: "kind",
                    reason: "a named state series declares between 1 and 65,536 names".into(),
                });
            }
            let mut sorted: Vec<&String> = names.iter().collect();
            sorted.sort();
            sorted.dedup();
            if sorted.len() != names.len() {
                return Err(Error::Invalid {
                    field: "kind",
                    reason: "state names must be distinct".into(),
                });
            }
            (K::State, V::Name)
        }
        Kind::Text => (K::Text, V::Text),
        Kind::Interval { value, length } => {
            let vt = number_type(*value)?;
            match length {
                IntervalLength::Fixed { d, phase } => {
                    let length = positive(*d, "kind")?;
                    let phase = dur_nanos(*phase, "kind")?;
                    if phase >= length {
                        return Err(Error::Invalid {
                            field: "kind",
                            reason: "an interval's phase is shorter than its length".into(),
                        });
                    }
                    interval = Some(km::types::IntervalSpec { length, phase });
                }
                IntervalLength::Calendar { .. } => {
                    return Err(Error::NotSupportedYet(
                        "calendar-length interval series (a local day or month)",
                    ));
                }
            }
            (K::Interval, vt)
        }
    };
    if let Some(c) = spec.counter {
        let invalid = |reason: &str| {
            Err(Error::Invalid {
                field: "counter",
                reason: reason.into(),
            })
        };
        if c.wrap_at.is_some_and(|w| !(w > 0.0 && w.is_finite())) {
            return invalid("wrap_at must be positive and finite");
        }
        if !(0.0..=1.0).contains(&c.reset_ceiling) {
            return invalid("reset_ceiling must be from 0 to 1");
        }
        // The log keeps a reset ceiling in whole parts per million (`format.md` A.6 field 11): one that does not
        // survive that is refused on both backends, so both apply the same rule (Q-142).
        if f64::from((c.reset_ceiling * 1_000_000.0).round() as u32) / 1_000_000.0
            != c.reset_ceiling
        {
            return invalid("reset_ceiling must be a whole number of parts per million");
        }
    }
    let opt = |d: Option<Duration>, field: &'static str| d.map(|d| positive(d, field)).transpose();
    let expected_interval = opt(spec.expected_interval, "expected_interval")?;
    let staleness = opt(spec.staleness, "staleness")?;
    // Q-13443.
    if staleness.is_none() {
        if let Some(e) = expected_interval {
            staleness_of(e, "expected_interval")?;
        } else if let Some(iv) = interval {
            staleness_of(iv.length, "kind")?;
        }
    }
    let counter = spec
        .counter
        .map_or(km::summary::CounterRules::default(), |c| {
            km::summary::CounterRules {
                wrap_at: c.wrap_at,
                reset_ceiling: c.reset_ceiling,
            }
        });
    let options = km::registry::SeriesOptions {
        versioned: spec.versioned.map(|k| match k {
            ChangedAtKind::Time => km::registry::ChangedAtKind::Time,
            ChangedAtKind::Version => km::registry::ChangedAtKind::Version,
        }),
        timing: match spec.timing {
            Timing::Observed => km::registry::Timing::Observed,
            Timing::Scheduled => km::registry::Timing::Scheduled,
            Timing::Forecast => km::registry::Timing::Forecast,
        },
        expected_interval,
        record_on_change: spec.record_on_change,
        counter,
        lateness_bound: opt(spec.lateness_bound, "lateness_bound")?,
        interval,
        durability: km::registry::Durability::Synced,
    };
    Ok(ModelDefinition {
        kind,
        value_type,
        staleness,
        options,
        retention: retention(spec.retention)?,
    })
}

pub(crate) fn retention(r: RetentionClass) -> Result<km::registry::RetentionClass, Error> {
    Ok(match r {
        RetentionClass::LongTerm => km::registry::RetentionClass::LongTerm,
        RetentionClass::Diagnostic { period } => km::registry::RetentionClass::Diagnostic {
            period: positive(period, "retention")?,
        },
    })
}

/// An aggregate for the model, given the series' definition (named states
/// are stored by name).
pub(crate) fn aggregate(
    a: &Aggregate,
    spec: Option<&SeriesSpec>,
) -> Result<km::summary::Aggregate, Error> {
    use km::summary::Aggregate as A;
    Ok(match a {
        Aggregate::Avg => A::Avg,
        Aggregate::Sum => A::Sum,
        Aggregate::Integral => A::Integral,
        Aggregate::Min => A::Min,
        Aggregate::Max => A::Max,
        Aggregate::Count => A::Count,
        Aggregate::Increase => A::Increase,
        Aggregate::Rate => A::Rate,
        Aggregate::Last => A::Last,
        Aggregate::TimeInState(v) => {
            let key = match (v, spec.map(|s| &s.kind)) {
                (
                    Value::Bool(b),
                    Some(Kind::State {
                        values: StateValues::Bool,
                    }),
                ) => km::types::StateKey::Bool(*b),
                (
                    Value::State(i),
                    Some(Kind::State {
                        values: StateValues::Named(names),
                    }),
                ) => km::types::StateKey::Name(
                    names
                        .get(usize::from(*i))
                        .ok_or_else(|| {
                            Error::InvalidQuery("state index outside the declared names".into())
                        })?
                        .clone(),
                ),
                _ => {
                    return Err(Error::AggregateRefused(
                        "time in state needs a state value of the series".into(),
                    ));
                }
            };
            A::TimeInState(key)
        }
    })
}

pub(crate) fn aggregated(v: &km::summary::AggValue, spec: Option<&SeriesSpec>) -> Aggregated {
    match v {
        km::summary::AggValue::Exact(_) => Aggregated::Number(v.to_f64().unwrap_or(f64::NAN)),
        km::summary::AggValue::Value(x) => Aggregated::Value(value_out(x, spec)),
    }
}

pub(crate) fn condition_state(s: &km::condition::ConditionState) -> ConditionState {
    match s {
        km::condition::ConditionState::Active(true) => ConditionState::True,
        km::condition::ConditionState::Active(false) => ConditionState::False,
        km::condition::ConditionState::Value(v) => ConditionState::Value(*v),
    }
}

pub(crate) fn trigger_cause(c: km::engine::TriggerCause) -> TriggerCause {
    match c {
        km::engine::TriggerCause::Fact => TriggerCause::Fact,
        km::engine::TriggerCause::Timer => TriggerCause::Timer,
        km::engine::TriggerCause::Reattach => TriggerCause::Reattach,
    }
}

/// The interface's resync cause of the model's, one to one.
pub(crate) fn resync_cause(c: km::engine::ResyncCause) -> crate::consume::ResyncCause {
    use crate::consume::ResyncCause as R;
    use km::engine::ResyncCause as M;
    match c {
        M::Resume => R::Resume,
        M::ResetPoint => R::ResetPoint,
        M::GenerationChanged => R::GenerationChanged,
        M::CursorBehindLog => R::CursorBehindLog,
        M::NoCursor => R::NoCursor,
    }
}
