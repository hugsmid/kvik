//! Series registry (§2.1). Definitions, aliases and retirements are log entries;
//! the registry is rebuilt by applying them in position order.
//!
//! Label entries (type 10) are not registry events: the registry file does not
//! hold them (§2.1 Labels, Q-892). They are folded by [`crate::labels`], which
//! takes this registry to tell orphaned label entries apart.

use std::collections::BTreeMap;

use crate::summary::CounterRules;
use crate::types::{IntervalSpec, Kind, Nanos, SeriesId, ValueType};

/// What `changed_at` holds in a versioned series (§2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ChangedAtKind {
    /// UTC nanoseconds: the revision or issue time.
    Time,
    /// An opaque counter.
    Version,
}

/// When a series' values apply (§2.1 `timing`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Timing {
    /// Values observed at their `t`.
    #[default]
    Observed,
    /// Values known in advance that take effect at their `t`.
    Scheduled,
    /// Values about future times, re-issued over time; versioned with
    /// `changed_at` kind `time`.
    Forecast,
}

/// Where a series' raw detail is kept (§2.1 `retention class`, §8 Retention
/// class). It never decides which facts exist.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RetentionClass {
    /// Raw detail stays on the fast disk under the general tier rules.
    #[default]
    LongTerm,
    /// Raw detail whose span ends more than `period` before `now` leaves
    /// the fast disk once verified in another tier.
    Diagnostic {
        /// Retention period (default 30 days).
        period: Nanos,
    },
}

impl RetentionClass {
    /// The diagnostic class with the default period of 30 days.
    pub const fn diagnostic() -> Self {
        RetentionClass::Diagnostic {
            period: 30 * 24 * 3_600 * 1_000_000_000,
        }
    }
}

/// When a reading is acknowledged and delivered (§2.1 `durability`, §3 Commit).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Durability {
    /// After the sync that covers it.
    #[default]
    Synced,
    /// Once its batch is written, before the sync: a flagged batch.
    Written,
}

/// Definition fields beyond kind, type, unit and staleness limit (§2.1).
/// [`RegistryEvent::Parameters`] changes the expected interval and the
/// lateness bound; the others are fixed for the life of a series here.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SeriesOptions {
    /// `Some` for a versioned series, with what its `changed_at` holds.
    pub versioned: Option<ChangedAtKind>,
    /// Timing (§2.1): observed, scheduled or forecast.
    pub timing: Timing,
    /// Expected interval (§2.1), configuration and never learned; for a
    /// record-on-change series the keep-alive interval (§2.6). `None` takes
    /// the default ([`default_expected_interval`]). It sets the default
    /// staleness limit (S = 3 × expected interval) and decides which tree
    /// levels are stored (§5.1 density rule).
    pub expected_interval: Option<Nanos>,
    /// Record on change (§2.6): the series records a fact when its value
    /// changes and a keep-alive fact at least once per expected interval.
    pub record_on_change: bool,
    /// Counter rules (§5.5); counters only.
    pub counter: CounterRules,
    /// Lateness bound (§2.2); `None` takes the configured default (5 min).
    pub lateness_bound: Option<Nanos>,
    /// Interval length and phase; interval series only, and required there.
    /// Its expected interval defaults to its length, and S to 3 × that; S
    /// serves only the first clause of `late` (§2.2), as an interval reading
    /// is valid for its interval and holds nothing (§5.2, §5.4).
    pub interval: Option<IntervalSpec>,
    /// Durability level (§2.1); a parameter change in the specification,
    /// fixed for life here (Q-60).
    pub durability: Durability,
}

impl SeriesOptions {
    /// A versioned series whose `changed_at` is of the given kind.
    pub fn versioned(kind: ChangedAtKind) -> Self {
        SeriesOptions {
            versioned: Some(kind),
            ..SeriesOptions::default()
        }
    }

    /// A series of the given timing.
    pub fn timing(timing: Timing) -> Self {
        SeriesOptions {
            timing,
            ..SeriesOptions::default()
        }
    }

    /// An interval series of length `length` and phase `phase`.
    pub fn interval(length: Nanos, phase: Nanos) -> Self {
        SeriesOptions {
            interval: Some(IntervalSpec { length, phase }),
            ..SeriesOptions::default()
        }
    }

    /// A series at the given durability level.
    pub fn durability(durability: Durability) -> Self {
        SeriesOptions {
            durability,
            ..SeriesOptions::default()
        }
    }

    /// A series with the given expected interval.
    pub fn expected(interval: Nanos) -> Self {
        SeriesOptions {
            expected_interval: Some(interval),
            ..SeriesOptions::default()
        }
    }
}

/// New values of a series' parameters (§2.1); `None` leaves one as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Parameters {
    /// Expected interval. The stored tree levels stay those of the
    /// definition (§5.1 density rule).
    pub expected_interval: Option<Nanos>,
    /// Staleness limit after the change; given with an expected interval.
    pub staleness: Option<Nanos>,
    /// Lateness bound.
    pub lateness_bound: Option<Nanos>,
    /// Retention class.
    pub retention: Option<RetentionClass>,
}

/// A registry event, recorded in the log.
#[derive(Clone, Debug, PartialEq)]
pub enum RegistryEvent {
    /// A new series.
    Define {
        /// Assigned identifier.
        id: SeriesId,
        /// Name, `<instance>/<device>/<metric>`.
        name: String,
        /// Kind.
        kind: Kind,
        /// Value type.
        value_type: ValueType,
        /// Unit.
        unit: String,
        /// Staleness limit (§2.1); recorded so that rebuild is deterministic.
        staleness: Option<Nanos>,
        /// Versioned and timing (§2.1).
        options: SeriesOptions,
    },
    /// An additional name for an existing series (rename).
    Alias {
        /// Series.
        id: SeriesId,
        /// New name.
        name: String,
    },
    /// A change of retention class, in force from its position (§2.1).
    Retention {
        /// Series.
        id: SeriesId,
        /// The class.
        class: RetentionClass,
    },
    /// A change of parameters (§2.1).
    Parameters {
        /// Series.
        id: SeriesId,
        /// Effective event time of the lateness bound; the expected interval
        /// and staleness limit hold for the whole series (Q-13266), and the
        /// retention class from the entry's position.
        effective: Nanos,
        /// What changes.
        change: Parameters,
    },
    /// The series is hidden from name resolution and refuses facts with
    /// `t ≥ at`; its facts stay and it stays reachable by id (§2.1).
    Retire {
        /// Series.
        id: SeriesId,
        /// Effective event time `t_r`.
        at: Nanos,
    },
    /// The site zone from an effective time (§5.7, §12 D3): each local day
    /// that starts at or after it is taken in this zone.
    SiteZone {
        /// IANA zone name.
        zone: String,
        /// Effective time.
        effective: Nanos,
    },
    /// The tzdata version calendar files are built with from this entry on,
    /// written by the logged rebuild after a tzdata change (§5.7; see Q-76).
    Tzdata {
        /// The version.
        version: String,
    },
}

/// A series definition.
#[derive(Clone, Debug, PartialEq)]
pub struct SeriesDef {
    /// Identifier.
    pub id: SeriesId,
    /// Names in the order given; the last is the display name.
    pub names: Vec<String>,
    /// Kind.
    pub kind: Kind,
    /// Value type.
    pub value_type: ValueType,
    /// Unit.
    pub unit: String,
    /// Staleness limit; `None` means valid until the next reading.
    pub staleness: Option<Nanos>,
    /// Versioned and timing (§2.1).
    pub options: SeriesOptions,
    /// Retention class in force (§2.1).
    pub retention: RetentionClass,
    /// Whether the series is retired.
    pub retired: bool,
    /// Effective time of the retirement, if retired.
    pub retired_at: Option<Nanos>,
    /// The expected interval last set by a parameter change.
    pub expected_changed: Option<Nanos>,
    /// Lateness bounds set by parameter changes, by effective time.
    pub lateness_bounds: BTreeMap<Nanos, Nanos>,
}

/// The default expected interval of a kind (§2.1): 60 s for gauges and
/// counters, the interval length for an interval series, none for state and
/// text (valid until the next reading).
pub fn default_expected_interval(kind: Kind, interval: Option<IntervalSpec>) -> Option<Nanos> {
    match kind {
        Kind::Gauge | Kind::Counter => Some(60 * 1_000_000_000),
        Kind::Interval => interval.map(|iv| iv.length),
        Kind::State | Kind::Text => None,
    }
}

impl SeriesDef {
    /// The expected interval of the definition (§2.1), or the kind's
    /// default: it fixes the stored tree levels for life (§5.1).
    pub fn expected_interval(&self) -> Option<Nanos> {
        self.options
            .expected_interval
            .or(default_expected_interval(self.kind, self.options.interval))
    }

    /// The lateness bound in force at `t`, if the definition records one.
    pub fn lateness_bound_at(&self, t: Nanos) -> Option<Nanos> {
        self.lateness_bounds
            .range(..=t)
            .next_back()
            .map(|(_, l)| *l)
            .or(self.options.lateness_bound)
    }

    /// Whether a definition given again names the same options (§2.1): an
    /// expected interval or lateness bound it leaves unset is not compared.
    fn same_options(&self, given: &SeriesOptions) -> bool {
        given
            .expected_interval
            .is_none_or(|e| self.expected_changed.or(self.expected_interval()) == Some(e))
            && given
                .lateness_bound
                .is_none_or(|l| self.lateness_bound_at(Nanos::MAX) == Some(l))
            && self.options
                == SeriesOptions {
                    expected_interval: self.options.expected_interval,
                    lateness_bound: self.options.lateness_bound,
                    ..*given
                }
    }
}

/// Registry errors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    /// The configured ceiling on series has been reached (§9 row 30).
    #[error("series ceiling of {0} reached")]
    Ceiling(usize),
    /// A live series already uses the name with a different definition.
    #[error("name {0:?} is in use by a live series with a different kind, type or unit")]
    NameInUse(String),
    /// The kind does not accept the value type.
    #[error("kind {0:?} does not accept value type {1:?}")]
    BadType(Kind, ValueType),
    /// Unknown series.
    #[error("unknown series {0}")]
    Unknown(SeriesId),
    /// The series is retired.
    #[error("series {0} is retired")]
    Retired(SeriesId),
    /// Staleness limit must be positive.
    #[error("staleness limit must be positive")]
    BadStaleness,
    /// A forecast series must be versioned with `changed_at` kind `time`
    /// (§2.1 `timing`).
    #[error("a forecast series must be versioned with changed_at kind time")]
    ForecastNotVersioned,
    /// A retention period must be positive.
    #[error("retention period must be positive")]
    BadRetention,
    /// An expected interval or lateness bound must be positive.
    #[error("expected interval and lateness bound must be positive")]
    BadInterval,
    /// A new staleness limit holds for the whole series, not from a time
    /// (§2.1, Q-13266).
    #[error("a staleness limit changes from the least time only")]
    DatedStaleness,
    /// Interval length and phase missing on an interval series, given on
    /// another, or out of range (§2.1: d > 0, 0 ≤ phase < d).
    #[error(
        "interval length and phase are for interval series only, with d > 0 and 0 <= phase < d"
    )]
    BadIntervalSpec,
    /// Record on change on an interval series (§2.1).
    #[error("record on change does not apply to an interval series")]
    RecordOnChangeInterval,
    /// Counter rules on a series that is not a counter, or out of range
    /// (§5.5: `wrap_at` positive, `reset_ceiling` between 0 and 1).
    #[error("counter rules apply to counters only, with wrap_at > 0 and 0 <= reset_ceiling <= 1")]
    BadCounterRules,
    /// A name, defined or given as an alias, without three non-empty
    /// segments (§2.1 `name`, Q-670).
    #[error("name {0:?} does not have three non-empty segments separated by '/'")]
    BadName(String),
}

/// Whether `name` has exactly three `/`-separated segments, none empty
/// (§2.1 `name`, Q-670).
pub fn name_has_three_segments(name: &str) -> bool {
    name.split('/').count() == 3 && name.split('/').all(|s| !s.is_empty())
}

impl RegistryEvent {
    /// Records the lateness bound in force in a definition that leaves it
    /// unset, so that a later default moves no existing series (§2.1).
    pub(crate) fn resolve_lateness(mut self, default: Nanos) -> Self {
        if let RegistryEvent::Define { options, .. } = &mut self {
            options.lateness_bound.get_or_insert(default);
        }
        self
    }
}

/// The registry.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Registry {
    series: BTreeMap<SeriesId, SeriesDef>,
    site_zones: BTreeMap<Nanos, String>,
    tzdata: Option<String>,
}

impl Registry {
    /// Applies an event (already validated).
    pub fn apply(&mut self, e: &RegistryEvent) {
        match e {
            RegistryEvent::Define {
                id,
                name,
                kind,
                value_type,
                unit,
                staleness,
                options,
            } => {
                self.series.insert(
                    *id,
                    SeriesDef {
                        id: *id,
                        names: vec![name.clone()],
                        kind: *kind,
                        value_type: *value_type,
                        unit: unit.clone(),
                        staleness: *staleness,
                        options: *options,
                        retention: RetentionClass::LongTerm,
                        retired: false,
                        retired_at: None,
                        expected_changed: None,
                        lateness_bounds: BTreeMap::new(),
                    },
                );
            }
            RegistryEvent::Alias { id, name } => {
                if let Some(d) = self.series.get_mut(id) {
                    d.names.push(name.clone());
                }
            }
            RegistryEvent::Retention { id, class } => {
                if let Some(d) = self.series.get_mut(id) {
                    d.retention = *class;
                }
            }
            RegistryEvent::Parameters {
                id,
                effective,
                change,
            } => {
                if let Some(d) = self.series.get_mut(id) {
                    d.expected_changed = change.expected_interval.or(d.expected_changed);
                    d.staleness = change.staleness.or(d.staleness);
                    d.retention = change.retention.unwrap_or(d.retention);
                    if let Some(bound) = change.lateness_bound {
                        // Q-13267: the later entry holds from its time on.
                        d.lateness_bounds.split_off(effective);
                        d.lateness_bounds.insert(*effective, bound);
                    }
                }
            }
            RegistryEvent::Retire { id, at } => {
                if let Some(d) = self.series.get_mut(id) {
                    d.retired = true;
                    d.retired_at = Some(*at);
                }
            }
            RegistryEvent::SiteZone { zone, effective } => {
                self.site_zones.insert(*effective, zone.clone());
            }
            RegistryEvent::Tzdata { version } => {
                self.tzdata = Some(version.clone());
            }
        }
    }

    /// The site-zone entries by effective time; of two with the same
    /// effective time the later in the log.
    pub fn site_zones(&self) -> &BTreeMap<Nanos, String> {
        &self.site_zones
    }

    /// The tzdata version of the latest tzdata entry, if any.
    pub fn tzdata(&self) -> Option<&str> {
        self.tzdata.as_deref()
    }

    /// The next unused identifier. Identifiers start at 1, 0 naming no
    /// series (the mark's highest series id and an id floor of 0 mean none
    /// assigned, Q-121), and are never reused because retired series stay in
    /// the registry.
    pub fn next_id(&self) -> SeriesId {
        SeriesId(self.series.keys().next_back().map_or(1, |s| s.0 + 1))
    }

    /// Looks up a series by id.
    pub fn get(&self, id: SeriesId) -> Option<&SeriesDef> {
        self.series.get(&id)
    }

    /// Resolves a name or alias to the live series that carries it.
    pub fn resolve(&self, name: &str) -> Option<&SeriesDef> {
        self.series
            .values()
            .find(|d| !d.retired && d.names.iter().any(|n| n == name))
    }

    /// Live (not retired) series, the ones shown to users.
    pub fn live(&self) -> impl Iterator<Item = &SeriesDef> {
        self.series.values().filter(|d| !d.retired)
    }

    /// All series, retired included.
    pub fn all(&self) -> impl Iterator<Item = &SeriesDef> {
        self.series.values()
    }

    /// Validates a definition and returns the event to record, or the id of
    /// an identical live series (defining is idempotent).
    #[allow(clippy::too_many_arguments)]
    pub fn plan_define(
        &self,
        name: &str,
        kind: Kind,
        value_type: ValueType,
        unit: &str,
        staleness: Option<Nanos>,
        options: SeriesOptions,
        ceiling: usize,
    ) -> Result<Result<RegistryEvent, SeriesId>, RegistryError> {
        if !name_has_three_segments(name) {
            return Err(RegistryError::BadName(name.to_string()));
        }
        if !kind.accepts(value_type) {
            return Err(RegistryError::BadType(kind, value_type));
        }
        if staleness.is_some_and(|s| s <= 0) {
            return Err(RegistryError::BadStaleness);
        }
        if options.expected_interval.is_some_and(|e| e <= 0)
            || options.lateness_bound.is_some_and(|l| l <= 0)
        {
            return Err(RegistryError::BadInterval);
        }
        let rules = options.counter;
        if (kind != Kind::Counter && rules != CounterRules::default())
            || rules.wrap_at.is_some_and(|w| !(w > 0.0 && w.is_finite()))
            || !(0.0..=1.0).contains(&rules.reset_ceiling)
        {
            return Err(RegistryError::BadCounterRules);
        }
        match (kind, options.interval) {
            (Kind::Interval, Some(iv)) if iv.length > 0 && (0..iv.length).contains(&iv.phase) => {}
            (Kind::Interval, _) | (_, Some(_)) => return Err(RegistryError::BadIntervalSpec),
            _ => {}
        }
        if kind == Kind::Interval && options.record_on_change {
            return Err(RegistryError::RecordOnChangeInterval);
        }
        // S = 3 × expected interval unless set (§2.1).
        let expected = options
            .expected_interval
            .or(default_expected_interval(kind, options.interval));
        let staleness = match (staleness, expected) {
            (None, Some(e)) => Some(e.checked_mul(3).ok_or(RegistryError::BadInterval)?),
            (set, _) => set,
        };
        if options.timing == Timing::Forecast && options.versioned != Some(ChangedAtKind::Time) {
            return Err(RegistryError::ForecastNotVersioned);
        }
        if let Some(d) = self.resolve(name) {
            if d.kind == kind
                && d.value_type == value_type
                && d.unit == unit
                && d.same_options(&options)
            {
                return Ok(Err(d.id));
            }
            return Err(RegistryError::NameInUse(name.to_string()));
        }
        if self.series.len() >= ceiling {
            return Err(RegistryError::Ceiling(ceiling));
        }
        Ok(Ok(RegistryEvent::Define {
            id: self.next_id(),
            name: name.to_string(),
            kind,
            value_type,
            unit: unit.to_string(),
            staleness,
            options,
        }))
    }
}
