//! kvik: an embedded time-series store for device and sensor data.
//!
//! This crate is the public interface described in `docs/api.md`, following the
//! rules of `docs/spec.md`. Applications can write adapters (which emit
//! readings) and consumers (which react to them) against it today.
//!
//! # Backends
//!
//! [`StoreConfig::backend`] chooses what stands behind a [`Store`]:
//!
//! - [`Backend::Durable`] (the default): the log engine. Every write is
//!   committed to the log in the store directory, on the file system of
//!   [`env::Env`], and acknowledged only once it is durable; a [`Reader`], in
//!   this process or another, reads up to the durable mark. It supports
//!   series definitions, writing, facts in every view, series lookup, live
//!   state, windows, chart buckets, calendar results, consumers with windowed
//!   operators in funnels, and gates.
//! - [`Backend::Model`]: the executable reference model (`kvik-model`), an
//!   in-memory, exact and slow implementation of the whole interface. Nothing
//!   is written to disk: [`Store::open`] only uses the directory as a name,
//!   and within one process opening the same directory again after
//!   [`Store::shutdown`] (or after dropping the store, which acts as a crash)
//!   finds the store as it was left, so restarts, catch-up and `resync` can
//!   be exercised in tests.
//!
//! The crate `README.md` lists what each backend does not support yet and
//! every difference from `docs/api.md`.
//!
//! # Shape
//!
//! - [`Store`]: the writer (`Clone`; one per store directory): series
//!   definition, [`Store::emit`] and [`Store::try_emit`], consumers, health
//!   and statistics.
//! - [`Reader`]: blocking read-only queries (live state, windows, calendar
//!   results, facts in any view, the fact at a time, chart buckets).
//! - [`Consumer`]: funnels with optional operators and conditions; deliveries
//!   are received with [`Consumer::next`] or [`Consumer::try_next`] and
//!   confirmed with [`Consumer::confirm`].
//! - [`mod@env`]: the seams to the outside world (clock, file system, boot
//!   identity, tzdata, entropy), each with a production and a test
//!   implementation.
//!
//! Only std types appear in signatures: [`Timestamp`] and [`Span`] are
//! nanoseconds, configuration durations are `std::time::Duration`. The
//! optional feature `jiff` adds conversions to and from `jiff` 0.2.
//!
//! `Store` calls that wait are `async` and runtime-neutral. The durable
//! backend runs the log's `kvik-writer` and `kvik-maint` threads, started by
//! [`Store::open`] and joined by [`Store::shutdown`]. The model backend
//! starts no threads, and every call completes at once except
//! [`Consumer::next`], which waits for a delivery, and [`Store::emit`], which
//! waits under back-pressure; its timers (window expiry, held-for and
//! stale-for conditions, scheduled values) advance only when the store is
//! called, and [`Store::tick`] runs those due now.
//!
//! # Example
//!
//! ```
//! use std::time::Duration;
//! use kvik::env::{Env, ManualClock};
//! use kvik::{Aggregate, Kind, Reading, SeriesSpec, Store, StoreConfig, Value, ValueType, Window};
//!
//! # fn block_on<F: std::future::Future>(f: F) -> F::Output {
//! #     let mut f = std::pin::pin!(f);
//! #     let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
//! #     loop { if let std::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) { return v; } }
//! # }
//! # block_on(async {
//! let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
//! let config = StoreConfig::new("doc-example-store", "Europe/London")
//!     .create_if_missing(true)
//!     .env(Env::test(clock.clone()));
//! let store = Store::open(config).await.unwrap();
//!
//! let spec = SeriesSpec::new("plant/line-1/temperature", Kind::Gauge { value: ValueType::F64 }, "°C")
//!     .expected_interval(Duration::from_secs(1));
//! let id = store.define_series(spec).await.unwrap();
//!
//! let ack = store.emit(&[Reading::new(id, clock.wall(), Value::F64(21.5))]).await.unwrap();
//! assert_eq!(ack.recorded(), 1);
//! clock.advance(Duration::from_secs(1));
//!
//! let w = store.reader().window(id, Window::rolling(Duration::from_secs(1)), Aggregate::Avg).unwrap();
//! assert_eq!(w.number(), Some(21.5));
//! store.shutdown().await.unwrap();
//! # });
//! ```

#![forbid(unsafe_code)]

#[cfg(test)]
extern crate self as kvik;
#[cfg(test)]
#[path = "../tests/common/settle.rs"]
mod settle_retry;
#[cfg(test)]
mod settle_retry_tests;

/// Counts the heap so the compaction run's memory is measured against its cap (`durable::compact` tests).
#[cfg(test)]
#[global_allocator]
static ALLOC: peak_alloc::PeakAlloc = peak_alloc::PeakAlloc;

// The store's drivers and its manifest, wired by roadmap 8.1d and 8.3d.
use {kvik_backup as _, kvik_files as _};

mod backend;
mod backup;
mod config;
mod consume;
mod disk;
mod durable;
#[cfg(test)]
pub(crate) fn heap() -> &'static peak_alloc::PeakAlloc {
    &ALLOC
}
mod error;
mod fold;
mod gate;
mod health;
mod lost;
mod pattern;
mod provisional;
mod read;
mod rules;
mod series;
mod store;
mod time;
mod types;
// Not yet read by the deliverer (roadmap 5.4); the allowance goes when it is.
#[allow(dead_code)]
mod wfold;

#[cfg_attr(not(test), allow(dead_code))]
mod gates;

// Compiles the Rust blocks of the repository README as documentation tests.
#[cfg(doctest)]
#[doc = include_str!("../../README.md")]
struct RepositoryReadme;

/// Code outside the crate neither matches these without a wildcard nor writes them as a literal (`docs/api.md` Stable
/// shapes).
///
/// ```compile_fail,E0004
/// fn all(c: kvik::PointCheck) {
///     match c {
///         kvik::PointCheck::Kept | kvik::PointCheck::VoidAbove(_) | kvik::PointCheck::Unknown => {}
///     }
/// }
/// ```
/// ```compile_fail,E0639
/// let _ = kvik::Abandoned { segments: vec![], kept_inputs: vec![] };
/// ```
/// ```compile_fail,E0638
/// fn parts(r: kvik::RecordedLoss) {
///     let kvik::RecordedLoss { report: _, abandoned: _ } = r;
/// }
/// ```
/// ```compile_fail,E0639
/// let file = kvik::CompactedFile { generation: 0, file_id: 1 };
/// let _ = kvik::RecordLost { file, accept_unreadable: false, abandon_sources: false };
/// ```
#[cfg(doctest)]
struct StableShapes;

pub mod env;

#[cfg(feature = "unstable")]
#[doc(hidden)]
pub use backend::{ModelFault, model_fault, model_loses, model_released};

/// Parts of static `facts` reads read again after their shelf was emptied, over the process; a measurement hook for
/// the read-shape rig, not API (Q-9970).
#[cfg(feature = "unstable")]
#[doc(hidden)]
pub fn pass_rereads() -> u64 {
    durable::read::source::PASS_REREADS.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(feature = "unstable")]
pub use backup::RestoreScope;
pub use backup::{
    BackupSink, Encryption, ListPage, MarkerFallback, Rebuild, RestoreLoss, RestoreMode,
    RestoreOptions, RestoreReport, SinkError, SinkFuture, Stored, Verified, VerifyError,
};
pub use config::{
    Backend, BackupConfig, CompactionConfig, ConditionsConfig, DiskLow, Limits, LogConfig,
    MaintenanceConfig, MarkSync, ReaderConfig, RepairAcknowledge, RepairConfig, ReplayMax,
    ScrubConfig, StoreConfig, TierConfig, TreeConfig, WINDOW_MEMORY_DESKTOP, WINDOW_MEMORY_MINIMAL,
};
pub use consume::{
    Condition, ConditionState, Delivery, DeliveryFlags, DeliveryId, DeliveryKind, Funnel, FunnelId,
    FunnelState, Operator, RESYNC_PART_FUNNELS, ResyncCause, ResyncPart, Select, Start, Trigger,
    TriggerCause,
};
pub use error::{
    BackupError, ConsumerError, DefineError, EmitError, Fault, OpenError, PatternError, QueryError,
    Refusal, SettleError, Wait, WriteError,
};
pub use gate::{
    Gate, GateError, GateId, GateInstanceState, GateKind, GateState, Input, InputWindow, Level,
    MAX_GATE_DURATION, MAX_GATE_INSTANCES, MAX_GATE_LEVELS, MAX_GATE_MEMBERS, MAX_GATE_NAME,
    MAX_GATES_PER_CONSUMER, MAX_GATES_PER_STORE, TimerKind, Transition, TransitionCause,
    TransitionId,
};
pub use health::{
    Alert, BackupRefusal, BackupStats, BucketCheckStats, ClockJump, ClockStats, Closed,
    CompactionCause, ConsumerStats, CorruptionId, CorruptionReport, DeliveryStats, DiskStats,
    FillLevel, Health, IngestStats, Latency, LogStats, LossCause, LossKind, LossReport, LossState,
    MaintenanceStats, ManifestHold, MarkState, MarkSyncMode, PathKind, PathStats, Reason,
    ResendRequest, RestoreStats, ScrubStats, SeriesStats, SetAsideReport, Stats, Waits,
};
pub use lost::{Abandoned, CompactedFile, LostRefusal, RecordLost, RecordLostError, RecordedLoss};
pub use provisional::{
    Accepted, PROVISIONAL_MAX_BEHIND, Provisional, ProvisionalEvent, ProvisionalFact,
    ProvisionalOptions, Withdrawal,
};
pub use read::{Admission, QueryStats};
pub use read::{
    Aggregate, Aggregated, Answer, Appended, Bucket, CalendarPeriod, CalendarWindow, ChartData,
    CloseReason, Facts, Live, LiveEvent, LiveId, LiveOptions, LiveValue, Part, Query, ReadAnswer,
    ReaderState, Resolution, ResultFlags, Selection, SessionOptions, Snapshot, Statement,
    UpdateBatch, Updated, View, Window, WindowResult,
};
#[doc(hidden)]
pub use series::CalendarUnit;
#[cfg(feature = "unstable")]
pub use series::ExcessPrecision;
pub use series::{
    ChangedAtKind, CounterRules, IntervalLength, Kind, ParameterChange, RetentionClass, SeriesInfo,
    SeriesKey, SeriesSpec, StateValues, Timing, ValueType,
};
pub use store::{Consumer, LiveSession, Reader, Repairs, Store};
pub use time::{LocalDate, LocalTime, ParseError, Span, TimeRange, Timestamp, ZoneName};
pub use types::{
    Ack, Fact, FactFlags, FactRow, Intent, Outcome, Pending, PointCheck, Position, Quality,
    Reading, ResetStamp, SavedPoint, SeriesId, TimeSource, Value,
};
