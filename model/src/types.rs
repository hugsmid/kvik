//! Basic data types: series identifiers, kinds, values, quality, flags and facts.

use std::fmt;

/// Event or wall-clock time: UTC nanoseconds since the Unix epoch.
pub type Nanos = i64;

/// Position of a log entry (§2.2): a generation and a sequence within it,
/// ordered lexicographically. A restore starts a new generation (§8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Position {
    /// Generation; 0 for a store that has never been restored.
    pub generation: u32,
    /// Sequence within the generation: strictly increasing and gap-free.
    pub sequence: u64,
}

impl Position {
    /// Before every position: the cursor of a consumer that has confirmed
    /// nothing. Generation 0 starts at sequence 1, so this is never a position
    /// of an entry.
    pub const ORIGIN: Position = Position::new(0, 0);

    /// A position.
    pub const fn new(generation: u32, sequence: u64) -> Self {
        Position {
            generation,
            sequence,
        }
    }

    /// The first position of a generation: every generation starts at
    /// sequence 1; `(g, 0)` means "before the first entry of generation g"
    /// (§2.2).
    pub const fn first(generation: u32) -> Self {
        Position::new(generation, 1)
    }

    /// The next position in the same generation.
    pub const fn next(self) -> Self {
        Position::new(self.generation, self.sequence + 1)
    }
}

impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.generation, self.sequence)
    }
}

/// Nanoseconds in one second.
pub const SECOND: Nanos = 1_000_000_000;
/// Nanoseconds in one minute.
pub const MINUTE: Nanos = 60 * SECOND;
/// Nanoseconds in fifteen minutes.
pub const QUARTER: Nanos = 15 * MINUTE;
/// Nanoseconds in one hour.
pub const HOUR: Nanos = 60 * MINUTE;
/// Nanoseconds in one day of 24 hours.
pub const DAY: Nanos = 24 * HOUR;

/// Exact rational number used for sums and integrals so that the model is free
/// of floating-point rounding. Every finite `f64` is a dyadic rational, so this
/// is lossless.
pub type Exact = num_rational::BigRational;

/// Converts a finite `f64` to an exact rational.
///
/// # Panics
/// Panics on NaN or infinity; ingest refuses those before they reach a summary.
pub fn exact(v: f64) -> Exact {
    Exact::from_float(v).expect("finite value")
}

/// Converts an integer count of nanoseconds to an exact rational.
pub fn exact_ns(ns: i128) -> Exact {
    Exact::from_integer(num_bigint::BigInt::from(ns))
}

/// Floor of `t` to a multiple of `step` (works for negative times); saturates at `Nanos::MIN`.
pub fn floor_to(t: Nanos, step: Nanos) -> Nanos {
    t.div_euclid(step).saturating_mul(step)
}

/// The least multiple of `step` at or after `t`; `None` past `Nanos::MAX`.
pub fn ceil_to(t: Nanos, step: Nanos) -> Option<Nanos> {
    let (t, step) = (i128::from(t), i128::from(step));
    Nanos::try_from((t + step - 1).div_euclid(step) * step).ok()
}

/// The span `[start, end)` of width `width`, aligned to UTC, that holds `t`; `None` where it does not lie whole in
/// `Nanos`, so that no summary node covers it (Q-13442).
pub fn span_of(t: Nanos, width: Nanos) -> Option<(Nanos, Nanos)> {
    let start = t.div_euclid(width).checked_mul(width)?;
    Some((start, start.checked_add(width)?))
}

/// The last instant of the aligned span of width `width` that holds `t`, inclusive so that `Nanos::MAX` is inside
/// its span. From a start that [`floor_to`] saturated, `start + width` would reach into the next span.
pub fn last_in(t: Nanos, width: Nanos) -> Nanos {
    let (t, width) = (i128::from(t), i128::from(width));
    let last = t.div_euclid(width) * width + width - 1;
    Nanos::try_from(last).unwrap_or(Nanos::MAX)
}

/// The greatest lateness reference at which a reading at `t` is not yet out of order (§2.2 `late`: earlier than the
/// reference by more than 2 × S); `None` when it is not at any.
pub fn in_order_until(t: Nanos, staleness: Nanos) -> Option<Nanos> {
    Nanos::try_from(i128::from(t) + 2 * i128::from(staleness)).ok()
}

/// Series identifier, assigned once by the registry and never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SeriesId(pub u32);

impl fmt::Display for SeriesId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "s{}", self.0)
    }
}

/// The kind of a series (spec §2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// Instantaneous value.
    Gauge,
    /// Cumulative value that may reset.
    Counter,
    /// Named or boolean state.
    State,
    /// Short text, at most 255 bytes.
    Text,
    /// An amount over a fixed interval `[t, t + d)` (§2.1).
    Interval,
}

/// Length and phase of an interval series (§2.1): a reading's `t` is the
/// start of its interval and satisfies `t ≡ phase (mod length)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IntervalSpec {
    /// Length d > 0.
    pub length: Nanos,
    /// Phase, 0 ≤ phase < d.
    pub phase: Nanos,
}

impl IntervalSpec {
    /// Whether `t` is on the phase (Euclidean, on UTC nanoseconds).
    pub fn on_phase(&self, t: Nanos) -> bool {
        t.rem_euclid(self.length) == self.phase
    }
}

/// Value type of a series, fixed for its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ValueType {
    /// A finite 64-bit float.
    Number,
    /// A boolean.
    Boolean,
    /// A named state.
    Name,
    /// Text up to 255 bytes.
    Text,
}

impl Kind {
    /// Whether `vt` is a permitted value type for this kind.
    pub fn accepts(self, vt: ValueType) -> bool {
        matches!(
            (self, vt),
            (
                Kind::Gauge | Kind::Counter | Kind::Interval,
                ValueType::Number
            ) | (Kind::State, ValueType::Boolean | ValueType::Name)
                | (Kind::Text, ValueType::Text)
        )
    }
}

/// Maximum length of a text value in bytes.
pub const MAX_TEXT_BYTES: usize = 255;

/// A reading's value.
#[derive(Clone, Debug)]
pub enum Value {
    /// Numeric value (gauge, counter).
    Num(f64),
    /// Boolean state.
    Bool(bool),
    /// Named state or text.
    Str(String),
    /// No value (§2.5): a NaN or infinite input, a negative counter value, or
    /// `Absent` as submitted, whatever its supplied quality; always recorded
    /// with bad quality, the supplied quality kept for the duplicate rule.
    Absent,
}

impl Value {
    /// The value type this value belongs to, given the series kind.
    pub fn fits(&self, vt: ValueType) -> bool {
        matches!(
            (self, vt),
            (Value::Num(_), ValueType::Number)
                | (Value::Bool(_), ValueType::Boolean)
                | (Value::Str(_), ValueType::Name | ValueType::Text)
                | (Value::Absent, _)
        )
    }

    /// Identity used by the duplicate rule (§2.4). Numbers compare by bit
    /// pattern, so `0.0` and `-0.0` are different values.
    pub fn identical(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Num(a), Value::Num(b)) => a.to_bits() == b.to_bits(),
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::Absent, Value::Absent) => true,
            _ => false,
        }
    }

    /// Numeric value, if any.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Num(v) => Some(*v),
            _ => None,
        }
    }

    /// The state key for a state-kind value.
    pub fn state_key(&self) -> StateKey {
        match self {
            Value::Bool(b) => StateKey::Bool(*b),
            Value::Str(s) => StateKey::Name(s.clone()),
            Value::Num(v) => StateKey::Name(format!("{v}")),
            Value::Absent => StateKey::Name(String::new()),
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        self.identical(other)
    }
}

/// Key of a state in time-in-state summaries.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StateKey {
    /// Boolean state.
    Bool(bool),
    /// Named state.
    Name(String),
}

/// Quality of a reading, ordered by severity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Quality {
    /// Good.
    Good,
    /// Estimated by the source.
    Estimated,
    /// Suspect.
    Suspect,
    /// Bad: kept in views, excluded from summaries.
    Bad,
}

impl Quality {
    /// The more severe of two qualities.
    pub fn worst(self, other: Quality) -> Quality {
        self.max(other)
    }
}

/// Flags stamped by the engine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Flags {
    /// Event time was more than the future tolerance ahead of `received_at`.
    pub future: bool,
    /// The reading arrived late (§2.2): earlier than the series' latest
    /// recorded `t` by more than 2 × S, or older than the lateness bound.
    pub late: bool,
    /// Submitted with `revise` intent, bypassing the duplicate check (§2.4).
    pub revise: bool,
    /// The adapter stamped `t` from the host clock (`t_source = host`, §2.2).
    pub host_time: bool,
    /// Committed before the system reported clock synchronisation (§2.5).
    pub unsynced_clock: bool,
    /// Recorded without a value: a NaN or infinite value, a negative counter
    /// value or a supplied `Absent` (§2.5, §5.5).
    pub no_value: bool,
}

/// Which clock stamped a reading's `t` (§2.2 `t_source`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TSource {
    /// The device's own clock.
    #[default]
    Device,
    /// The host's clock.
    Host,
}

/// A reading as an adapter emits it.
#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    /// Series.
    pub series: SeriesId,
    /// Event time.
    pub t: Nanos,
    /// Value.
    pub value: Value,
    /// Quality as reported by the source.
    pub quality: Quality,
    /// The source's revision time or version (§2.2): carried by every
    /// reading of a versioned series and by no other.
    pub changed_at: Option<u64>,
    /// Which clock stamped `t` (§2.2).
    pub t_source: TSource,
}

impl Reading {
    /// A good-quality numeric reading.
    pub fn num(series: SeriesId, t: Nanos, v: f64) -> Self {
        Reading {
            series,
            t,
            value: Value::Num(v),
            quality: Quality::Good,
            changed_at: None,
            t_source: TSource::Device,
        }
    }

    /// The same reading with `t` stamped by the host clock (§2.2).
    pub fn host(self) -> Self {
        Reading {
            t_source: TSource::Host,
            ..self
        }
    }

    /// A good-quality numeric reading of a versioned series (§2.1).
    pub fn versioned(series: SeriesId, t: Nanos, v: f64, changed_at: u64) -> Self {
        Reading {
            changed_at: Some(changed_at),
            ..Reading::num(series, t, v)
        }
    }
}

/// A recorded fact (§2.2). Facts are immutable.
#[derive(Clone, Debug, PartialEq)]
pub struct Fact {
    /// Series.
    pub series: SeriesId,
    /// Event time.
    pub t: Nanos,
    /// Commit-order position.
    pub position: Position,
    /// Host clock at commit.
    pub received_at: Nanos,
    /// Value.
    pub value: Value,
    /// Quality after stamping (a future reading is at least suspect).
    pub quality: Quality,
    /// Quality as the adapter supplied it, kept for the duplicate rule
    /// (§2.2, §2.4): the engine may lower `quality`, never this.
    pub supplied_quality: Quality,
    /// The source's revision time or version, in a versioned series (§2.2).
    pub changed_at: Option<u64>,
    /// Engine flags.
    pub flags: Flags,
}

impl Fact {
    /// Rank (§2.2): the position, or in a versioned series
    /// `(changed_at, position)`, compared lexicographically. A series is
    /// versioned for its whole life, so within one `(series, t)` either every
    /// fact carries `changed_at` or none does.
    pub fn rank(&self) -> (u64, Position) {
        (self.changed_at.unwrap_or(0), self.position)
    }

    /// Whether this fact takes part in summaries (§2.3: bad quality is excluded).
    pub fn summarised(&self) -> bool {
        self.quality != Quality::Bad
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_to_saturates_at_the_first_instant() {
        assert_eq!(floor_to(Nanos::MIN, 60), Nanos::MIN);
        assert_eq!(floor_to(Nanos::MIN + 1, 60), Nanos::MIN);
        assert_eq!(floor_to(-1, 60), -60);
    }

    const EDGES: [Nanos; 16] = [
        Nanos::MIN,
        Nanos::MIN + 1,
        Nanos::MIN + MINUTE,
        Nanos::MIN + QUARTER,
        Nanos::MIN + DAY,
        -DAY,
        -MINUTE,
        -1,
        0,
        1,
        MINUTE,
        QUARTER - 1,
        Nanos::MAX - DAY,
        Nanos::MAX - MINUTE,
        Nanos::MAX - 1,
        Nanos::MAX,
    ];

    #[test]
    fn aligned_spans_at_both_ends_follow_the_exact_ones() {
        for width in [1, 60, MINUTE, QUARTER, DAY, 1 << 40] {
            for t in EDGES {
                let start = i128::from(t).div_euclid(i128::from(width)) * i128::from(width);
                let end = start + i128::from(width);
                let whole = Nanos::try_from(start).ok().zip(Nanos::try_from(end).ok());
                assert_eq!(span_of(t, width), whole, "{t} {width}");
                let last = i128::from(last_in(t, width));
                assert_eq!(last, (end - 1).min(i128::from(Nanos::MAX)), "{t} {width}");
                // Its saturated start names the same span.
                assert_eq!(
                    i128::from(last_in(floor_to(t, width), width)),
                    last,
                    "{t} {width}"
                );
                let up = if start == i128::from(t) { start } else { end };
                assert_eq!(ceil_to(t, width), Nanos::try_from(up).ok(), "{t} {width}");
            }
        }
    }

    #[test]
    fn a_reading_is_out_of_order_past_twice_the_limit_exactly() {
        for t in EDGES {
            for s in [1, DAY, Nanos::MAX / 2, Nanos::MAX / 2 + 1, Nanos::MAX] {
                for reference in EDGES {
                    let late = i128::from(t) < i128::from(reference) - 2 * i128::from(s);
                    let got = in_order_until(t, s).is_some_and(|until| until < reference);
                    assert_eq!(got, late, "{t} {s} {reference}");
                }
            }
        }
    }
}
