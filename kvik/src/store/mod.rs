//! The handles: [`Store`] (the writer), [`Reader`] and [`Consumer`]
//! (`docs/api.md` Handles and life cycle).

use std::future::{Future, poll_fn};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use crate::backend::{self, Shared};
use crate::backup::{BackupSink, Encryption, Rebuild, RestoreOptions, RestoreReport};
use crate::config::Backend;
use crate::config::{ReaderConfig, StoreConfig};
use crate::consume::{Delivery, DeliveryId, Funnel, FunnelId, Select, Start};
use crate::durable::{self, DurableReader, Emitted};
use crate::error::{
    BackupError, ConsumerError, DefineError, EmitError, OpenError, QueryError, SettleError,
    WriteError,
};
use crate::gate::{Gate, GateId};
use crate::health::{Alert, CorruptionId};
use crate::health::{ConsumerStats, Health, LossReport, SeriesStats, Stats};
use crate::provisional::{Provisional, ProvisionalOptions};
use crate::read::{
    Aggregate, CalendarPeriod, CalendarWindow, ChartData, Facts, Live, ReaderState, Resolution,
    View, Window, WindowResult,
};
#[cfg(feature = "unstable")]
use crate::series::ExcessPrecision;
use crate::series::{ParameterChange, SeriesInfo, SeriesKey, SeriesSpec};
use crate::time::{TimeRange, Timestamp, ZoneName};
use crate::types::{Ack, Fact, FactRow, Intent, Pending, Position, Reading, SeriesId};

mod consumer;
mod live;
mod reader;
#[cfg(test)]
pub(crate) use reader::judged as judged_point;

pub use consumer::Consumer;
use consumer::ConsumerInner;

pub use live::LiveSession;
pub(crate) use live::check as live_check;
pub use reader::Reader;
use reader::ReaderInner;

/// The writer, shared by its clones; dropping the last one stops the store
/// as a crash would.
#[derive(Debug)]
struct Writer {
    shared: Arc<Shared>,
    epoch: u64,
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.shared.with(|s| s.close(self.epoch));
    }
}

/// The writer handle: one per store directory (spec §3 Single writer).
///
/// `Store` is `Clone + Send + Sync`; clones share the one writer. Dropping
/// the last clone (consumers hold one) without [`Store::shutdown`] is
/// equivalent to a process crash: nothing acknowledged is lost (with the
/// model backend, within the process).
#[derive(Clone, Debug)]
pub struct Store {
    inner: StoreInner,
}

#[derive(Clone, Debug)]
enum StoreInner {
    Model(Arc<Writer>),
    Durable(Arc<durable::Writer>),
    /// A drill's directory: read-only, no log writer (restore-83 A.6 R2b).
    Drill(Arc<durable::Drill>),
}

/// Every write of a drill's store is refused with this (spec §8 Restore drill).
fn drill_refusal() -> WriteError {
    WriteError::ReadOnly(crate::error::Fault::Drill)
}

/// Runs `$model` with the model writer bound to `$m`, `$durable` with the durable writer bound to `$d`, or `$drill`
/// with a drill's store bound to `$r`.
macro_rules! by_backend {
    ($self:expr, $m:ident => $model:expr, $d:ident => $durable:expr, $r:ident => $drill:expr) => {
        match &$self.inner {
            StoreInner::Model($m) => $model,
            StoreInner::Durable($d) => $durable,
            StoreInner::Drill($r) => $drill,
        }
    };
}

impl Store {
    /// Runs `f` on the reference model behind a model-backed store.
    #[cfg(test)]
    pub(crate) fn with_model<R>(
        &self,
        f: impl FnOnce(&mut kvik_model::engine::Model) -> R,
    ) -> Option<R> {
        match &self.inner {
            StoreInner::Model(m) => Some(m.shared.with(|s| f(s.model_mut()))),
            StoreInner::Durable(_) | StoreInner::Drill(_) => None,
        }
    }

    /// The writer of a durable store.
    #[cfg(test)]
    pub(crate) fn writer(&self) -> Option<&Arc<durable::Writer>> {
        match &self.inner {
            StoreInner::Durable(d) => Some(d),
            StoreInner::Model(_) | StoreInner::Drill(_) => None,
        }
    }

    fn dir_path(&self) -> &Path {
        by_backend!(self, m => m.shared.dir(), d => d.dir(), r => r.dir())
    }

    /// Opens the store in `config.dir`, creating it when
    /// `config.create_if_missing` is set and the directory holds none, and
    /// returns once recovery has made it consistent.
    ///
    /// With the durable backend (the default) this is the log's start
    /// (spec §3 Order of a start) on `config.env`'s file system. **With the
    /// model backend nothing is written to disk:** the directory only names an
    /// in-memory store within this process, which is lost when the process
    /// ends; opening the same directory again after a shutdown restarts that
    /// store. Fails with [`OpenError::Locked`] while another writer holds the
    /// directory, and with [`OpenError::SiteZoneMismatch`] when
    /// `config.time_zone` is not the zone in force.
    pub async fn open(mut config: StoreConfig) -> Result<Store, OpenError> {
        config.env = config.env.of_store(&config.dir);
        let inner = match config.backend {
            Backend::Model => {
                let (shared, epoch) = backend::open(&config).map_err(|e| e.open(&config.dir))?;
                StoreInner::Model(Arc::new(Writer { shared, epoch }))
            }
            Backend::Durable if durable::restore::is_drill(&config.env.fs, &config.dir) => {
                StoreInner::Drill(durable::Drill::open(&config)?)
            }
            Backend::Durable => StoreInner::Durable(durable::Writer::open(&config)?),
        };
        Ok(Store { inner })
    }

    /// Whether the store is durable: `false` with the model backend.
    pub fn is_durable(&self) -> bool {
        !matches!(self.inner, StoreInner::Model(_))
    }

    /// The store directory.
    pub fn dir(&self) -> &Path {
        self.dir_path()
    }

    /// The store's `now`: the window clock, which never runs backwards (spec
    /// §6).
    pub fn now(&self) -> Timestamp {
        by_backend!(self, m => m.shared.with(|s| s.now()), d => d.now(), r => r.now())
    }

    /// Stops the writer and releases the directory: new calls on any clone
    /// return `Closed` and consumers' `next()` returns `None`. With the
    /// durable backend the calls already queued are committed, then the final
    /// mark sync; with the model backend the store stays in memory and
    /// readers keep reading it.
    pub async fn shutdown(&self) -> Result<(), WriteError> {
        by_backend!(self,
        m => {
            m.shared.with(|s| s.close(m.epoch));
            Ok(())
        },
        d => d.shutdown(),
        r => {
            r.shutdown();
            Ok(())
        })
    }

    /// With the chunk job on, first compacts every segment sealed when the call began, sealing none early. Then brings
    /// the summary tree up to the durable cut read when the call began, backfilled, at full speed: for a bulk
    /// load, a replay, tests and tools (Q-3450). Paced maintenance resumes when it returns. Blocking, as Reader calls
    /// are: an async caller runs it on its blocking pool (Q-3506).
    pub fn settle(&self) -> Result<(), SettleError> {
        by_backend!(self, _m => Ok(()), d => d.settle_store(), _r => Ok(()))
    }

    /// Defines a series, or returns the id of a live series defined the same
    /// way. A different definition under a live name is
    /// [`DefineError::Conflict`]: retire and define anew. A name without
    /// three non-empty `/`-separated segments is [`DefineError::Invalid`]
    /// (spec §2.1 `name`). Resolves after the mark sync that covers the
    /// definition (durable backend).
    pub async fn define_series(&self, spec: SeriesSpec) -> Result<SeriesId, DefineError> {
        let dir = self.dir_path();
        by_backend!(self,
            m => m.shared.with(|s| s.define(m.epoch, spec)).map_err(|e| e.define(dir)),
            d => d.define(&spec).map_err(|e| e.define(dir)),
            _r => Err(DefineError::Write(drill_refusal())))
    }

    /// Changes a series' parameters (spec §2.1): the lateness bound for
    /// readings with `t` at or after `effective_from`, the expected interval
    /// and the retention class. The staleness limit, unless it was set,
    /// follows the expected interval, which is then taken from
    /// [`Timestamp::MIN`] only. The retention class takes effect at once,
    /// whatever `effective_from` says. A change of the staleness limit itself
    /// or of the counter rules is not supported yet; a refused call changes
    /// nothing.
    pub async fn set_parameters(
        &self,
        id: SeriesId,
        effective_from: Timestamp,
        change: ParameterChange,
    ) -> Result<(), DefineError> {
        let dir = self.dir_path();
        by_backend!(self,
            m => m.shared
                .with(|s| s.set_parameters(m.epoch, id, effective_from, change))
                .map_err(|e| e.define(dir)),
            d => d.set_parameters(id, effective_from, &change).map_err(|e| e.define(dir)),
            _r => Err(DefineError::Write(drill_refusal())))
    }

    /// Raises a decimal series' scale from this entry's position on. Not
    /// supported yet by either backend, which have no decimal series.
    #[cfg(feature = "unstable")]
    pub async fn raise_scale(&self, id: SeriesId, scale: u8) -> Result<(), DefineError> {
        let dir = self.dir_path();
        by_backend!(self,
            m => m.shared.with(|s| s.raise_scale(m.epoch, id, scale)).map_err(|e| e.define(dir)),
            d => d.decimal_only(id).map_err(|e| e.define(dir)),
            _r => Err(DefineError::Write(drill_refusal())))
    }

    /// Changes a decimal series' excess-precision policy from this entry's
    /// position on (spec §2.1 `excess precision`). Not supported yet by
    /// either backend, which have no decimal series.
    #[cfg(feature = "unstable")]
    pub async fn set_excess_precision(
        &self,
        id: SeriesId,
        policy: ExcessPrecision,
    ) -> Result<(), DefineError> {
        let dir = self.dir_path();
        by_backend!(self,
            m => m.shared
                .with(|s| s.set_excess_precision(m.epoch, id, policy))
                .map_err(|e| e.define(dir)),
            d => d.decimal_only(id).map_err(|e| e.define(dir)),
            _r => Err(DefineError::Write(drill_refusal())))
    }

    /// Changes the site zone from an effective event time (a site-zone entry,
    /// spec §5.7); then change it in the configuration too.
    pub async fn set_site_zone(
        &self,
        zone: &ZoneName,
        effective_from: Timestamp,
    ) -> Result<(), DefineError> {
        let dir = self.dir_path();
        by_backend!(self,
            m => m.shared
                .with(|s| s.set_site_zone(m.epoch, zone.as_str(), effective_from))
                .map(|_| ())
                .map_err(|e| e.define(dir)),
            d => d.set_site_zone(zone, effective_from).map_err(|e| e.define(dir)),
            _r => Err(DefineError::Write(drill_refusal())))
    }

    /// Adds a name for a series (a rename); the id is unchanged. A name
    /// without three non-empty `/`-separated segments is
    /// [`DefineError::Invalid`] (spec §2.1 `name`).
    pub async fn alias(&self, id: SeriesId, name: &str) -> Result<(), DefineError> {
        let dir = self.dir_path();
        by_backend!(self,
            m => m.shared.with(|s| s.alias(m.epoch, id, name)).map_err(|e| e.define(dir)),
            d => d.alias(id, name).map_err(|e| e.define(dir)),
            _r => Err(DefineError::Write(drill_refusal())))
    }

    /// Retires a series at event time `t_r`: readings with `t ≥ t_r` are
    /// refused from then on; the series stays reachable by id.
    pub async fn retire(&self, id: SeriesId, t_r: Timestamp) -> Result<(), DefineError> {
        let dir = self.dir_path();
        by_backend!(self,
            m => m.shared.with(|s| s.retire(m.epoch, id, t_r)).map_err(|e| e.define(dir)),
            d => d.retire(id, t_r).map_err(|e| e.define(dir)),
            _r => Err(DefineError::Write(drill_refusal())))
    }

    /// What the store knows about a series, by id or by name. With the
    /// durable backend: what is durable.
    pub fn series(&self, key: impl Into<SeriesKey>) -> Result<SeriesInfo, QueryError> {
        let key = key.into();
        by_backend!(self,
            m => m.shared.with(|s| s.series(key)).map_err(|e| e.query()),
            d => d.series(&key),
            r => r.reader().with_latest(|v| durable::series_at(v, &key)))
    }

    /// Emits a call's readings as one batch and returns its outcomes once it
    /// is committed (synced, with the mark moved past it, with the durable
    /// backend; held in memory only with the model backend).
    ///
    /// Waits under back-pressure, as long as it lasts; the reason is in
    /// `stats().ingest.waiting` and health. With the model backend a waiting
    /// call is retried whenever the store is called again (an emit, a tick);
    /// a full disk there never clears. A caller that must not wait uses
    /// [`Store::try_emit`].
    pub async fn emit(&self, readings: &[Reading]) -> Result<Ack, EmitError> {
        self.emit_with(readings, Intent::Normal).await
    }

    /// [`Store::emit`] with an intent.
    pub async fn emit_with(&self, readings: &[Reading], intent: Intent) -> Result<Ack, EmitError> {
        match &self.inner {
            StoreInner::Model(m) => model_emit(m, readings, intent).await,
            StoreInner::Drill(_) => Err(EmitError::ReadOnly(crate::error::Fault::Drill)),
            StoreInner::Durable(d) => {
                let mut queued: Option<Pending> = None;
                let mut counted = false;
                poll_fn(|cx| {
                    if let Some(p) = queued.as_mut() {
                        return Pin::new(p).poll(cx);
                    }
                    match d.emit(readings, intent, true) {
                        Ok(Emitted::Ready(ack)) => Poll::Ready(Ok(ack)),
                        Ok(Emitted::Queued(q)) => {
                            let mut p = Pending::queued(q);
                            let r = Pin::new(&mut p).poll(cx);
                            queued = Some(p);
                            r
                        }
                        // Only an unsynchronised clock makes a waiting call busy: there is no event to wait
                        // for, so the call looks again shortly.
                        Err(EmitError::Busy(w)) => {
                            if !counted {
                                d.count_wait(w);
                                counted = true;
                            }
                            std::thread::sleep(Duration::from_millis(1));
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                        Err(e) => Poll::Ready(Err(e)),
                    }
                })
                .await
            }
        }
    }

    /// Emits without waiting: [`EmitError::Busy`] under back-pressure, with
    /// nothing queued. The returned [`Pending`] resolves to the call's
    /// outcomes and may be dropped. With the model backend the batch is
    /// committed before this returns.
    pub fn try_emit(&self, readings: &[Reading]) -> Result<Pending, EmitError> {
        self.try_emit_with(readings, Intent::Normal)
    }

    fn try_emit_with(&self, readings: &[Reading], intent: Intent) -> Result<Pending, EmitError> {
        let dir = self.dir_path();
        match &self.inner {
            StoreInner::Model(m) => match m.shared.with(|s| {
                let r = s.emit(m.epoch, readings, intent);
                if let Ok(Err(w)) = &r {
                    s.note_wait(None, *w, true);
                }
                r
            }) {
                Ok(Ok(ack)) => Ok(Pending::ready(Ok(ack))),
                Ok(Err(w)) => Err(EmitError::Busy(w)),
                Err(e) => Err(e.emit(dir)),
            },
            StoreInner::Drill(_) => Err(EmitError::ReadOnly(crate::error::Fault::Drill)),
            StoreInner::Durable(d) => match d.emit(readings, intent, false) {
                Ok(Emitted::Ready(ack)) => Ok(Pending::ready(Ok(ack))),
                Ok(Emitted::Queued(q)) => Ok(Pending::queued(q)),
                Err(EmitError::Busy(w)) => {
                    d.count_wait(w);
                    Err(EmitError::Busy(w))
                }
                Err(e) => Err(e),
            },
        }
    }

    /// Runs due timers now: window expiry, held-for and stale-for
    /// conditions, scheduled values taking effect, by the clock's time (spec
    /// §4 Timers, §6 Cadence).
    ///
    /// Both backends also run self-repair's step here (closing a loss that is
    /// restored from its copies or whose re-send stage ended), and the
    /// durable backend writes the cursor files that are due. It runs its
    /// timers and that step itself about once a second (Q-12045), the timers
    /// unless [`Env::background_timers`](crate::env::Env::background_timers)
    /// is off. The model backend runs them only when the store is called:
    /// here, and before every emit and delivery poll; self-repair's step only
    /// here and at its open (Q-12748).
    pub fn tick(&self) -> Result<(), WriteError> {
        let dir = self.dir_path();
        by_backend!(self,
            m => m.shared.with(|s| s.tick(m.epoch)).map_err(|e| e.write(dir)),
            d => {
                d.tick();
                Ok(())
            },
            _r => Err(drill_refusal()))
    }

    /// A consumer by name. A new consumer starts at `start`; an existing one
    /// resumes after its cursor, with replay then a resync (spec §6 Restart
    /// and resume). One handle per name at a time.
    ///
    /// `emits` is the series the consumer may emit, so that routing can
    /// refuse a cycle (spec §4 Routing). The model backend accepts only
    /// [`Select::None`]; anything else is
    /// [`ConsumerError::NotSupportedYet`]. On the durable backend a change of
    /// `emits` is a routing change, refused with
    /// [`ConsumerError::RouteCycle`] if it closes a cycle. A new consumer
    /// starts after the position before `start`, with no resync; one whose
    /// cursor file was lost is first sent a resync of cause
    /// [`ResyncCause::NoCursor`](crate::ResyncCause::NoCursor) (Q-131). An
    /// unknown saved point is [`ConsumerError::UnknownPoint`]. The model
    /// backend supports only [`Start::Now`].
    pub async fn consumer(
        &self,
        name: &str,
        start: Start,
        emits: Select,
    ) -> Result<Consumer, ConsumerError> {
        let dir = self.dir_path();
        match &self.inner {
            StoreInner::Model(m) => {
                m.shared
                    .with(|s| s.consumer(m.epoch, name, start, &emits))
                    .map_err(|e| e.consumer(dir))?;
                Ok(Consumer {
                    inner: ConsumerInner::Model(m.clone()),
                    name: name.to_string(),
                })
            }
            StoreInner::Drill(_) => Err(ConsumerError::Write(drill_refusal())),
            StoreInner::Durable(d) => {
                d.take_consumer(name, start, &emits)
                    .map_err(|e| e.consumer(dir))?;
                Ok(Consumer {
                    inner: ConsumerInner::Durable(d.clone()),
                    name: name.to_string(),
                })
            }
        }
    }

    /// A stream of readings as the writer accepts them, before they are durable (spec §4 Provisional streams). The model
    /// backend has none: [`QueryError::NotAvailable`].
    pub fn provisional(&self, options: ProvisionalOptions) -> Result<Provisional, QueryError> {
        by_backend!(self,
            _m => Err(QueryError::NotAvailable { reason: "the model backend has no fast path".into() }),
            d => Ok(Provisional { stream: d.provisional(&options)? }),
            _r => Err(QueryError::NotAvailable { reason: "a drill has no fast path".into() }))
    }

    /// A read-only handle on this store. With the durable backend it reads
    /// the log up to the durable mark, as a reader process does.
    pub fn reader(&self) -> Reader {
        Reader {
            inner: by_backend!(self,
                m => ReaderInner::Model(m.shared.clone()),
                d => ReaderInner::Store(d.clone()),
            r => ReaderInner::Process(r.reader().clone())),
        }
    }

    /// Health (spec §11).
    pub fn health(&self) -> Health {
        by_backend!(self, m => m.shared.with(|s| s.health()), d => d.health(), r => self.drill_health(r))
    }

    /// Statistics (spec §11).
    pub fn stats(&self) -> Stats {
        by_backend!(self, m => m.shared.with(|s| s.stats()), d => d.stats(), r => r.stats())
    }

    /// Per-series statistics. With the durable backend the counts of
    /// recorded, late and future facts are rebuilt from the log at every
    /// open; the others count since the store was opened.
    pub fn series_stats(&self, id: SeriesId) -> Option<SeriesStats> {
        by_backend!(self, m => m.shared.with(|s| s.series_stats(id)), d => d.series_stats(id), _r => None)
    }

    /// Per-consumer statistics (an addition of the interface).
    pub fn consumer_stats(&self, name: &str) -> Option<ConsumerStats> {
        by_backend!(self, m => m.shared.with(|s| s.consumer_stats(name)), d => d.consumer_stats(name), _r => None)
    }

    /// Every loss report, for ever.
    pub fn losses(&self) -> Vec<LossReport> {
        by_backend!(self, m => m.shared.with(|s| s.losses()), d => d.losses(), r => r.reader().losses().unwrap_or_default())
    }

    /// Acknowledges losses by their identities; a `DataLost` degrades health
    /// until acknowledged. The durable backend writes one manifest record
    /// that also names the corruptions the losses came from seen. It blocks
    /// while a maintenance step holds the manifest: one append and sync.
    pub async fn acknowledge_losses(&self, identities: &[Position]) -> Result<(), WriteError> {
        let dir = self.dir_path();
        by_backend!(self,
            m => m.shared
                .with(|s| s.acknowledge_losses(m.epoch, identities))
                .map_err(|e| e.write(dir)),
            d => d.acknowledge_losses(identities),
            _r => Err(drill_refusal()))
    }

    /// The open re-send requests (`spec.md` §8 Self-repair stage 2): each
    /// open request at the first call, then each new or changed one, once per
    /// `(identity, first, last, until)`. The model backend names no receive
    /// times and no series. `next` returns `None` while none is open, so a
    /// `for` loop ends at the first quiet moment; call `next` again later for
    /// more.
    pub fn repairs(&self) -> Repairs {
        Repairs {
            store: self.clone(),
            given: std::collections::BTreeSet::new(),
        }
    }

    /// Ends the re-send stage of a loss (`spec.md` §8 Self-repair): under
    /// `repair.acknowledge = Automatic` it is closed before this returns,
    /// otherwise it awaits the operator. A loss not awaiting re-send writes
    /// nothing. Refused while read-only and in a drill.
    pub async fn repair_done(&self, identity: Position) -> Result<(), WriteError> {
        by_backend!(self,
            m => m.shared
                .with(|s| s.repair_done(m.epoch, identity))
                .map_err(|e| e.write(self.dir_path())),
            d => d.repair_done(identity),
            _r => Err(drill_refusal()))
    }

    /// Records a damaged compacted file with no other source as lost
    /// (spec §8); refused, writing nothing as lost, while anything still
    /// holds its rows. It reads the whole file back from the device.
    pub async fn record_file_lost(
        &self,
        call: crate::RecordLost,
    ) -> Result<crate::RecordedLoss, crate::RecordLostError> {
        by_backend!(self,
            _m => Err(crate::LostRefusal::NotCompacted.into()),
            d => d.record_file_lost(call),
            _r => Err(crate::RecordLostError::Write(drill_refusal())))
    }

    /// The refusal `record_file_lost` would return now, short of its
    /// device read-back, or with `abandon_sources` what it would abandon;
    /// writes nothing.
    pub fn lost_check(
        &self,
        file: crate::CompactedFile,
        abandon_sources: bool,
    ) -> Result<crate::Abandoned, crate::LostRefusal> {
        by_backend!(self,
            _m => Err(crate::LostRefusal::NotCompacted),
            d => d.lost_check(file, abandon_sources),
            r => r.reader().lost_check(file, abandon_sources))
    }

    /// What asks for a person now (spec §8 Attention): each corruption
    /// nobody has named seen, repeated corruption, a fault and a failed or
    /// stalled backup; empty: nobody needs to look. The model backend
    /// attaches no backup and never reports one failed (Q-12747).
    pub fn attention(&self) -> Vec<Alert> {
        by_backend!(self, m => m.shared.with(|s| s.attention()), d => d.attention(), r => r.reader().attention())
    }

    /// Names corruptions seen, so that they stop alerting; an id the
    /// manifest does not show is left out. It blocks while a maintenance
    /// step holds the manifest: one append and sync.
    pub async fn acknowledge_corruptions(&self, ids: &[CorruptionId]) -> Result<(), WriteError> {
        let dir = self.dir_path();
        by_backend!(self,
            m => m.shared
                .with(|s| s.acknowledge_corruptions(m.epoch, ids))
                .map_err(|e| e.write(dir)),
            d => d.acknowledge_corruptions(ids),
            _r => Err(drill_refusal()))
    }

    /// Acknowledges a rebuilt manifest record (spec §7 Manifest). Neither
    /// backend rebuilds one yet.
    pub async fn acknowledge_manifest_rebuild(&self, epoch: u64) -> Result<(), WriteError> {
        let dir = self.dir_path();
        by_backend!(self,
            m => m.shared
                .with(|s| s.acknowledge_manifest_rebuild(m.epoch, epoch))
                .map_err(|e| e.write(dir)),
            d => d.acknowledge_manifest_rebuild(epoch),
            _r => Err(drill_refusal()))
    }

    /// Orphaned facts (spec §2.1), for re-ingest. Not available with the
    /// model backend.
    pub fn export_orphaned(
        &self,
        range: RangeInclusive<Position>,
    ) -> Result<Vec<Fact>, QueryError> {
        by_backend!(self,
            _m => Err(QueryError::NotAvailable {
                reason: "orphaned facts are not modelled".into(),
            }),
            d => d.export_orphaned(range),
            r => r.export_orphaned(range))
    }

    /// Attaches a backup sink (spec §8 Continuous backup): probes the bucket,
    /// then uploads on the store's `kvik-backup` thread until shutdown. Not
    /// supported on the model backend. With `log.segment_size` above the
    /// default it first logs a warning through `tracing` (Q-970).
    pub async fn attach_backup<S: BackupSink + 'static>(
        &self,
        sink: S,
        key: Encryption,
    ) -> Result<(), BackupError> {
        if let StoreInner::Drill(_) = &self.inner {
            return Err(BackupError::Drill);
        }
        let StoreInner::Durable(d) = &self.inner else {
            return Err(BackupError::NotSupportedYet { what: "backup" });
        };
        if let Some(w) = d.bucket_warning() {
            tracing::warn!("{w}");
        }
        durable::backup::attach(d, Arc::new(sink), key).await
    }

    /// Restores a store onto an empty directory from a sink (spec §8
    /// Restore) and returns what it restored once every file is installed or
    /// recorded lost and the generation's first mark is written. Holds the
    /// directory's lock for the whole call. `options` is a [`RestoreMode`](crate::RestoreMode), or names the store
    /// too.
    pub async fn restore<S: BackupSink + 'static>(
        dir: impl Into<PathBuf>,
        sink: S,
        key: Encryption,
        options: impl Into<RestoreOptions>,
    ) -> Result<RestoreReport, BackupError> {
        Self::restore_in(dir, sink, key, options, crate::env::Env::system()).await
    }

    /// [`Store::restore`] on `env`'s file system, clock and entropy (`docs/api.md` Environment seams).
    pub async fn restore_in<S: BackupSink + 'static>(
        dir: impl Into<PathBuf>,
        sink: S,
        key: Encryption,
        options: impl Into<RestoreOptions>,
        env: crate::env::Env,
    ) -> Result<RestoreReport, BackupError> {
        let dir = dir.into();
        let env = env.of_store(&dir);
        durable::restore::restore(
            dir,
            sink,
            &key,
            &options.into(),
            &env,
            &durable::restore::ThreadPause,
        )
        .await
    }

    /// A drill's health: what its reader reports, with the restore's set-aside reports.
    fn drill_health(&self, r: &durable::Drill) -> Health {
        if r.is_shut() {
            return Health::Closed;
        }
        let mut reasons = match self.reader().health() {
            Health::Degraded { reasons } => reasons,
            _ => Vec::new(),
        };
        reasons.extend(r.reasons());
        if reasons.is_empty() {
            Health::Ok
        } else {
            Health::Degraded { reasons }
        }
    }

    /// The facts a restore set aside in a range, each with its series name,
    /// for re-ingest (spec §8 Restore step 1), ascending by position. Empty on a store never restored and on the
    /// model backend.
    pub fn export_set_aside(
        &self,
        range: RangeInclusive<Position>,
    ) -> Result<Vec<(String, Fact)>, BackupError> {
        by_backend!(self, _m => Ok(Vec::new()), d => d.export_set_aside(range), r => r.export_set_aside(range))
    }

    /// Recomputes the summary trees from the facts, changing no fact and no manifest record; returns when they are
    /// rebuilt. Interrupted, the next start takes it up again. Runs on the calling thread, as [`Store::settle`] (Q-8220).
    pub async fn rebuild(&self, what: Rebuild) -> Result<(), BackupError> {
        match what {
            Rebuild::Derived => {
                by_backend!(self, _m => Ok(()), d => d.rebuild_derived(), _r => Err(BackupError::Drill))
            }
        }
    }
}

/// An emit on the model backend: retried whenever the store is called again while it waits.
async fn model_emit(
    m: &Arc<Writer>,
    readings: &[Reading],
    intent: Intent,
) -> Result<Ack, EmitError> {
    let guard = WaitGuard::new(m.shared.clone());
    let mut first = true;
    let dir = m.shared.dir();
    poll_fn(|cx| {
        m.shared.with(|s| {
            let r = s.emit(m.epoch, readings, intent);
            match r {
                Ok(Ok(ack)) => {
                    s.clear_wait(guard.token);
                    Poll::Ready(Ok(ack))
                }
                Ok(Err(w)) => {
                    s.note_wait(Some(guard.token), w, first);
                    first = false;
                    s.register(cx.waker());
                    Poll::Pending
                }
                Err(e) => {
                    s.clear_wait(guard.token);
                    Poll::Ready(Err(e.emit(dir)))
                }
            }
        })
    })
    .await
}

/// Removes a waiting emit's entry when its future completes or is dropped.
struct WaitGuard {
    shared: Arc<Shared>,
    token: u64,
}

impl WaitGuard {
    fn new(shared: Arc<Shared>) -> Self {
        let token = shared.with(|s| s.wait_token());
        WaitGuard { shared, token }
    }
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        self.shared.with(|s| s.clear_wait(self.token));
    }
}

/// Re-send requests from [`Store::repairs`]; it holds no queue and recomputes from the losses at each call.
#[derive(Debug)]
pub struct Repairs {
    store: Store,
    given: std::collections::BTreeSet<(Position, Position, Position, crate::Timestamp)>,
}

/// `next` gives the next request not yet given, or `None` while none is open now; a later call may give more.
impl Iterator for Repairs {
    type Item = crate::ResendRequest;

    fn next(&mut self) -> Option<crate::ResendRequest> {
        let open = match &self.store.inner {
            StoreInner::Durable(d) => d.resend_requests(),
            StoreInner::Model(m) => m.shared.with(|s| s.resend_requests()),
            StoreInner::Drill(_) => Vec::new(),
        };
        open.into_iter()
            .find(|r| self.given.insert(crate::durable::repair::driver::key(r)))
    }
}
