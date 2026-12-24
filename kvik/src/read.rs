//! Query types (spec §2.3, §5.7, §6; `docs/api.md` Reading).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::error::QueryError;
use crate::health::LossReport;
use crate::series::{SeriesInfo, SeriesKey};
use crate::time::{LocalDate, Span, TimeRange, Timestamp, ZoneName};

use crate::types::{Fact, Position, SeriesId, Value};

mod live;
mod statement;
mod stats;

pub use live::{
    Answer, Appended, CloseReason, LiveEvent, LiveId, LiveOptions, Part, Query, Selection,
    SessionOptions, UpdateBatch, Updated,
};
pub(crate) use live::{at_span, chart_change, event_rank, row_key};
pub use statement::Statement;
pub use stats::{Admission, QueryStats};

/// An aggregate over a window (spec §6 Aggregates).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Aggregate {
    /// Gauge: integral ÷ covered seconds.
    Avg,
    /// Sum of reading values; for an interval series, the amount in the
    /// window.
    Sum,
    /// Integral in value × seconds.
    Integral,
    /// Smallest reading.
    Min,
    /// Largest reading.
    Max,
    /// Number of readings.
    Count,
    /// Counter increase.
    Increase,
    /// Counter increase per second; interval series: sum ÷ covered seconds.
    Rate,
    /// Last value, or the held value with no reading inside.
    Last,
    /// Seconds in a state ([`Value::Bool`] or [`Value::State`]).
    TimeInState(Value),
}

/// The value of an aggregate.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Aggregated {
    /// A number.
    Number(f64),
    /// A reading's value ([`Aggregate::Last`]); [`Value::Absent`] for a
    /// reading recorded without one.
    Value(Value),
}

/// A calendar period (spec §5.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CalendarPeriod {
    /// A local day.
    Day(LocalDate),
    /// A local month.
    Month {
        /// Year.
        year: i16,
        /// Month, 1–12.
        month: u8,
    },
}

impl From<LocalDate> for CalendarPeriod {
    fn from(d: LocalDate) -> Self {
        CalendarPeriod::Day(d)
    }
}

/// A calendar window (spec §6 Windows), taken at `now`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CalendarWindow {
    /// From local midnight to `now`.
    SinceMidnight,
    /// From the start of the month to `now`.
    ThisMonth,
    /// The local day `k` days after today (before it for negative `k`),
    /// whole.
    Day(i32),
    /// The month `k` months after this one, whole.
    Month(i32),
    /// A named period, whole.
    Period(CalendarPeriod),
}

/// A window (spec §6 Windows). Bounds are event times, evaluated against the
/// store's `now`.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Window {
    /// `[now + start, now + end)`, `start < end`, of either sign.
    Relative {
        /// Start offset from `now`.
        start: Span,
        /// End offset from `now`.
        end: Span,
    },
    /// A fixed range of event time.
    Absolute(TimeRange),
    /// A calendar window in the site zone, or in the named IANA zone for its
    /// whole span.
    Calendar {
        /// The window.
        window: CalendarWindow,
        /// A named zone instead of the site zone.
        zone: Option<ZoneName>,
    },
}

impl Window {
    /// The last `width` up to `now`: `[now − width, now)`.
    ///
    /// # Panics
    /// Panics if `width` exceeds the range of [`Span`].
    pub fn rolling(width: Duration) -> Self {
        let w = Span::try_from(width).expect("width within range");
        Window::Relative {
            start: -w,
            end: Span::ZERO,
        }
    }

    /// `[now + start, now + end)`.
    pub fn between(start: Span, end: Span) -> Self {
        Window::Relative { start, end }
    }

    /// `[from, to)` in event time.
    pub fn absolute(range: impl Into<TimeRange>) -> Self {
        Window::Absolute(range.into())
    }

    /// A calendar window in the site zone.
    pub fn calendar(window: CalendarWindow) -> Self {
        Window::Calendar { window, zone: None }
    }
}

/// Flags of a query result (spec §6, §8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ResultFlags {
    /// Served while a restore is bringing detail back.
    pub restoring: bool,
    /// An edge moved inward to where detail is local; `from` and `to` give
    /// the span evaluated.
    pub approximate_edges: bool,
    /// An interval series' amount was credited pro rata at an edge.
    pub apportioned: bool,
    /// A displaced interval reading lies in the span (spec §5.4).
    pub displaced: bool,
    /// A minute in the span awaits detail not on the machine (spec §5.6).
    pub summary_stale: bool,
    /// A counter step in a rate spans more than the staleness limit.
    pub rate_flagged: bool,
}

/// A window result (spec §6).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct WindowResult {
    /// The aggregate's value; `None` when empty.
    pub value: Option<Aggregated>,
    /// Readings in the span.
    pub count: u64,
    /// Time with a valid value.
    pub coverage: Duration,
    /// Coverage as a fraction of the span (0 for an empty span).
    pub coverage_fraction: f64,
    /// Start of the span evaluated.
    pub from: Timestamp,
    /// End of the span evaluated.
    pub to: Timestamp,
    /// Flags.
    pub flags: ResultFlags,
}

impl WindowResult {
    /// The value as a number, if it is one.
    pub fn number(&self) -> Option<f64> {
        match &self.value {
            Some(Aggregated::Number(x)) => Some(*x),
            Some(Aggregated::Value(Value::F64(x))) => Some(*x),
            _ => None,
        }
    }
}

/// A view of the facts (spec §2.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum View {
    /// For each `(series, t)`, the fact of highest rank.
    Current,
    /// The current view over facts with position ≤ P.
    AsOf(Position),
    /// As-of P, where P is the last position whose batch `commit_time` ≤ T.
    AsOfTime(Timestamp),
    /// Every fact, in `t` then position order.
    History,
}

/// The resolution of a chart query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Resolution {
    /// Raw facts when they number at most `max_points`; otherwise the finest
    /// of 1 minute, 15 minutes and whole multiples of 15 minutes that yields
    /// at most `max_points` buckets.
    Auto {
        /// Most points wanted.
        max_points: usize,
    },
    /// Buckets of a fixed width, aligned to UTC.
    Step(Duration),
}

/// One chart bucket: enough to show gaps and spikes.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Bucket {
    /// Start.
    pub from: Timestamp,
    /// End.
    pub to: Timestamp,
    /// Readings.
    pub count: u64,
    /// Smallest reading starting in the bucket, for a numeric series; `None`
    /// when no reading starts in it.
    pub min: Option<Value>,
    /// Largest reading starting in the bucket, for a numeric series; `None`
    /// when no reading starts in it.
    pub max: Option<Value>,
    /// Time-weighted mean of a gauge, which a value carried in from before
    /// the bucket can give with no reading in it.
    pub mean: Option<f64>,
    /// Time with a valid value.
    pub coverage: Duration,
    /// Flags.
    pub flags: ResultFlags,
    /// Sum of the readings starting in the bucket for a gauge, or the amount credited to it for an interval
    /// series; `None` when there is none.
    pub sum: Option<f64>,
    /// A counter's increase over the bucket.
    pub increase: Option<f64>,
    /// A counter's resets in the bucket.
    pub resets: Option<u64>,
    /// A counter's regressions in the bucket.
    pub regressions: Option<u64>,
}

/// The result of a chart query.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ChartData {
    /// Raw facts of the current view.
    Facts(Vec<Fact>),
    /// Buckets of one width.
    Buckets {
        /// Bucket width.
        step: Duration,
        /// Buckets in time order.
        buckets: Vec<Bucket>,
    },
}

/// A series' live value (spec §2.3).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct LiveValue {
    /// The live-state fact.
    pub fact: Fact,
    /// Whether the series is stale (spec §5.4 live staleness).
    pub stale: bool,
}

/// Live state (spec §2.3).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Live {
    /// The latest valid value.
    Value(LiveValue),
    /// No live state (no valid fact yet, or a forecast series).
    None,
    /// During a restore, the fact may not be local yet. Never produced by the
    /// model backend.
    Unknown,
}

/// The facts of a query, streamed (`docs/api.md` Reading). The model backend
/// holds them in memory already.
///
/// The durable backend reads them pass by pass at one cut within the reader's memory cap
/// ([`ReaderConfig::memory`](crate::ReaderConfig::memory)); an error item, such as
/// [`QueryError::CutExpired`] when the cut ends, is the last.
#[derive(Debug)]
pub struct Facts {
    inner: FactsInner,
}

#[derive(Debug)]
enum FactsInner {
    Held(std::vec::IntoIter<Fact>),
    Stream(Box<crate::durable::read::source::FactStream>),
}

impl Facts {
    pub(crate) fn new(facts: Vec<Fact>) -> Self {
        Facts {
            inner: FactsInner::Held(facts.into_iter()),
        }
    }

    pub(crate) fn stream(s: crate::durable::read::source::FactStream) -> Self {
        Facts {
            inner: FactsInner::Stream(Box::new(s)),
        }
    }
}

impl Iterator for Facts {
    type Item = Result<Fact, QueryError>;
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.inner {
            FactsInner::Held(i) => i.next().map(Ok),
            FactsInner::Stream(s) => s.next(),
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.inner {
            FactsInner::Held(i) => i.size_hint(),
            FactsInner::Stream(_) => (0, None),
        }
    }
}

/// What a reader sees after [`Reader::refresh`](crate::Reader::refresh).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReaderState {
    /// The durable mark's position (in memory with the model backend).
    pub durable: Position,
    /// The manifest epoch held.
    pub epoch: u64,
    /// The generation.
    pub generation: u32,
    /// The mark's reset stamp: with `durable`, the saved point to keep (always zero with the model backend,
    /// which has no resets).
    pub stamp: crate::types::ResetStamp,
    /// When the lease was last renewed.
    pub lease_renewed_at: Timestamp,
}

/// What [`Reader::read`](crate::Reader::read) or [`Snapshot::read`] answers: one variant per static [`Query`]
/// shape, each holding what that shape's typed call returns (Q-10150 on the name).
#[derive(Debug)]
#[non_exhaustive]
pub enum ReadAnswer {
    /// [`Snapshot::select`] then [`Snapshot::live`] of each member, in the canonical order.
    Latest(Vec<(SeriesId, Live)>),
    /// [`Snapshot::at`].
    At(Option<crate::types::FactRow>),
    /// [`Snapshot::facts_of`]: the stream itself, nothing gathered.
    Facts(Facts),
    /// [`Snapshot::window`].
    Window(WindowResult),
    /// [`Snapshot::buckets`].
    Buckets(ChartData),
    /// [`Snapshot::calendar`].
    Calendar(WindowResult),
}

pub(crate) fn not_static(q: &Query) -> QueryError {
    QueryError::NotLive {
        shape: q.shape(),
        how: "by a static read",
    }
}

/// Static reads at one cut (`docs/api.md` Snapshot): live state, series and losses as of one durable position, with
/// `now` taken when it was made. Owned, `Send + 'static` and cheap to clone. With the durable backend it ends with
/// [`QueryError::CutExpired`] once its cut is `cut_max_age` old or its lease was found gone (spec §7 Readers); the
/// caller takes another.
#[derive(Clone, Debug)]
pub struct Snapshot {
    inner: SnapshotInner,
}

#[derive(Clone, Debug)]
enum SnapshotInner {
    Model(Arc<ModelSnapshot>),
    Durable(Arc<DurableSnapshot>),
}

/// The model backend's results, all taken when the snapshot was made, with a clone of the model to read facts and
/// windows from: the model holds no cut, so the clone stands for one (the query design's P12).
#[derive(Debug)]
pub(crate) struct ModelSnapshot {
    /// The model and the specs at the call, for the reads of facts and windows (Q-8340).
    pub(crate) frozen: crate::backend::reads::Frozen,
    pub(crate) state: ReaderState,
    pub(crate) now: crate::time::Timestamp,
    pub(crate) live: BTreeMap<SeriesId, Result<Live, QueryError>>,
    pub(crate) series: BTreeMap<SeriesId, Result<SeriesInfo, QueryError>>,
    pub(crate) counts: BTreeMap<SeriesId, u64>,
    /// Every name of a series, with what resolving it gives.
    pub(crate) names: BTreeMap<String, SeriesId>,
    pub(crate) losses: Vec<LossReport>,
}

#[derive(Debug)]
struct DurableSnapshot {
    reader: Arc<crate::durable::DurableReader>,
    view: Arc<crate::durable::SnapshotView>,
    now: i64,
    /// A statement's slot (Q-11689). Invariant: it lives in the `Arc` every clone shares, and a `Facts` stream keeps
    /// its own `Arc`, so no read of this snapshot runs after the slot is given up.
    admitted: Option<Arc<crate::durable::read::admit::Slot>>,
}

impl Snapshot {
    pub(crate) fn model(m: ModelSnapshot) -> Self {
        Snapshot {
            inner: SnapshotInner::Model(Arc::new(m)),
        }
    }

    pub(crate) fn durable(reader: Arc<crate::durable::DurableReader>) -> Result<Self, QueryError> {
        Self::durable_admitted(reader, None)
    }

    /// A durable snapshot whose heavy calls read under `slot`, a statement's, while any clone lives (Q-11689).
    pub(crate) fn durable_admitted(
        reader: Arc<crate::durable::DurableReader>,
        slot: Option<crate::durable::read::admit::Slot>,
    ) -> Result<Self, QueryError> {
        let now = reader.now();
        let view = reader.snapshot()?;
        Ok(Snapshot {
            inner: SnapshotInner::Durable(Arc::new(DurableSnapshot {
                reader,
                view,
                now,
                admitted: slot.map(Arc::new),
            })),
        })
    }

    /// Runs `f` on a durable snapshot's view while its cut is live.
    fn on<R>(
        d: &DurableSnapshot,
        f: impl FnOnce(&crate::durable::SnapshotView) -> Result<R, QueryError>,
    ) -> Result<R, QueryError> {
        // One check, after: a result computed under a cut that ended is never returned.
        let r = f(&d.view);
        d.reader.check(&d.view)?;
        r
    }

    /// As [`Snapshot::on`] for a heavy call: a query slot per call, so the wait ages the held cut by at most
    /// `admission_wait` (Q-10220, Q-11531); `f` may take the slot to hold it in a stream. A statement's snapshot
    /// reads under the statement's slot and takes none (Q-11689).
    fn heavy<R>(
        d: &DurableSnapshot,
        f: impl FnOnce(
            &crate::durable::SnapshotView,
            &mut Option<crate::durable::read::admit::Slot>,
        ) -> Result<R, QueryError>,
    ) -> Result<R, QueryError> {
        if let Some(slot) = &d.admitted {
            let _charging = slot.charging();
            return Self::on(d, |v| f(v, &mut None));
        }
        crate::durable::read::admit::heavy(d.reader.clone(), |_, slot| Self::on(d, |v| f(v, slot)))
    }

    /// Live state at the snapshot's cut and `now` (spec §2.3).
    pub fn live(&self, id: SeriesId) -> Result<Live, QueryError> {
        match &self.inner {
            SnapshotInner::Model(m) => m
                .live
                .get(&id)
                .map_or(Err(QueryError::UnknownSeries), copied),
            SnapshotInner::Durable(d) => {
                Self::on(d, |v| crate::durable::live_at(&d.reader, v, id, d.now))
            }
        }
    }

    /// What the store knew about a series at the snapshot's cut, by id or by name.
    pub fn series(&self, key: impl Into<SeriesKey>) -> Result<SeriesInfo, QueryError> {
        let key = key.into();
        match &self.inner {
            SnapshotInner::Model(m) => {
                let id = match &key {
                    SeriesKey::Id(id) => Some(*id),
                    SeriesKey::Name(n) => m.names.get(n).copied(),
                };
                id.and_then(|id| m.series.get(&id))
                    .map_or(Err(QueryError::UnknownSeries), copied)
            }
            SnapshotInner::Durable(d) => {
                Self::on(d, |v| crate::durable::series_at(&d.reader, v, &key))
            }
        }
    }

    /// The facts recorded for series `id` at the snapshot's cut (`format.md` A.18 `fact_count`).
    pub fn fact_count(&self, id: SeriesId) -> Result<u64, QueryError> {
        match &self.inner {
            SnapshotInner::Model(m) => m.counts.get(&id).copied().ok_or(QueryError::UnknownSeries),
            SnapshotInner::Durable(d) => Self::on(d, |v| {
                crate::durable::series_at(&d.reader, v, &SeriesKey::Id(id))?;
                crate::durable::fact_count_at(&d.reader, &d.view, id)
            }),
        }
    }

    /// Every loss report the files held at the snapshot's cut, with its state from the manifest as read at the call
    /// (Q-11589).
    pub fn losses(&self) -> Result<Vec<LossReport>, QueryError> {
        match &self.inner {
            SnapshotInner::Model(m) => Ok(m.losses.clone()),
            SnapshotInner::Durable(d) => Self::on(d, |v| {
                let mut out = crate::durable::losses_at(v);
                d.reader.mark(&mut out);
                Ok(out)
            }),
        }
    }

    /// The series `selection` reads at the snapshot's cut, in its canonical order: the members of a static `Latest`.
    pub fn select(&self, selection: &Selection) -> Result<Vec<SeriesId>, QueryError> {
        selection.check()?;
        match &self.inner {
            SnapshotInner::Model(m) => {
                let known: Vec<(SeriesId, &[String], bool)> = m
                    .series
                    .iter()
                    .filter_map(|(id, i)| {
                        let i = i.as_ref().ok()?;
                        Some((*id, i.names.as_slice(), i.retired_at.is_some()))
                    })
                    .collect();
                Ok(selection.resolve(&known))
            }
            SnapshotInner::Durable(d) => Self::on(d, |v| {
                let known: Vec<(SeriesId, &[String], bool)> =
                    crate::durable::read::latest::registry(v)
                        .iter()
                        .map(|s| (SeriesId(s.def.id), s.names.as_slice(), s.retired()))
                        .collect();
                Ok(selection.resolve(&known))
            }),
        }
    }

    /// Facts of series `id` with `t` in `range`, in a view, at the snapshot's cut (spec §2.3). A position or time
    /// above the cut reads as the cut. The stream holds the cut itself, so it may outlive the snapshot.
    ///
    /// ```
    /// # use kvik::{Reader, ReaderConfig, SeriesId, Timestamp, TimeRange, View};
    /// # fn f(reader: &Reader, id: SeriesId) -> Result<(), kvik::QueryError> {
    /// let snap = reader.snapshot()?;
    /// let range = TimeRange { from: Timestamp(0), to: Timestamp(i64::MAX) };
    /// for fact in snap.facts(id, range, View::Current)? {
    ///     let _ = fact?;
    /// }
    /// # Ok(()) }
    /// ```
    pub fn facts(
        &self,
        id: SeriesId,
        range: impl Into<TimeRange>,
        view: View,
    ) -> Result<Facts, QueryError> {
        self.facts_of(&[id], range, view)
    }

    /// Facts of several series with `t` in a range, in a view, at the snapshot's cut, in event-time order, then
    /// series, then position ([`crate::Reader::facts_of`]).
    ///
    /// ```
    /// # use kvik::{Reader, SeriesId, Timestamp, TimeRange, View};
    /// # fn f(reader: &Reader, a: SeriesId, b: SeriesId) -> Result<(), kvik::QueryError> {
    /// let snap = reader.snapshot()?;
    /// let range = TimeRange { from: Timestamp(0), to: Timestamp(1_000) };
    /// let n = snap.facts_of(&[a, b], range, View::History)?.count();
    /// # let _ = n; Ok(()) }
    /// ```
    pub fn facts_of(
        &self,
        ids: &[SeriesId],
        range: impl Into<TimeRange>,
        view: View,
    ) -> Result<Facts, QueryError> {
        let range = range.into();
        match &self.inner {
            SnapshotInner::Model(m) => {
                let (set, _) = crate::durable::distinct(ids);
                let reads = m.frozen.reads();
                let mut all = Vec::new();
                for id in set {
                    for f in reads.facts(id, range, view).map_err(|e| e.query())? {
                        all.push(f?);
                    }
                }
                all.sort_by_key(|f| (f.t, f.series, f.position));
                Ok(Facts::new(all))
            }
            SnapshotInner::Durable(d) => Self::heavy(d, |_, slot| {
                crate::durable::facts_at(d.reader.clone(), d.view.clone(), ids, range, view)
                    .map(|s| Facts::stream(s).hold(slot.take()).keep(d.admitted.clone()))
            }),
        }
    }

    /// The latest fact at or before `t` that a window can credit, in a view, at the snapshot's cut
    /// ([`crate::Reader::at`]); a `t` or position above the cut reads as the cut.
    ///
    /// ```
    /// # use kvik::{Reader, SeriesId, Timestamp, View};
    /// # fn f(reader: &Reader, id: SeriesId) -> Result<(), kvik::QueryError> {
    /// let snap = reader.snapshot()?;
    /// let last = snap.at(id, snap.now(), View::Current)?;
    /// # let _ = last; Ok(()) }
    /// ```
    pub fn at(
        &self,
        id: SeriesId,
        t: Timestamp,
        view: View,
    ) -> Result<Option<crate::types::FactRow>, QueryError> {
        match &self.inner {
            SnapshotInner::Model(m) => m.frozen.reads().at(id, t, view).map_err(|e| e.query()),
            SnapshotInner::Durable(d) if matches!(view, View::AsOfTime(_)) => {
                Self::heavy(d, |v, _| crate::durable::at_view(&d.reader, v, id, t, view))
            }
            SnapshotInner::Durable(d) => {
                Self::on(d, |v| crate::durable::at_view(&d.reader, v, id, t, view))
            }
        }
    }

    /// A window result at the snapshot's cut, judged at its `now` (spec §6, [`crate::Reader::window`]).
    ///
    /// ```
    /// # use kvik::{Aggregate, Reader, SeriesId, Window};
    /// # fn f(reader: &Reader, id: SeriesId) -> Result<(), kvik::QueryError> {
    /// let snap = reader.snapshot()?;
    /// let hour = snap.window(id, Window::rolling(std::time::Duration::from_secs(3600)), Aggregate::Avg)?;
    /// # let _ = hour; Ok(()) }
    /// ```
    pub fn window(
        &self,
        id: SeriesId,
        window: Window,
        aggregate: Aggregate,
    ) -> Result<WindowResult, QueryError> {
        match &self.inner {
            SnapshotInner::Model(m) => m
                .frozen
                .reads()
                .window(id, &window, &aggregate)
                .map_err(|e| e.query()),
            SnapshotInner::Durable(d) => Self::heavy(d, |_, _| {
                crate::durable::window_at(&d.reader, &d.view, d.now, &[id], &window, &aggregate)
                    .map(|mut w| w.remove(0))
            }),
        }
    }

    /// A chart query at the snapshot's cut ([`crate::Reader::buckets`]).
    ///
    /// ```
    /// # use kvik::{Reader, Resolution, SeriesId, Timestamp, TimeRange};
    /// # fn f(reader: &Reader, id: SeriesId) -> Result<(), kvik::QueryError> {
    /// let snap = reader.snapshot()?;
    /// let range = TimeRange { from: Timestamp(0), to: snap.now() };
    /// let chart = snap.buckets(id, range, Resolution::Auto { max_points: 500 })?;
    /// # let _ = chart; Ok(()) }
    /// ```
    pub fn buckets(
        &self,
        id: SeriesId,
        range: impl Into<TimeRange>,
        resolution: Resolution,
    ) -> Result<ChartData, QueryError> {
        let range = range.into();
        match &self.inner {
            SnapshotInner::Model(m) => m
                .frozen
                .reads()
                .buckets(id, range, resolution)
                .map_err(|e| e.query()),
            SnapshotInner::Durable(d) => Self::heavy(d, |_, _| {
                crate::durable::buckets_at(&d.reader, &d.view, d.now, &[id], range, resolution)
                    .map(|mut c| c.remove(0))
            }),
        }
    }

    /// A calendar day or month result in the site zone at the snapshot's cut ([`crate::Reader::calendar`]).
    ///
    /// ```
    /// # use kvik::{Aggregate, CalendarPeriod, LocalDate, Reader, SeriesId};
    /// # fn f(reader: &Reader, id: SeriesId, day: LocalDate) -> Result<(), kvik::QueryError> {
    /// let snap = reader.snapshot()?;
    /// let today = snap.calendar(id, CalendarPeriod::Day(day), Aggregate::Avg)?;
    /// # let _ = today; Ok(()) }
    /// ```
    pub fn calendar(
        &self,
        id: SeriesId,
        period: impl Into<CalendarPeriod>,
        aggregate: Aggregate,
    ) -> Result<WindowResult, QueryError> {
        let window = Window::Calendar {
            window: CalendarWindow::Period(period.into()),
            zone: None,
        };
        self.window(id, window, aggregate)
    }

    /// The static `query` at the snapshot's cut: the same as its typed call. `Tail` is [`QueryError::NotLive`].
    ///
    /// ```
    /// # use kvik::{Query, ReadAnswer, Reader, Selection};
    /// # fn f(reader: &Reader) -> Result<(), kvik::QueryError> {
    /// let snap = reader.snapshot()?;
    /// if let ReadAnswer::Latest(values) = snap.read(&Query::Latest(Selection::all()))? {
    ///     let _ = values;
    /// }
    /// # Ok(()) }
    /// ```
    pub fn read(&self, query: &Query) -> Result<ReadAnswer, QueryError> {
        Ok(match query {
            Query::Latest(sel) => ReadAnswer::Latest(
                self.select(sel)?
                    .into_iter()
                    .map(|id| self.live(id).map(|l| (id, l)))
                    .collect::<Result<_, _>>()?,
            ),
            Query::At { series, t, view } => ReadAnswer::At(self.at(*series, *t, *view)?),
            Query::Facts { sel, range, view } => {
                ReadAnswer::Facts(self.facts_of(&self.select(sel)?, *range, *view)?)
            }
            Query::Window {
                series,
                window,
                aggregate,
            } => ReadAnswer::Window(self.window(*series, window.clone(), aggregate.clone())?),
            Query::Buckets {
                series,
                range,
                resolution,
            } => ReadAnswer::Buckets(self.buckets(*series, *range, *resolution)?),
            Query::Calendar {
                series,
                period,
                zone,
                aggregate,
            } => ReadAnswer::Calendar(self.window(
                *series,
                Window::Calendar {
                    window: CalendarWindow::Period(*period),
                    zone: zone.clone(),
                },
                aggregate.clone(),
            )?),
            q => return Err(not_static(q)),
        })
    }

    /// What the reader held at the snapshot's cut.
    pub fn state(&self) -> ReaderState {
        match &self.inner {
            SnapshotInner::Model(m) => m.state,
            SnapshotInner::Durable(d) => crate::durable::state_at(&d.view),
        }
    }

    /// The `now` the snapshot's live state is judged at (spec §6 `now`).
    pub fn now(&self) -> crate::time::Timestamp {
        match &self.inner {
            SnapshotInner::Model(m) => m.now,
            SnapshotInner::Durable(d) => crate::time::Timestamp(d.now),
        }
    }
}

fn copied<T: Clone>(r: &Result<T, QueryError>) -> Result<T, QueryError> {
    match r {
        Ok(v) => Ok(v.clone()),
        Err(e) => Err(crate::durable::copy_error(e)),
    }
}
