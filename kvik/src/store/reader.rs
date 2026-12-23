//! The [`Reader`] handle (`docs/api.md` Reader processes, Reading).

use super::*;
use crate::consume::Start;
use crate::durable::read::admit::{self, Slot};
use crate::read::QueryStats;
use crate::read::{Query, ReadAnswer, SessionOptions, Snapshot, Statement};
use crate::store::LiveSession;
use crate::types::{PointCheck, Position, SavedPoint};

/// A read-only handle (`docs/api.md` Reader processes, Reading). Calls are
/// blocking and take no lock on the directory; it keeps reading after the
/// writer shuts down. Reads see only committed data: durable, up to the mark,
/// with the durable backend; in memory with the model backend. `Send + Sync`
/// and cheap to clone.
#[derive(Clone, Debug)]
pub struct Reader {
    pub(super) inner: ReaderInner,
}

#[derive(Clone, Debug)]
pub(super) enum ReaderInner {
    Model(Arc<Shared>),
    /// A reader process on the durable log.
    Process(Arc<DurableReader>),
    /// The reader of a durable store's own process, opened on first use.
    Store(Arc<durable::Writer>),
}

/// Where a `Tail` from saved point `p`, judged `check`, delivers above (Q-1401, Q-10782).
pub(crate) fn judged(p: SavedPoint, check: PointCheck) -> Result<Position, QueryError> {
    match check {
        PointCheck::Kept => Ok(p.position),
        PointCheck::VoidAbove(x) => Ok(x),
        PointCheck::Unknown => Err(QueryError::UnknownPoint),
    }
}

impl Reader {
    /// A reader on the store in `config.dir`. With the model backend the
    /// store must have been opened in this process (else
    /// [`OpenError::NotAStore`]); with the durable backend it reads the
    /// directory on `config.env`'s file system, in this process or another.
    pub fn open(config: ReaderConfig) -> Result<Reader, OpenError> {
        if config.cut_max_age.is_zero() {
            return Err(OpenError::Config {
                key: "cut_max_age",
                reason: "must be above zero".into(),
            });
        }
        if !(1..=crate::config::MAX_QUERY_SLOTS).contains(&config.query_slots) {
            return Err(OpenError::Config {
                key: "query_slots",
                reason: "1 to 1,024".into(),
            });
        }
        if config.max_scan == Some(0) {
            return Err(OpenError::Config {
                key: "max_scan",
                reason: "must be above zero".into(),
            });
        }
        if config.memory < durable::LEAST_MEMORY {
            return Err(OpenError::Config {
                key: "memory",
                reason: "must be at least 32 MiB".into(),
            });
        }
        let inner = match config.backend {
            Backend::Model => {
                ReaderInner::Model(backend::find(&config.dir).map_err(|e| e.open(&config.dir))?)
            }
            Backend::Durable => {
                kvik_log::sealed_check::check_near(&*config.env.fs, &config.dir)
                    .map_err(|e| durable::store_error(&config.dir, e))?;
                ReaderInner::Process(Arc::new(
                    DurableReader::open(
                        &config.dir,
                        &config.env,
                        config.lease_refresh,
                        config.cut_max_age,
                    )?
                    .with_memory(durable::Sizes::of(config.memory))
                    .with_admission(
                        config.query_slots,
                        config.admission_wait,
                        crate::durable::read::admit::budget::Rates {
                            bytes: config.query_bytes_per_sec,
                            rows: config.query_rows_per_sec,
                            light: config.light_units_per_sec,
                        },
                    )
                    .with_repair(config.repair)
                    .with_limits(config.max_scan, config.scan_uncovered),
                ))
            }
        };
        Ok(Reader { inner })
    }

    pub(crate) fn durable(&self) -> Option<Result<Arc<DurableReader>, QueryError>> {
        match &self.inner {
            ReaderInner::Model(_) => None,
            ReaderInner::Process(r) => Some(Ok(r.clone())),
            ReaderInner::Store(w) => Some(w.reader()),
        }
    }

    /// Runs `model` on the model store, or `durable` on the durable reader.
    fn on<R>(
        &self,
        model: impl FnOnce(&Shared) -> Result<R, QueryError>,
        durable: impl FnOnce(&DurableReader) -> Result<R, QueryError>,
    ) -> Result<R, QueryError> {
        match &self.inner {
            ReaderInner::Model(s) => model(s),
            _ => durable(&*self.durable().expect("a durable reader")?),
        }
    }

    /// As [`Reader::on`] for a light call: takes a light unit first (the query design's §3.4, Q-12131).
    fn light<R>(
        &self,
        model: impl FnOnce(&Shared) -> Result<R, QueryError>,
        durable: impl FnOnce(&DurableReader) -> Result<R, QueryError>,
    ) -> Result<R, QueryError> {
        self.on(model, |r| {
            r.admit.light()?;
            durable(r)
        })
    }

    /// As [`Reader::on`], with the durable reader's handle; opening a snapshot takes a light unit.
    fn on_arc<R>(
        &self,
        model: impl FnOnce(&Shared) -> Result<R, QueryError>,
        durable: impl FnOnce(Arc<DurableReader>) -> Result<R, QueryError>,
    ) -> Result<R, QueryError> {
        match &self.inner {
            ReaderInner::Model(s) => model(s),
            _ => {
                let d = self.durable().expect("a durable reader")?;
                d.admit.light()?;
                durable(d)
            }
        }
    }

    /// As [`Reader::on_arc`] for a heavy read: admitted by a query slot before it takes its cut (the query design's
    /// §3.4); `durable` may take the slot to hold it in a stream.
    fn heavy<R>(
        &self,
        model: impl FnOnce(&Shared) -> Result<R, QueryError>,
        durable: impl FnOnce(Arc<DurableReader>, &mut Option<Slot>) -> Result<R, QueryError>,
    ) -> Result<R, QueryError> {
        match &self.inner {
            ReaderInner::Model(s) => model(s),
            _ => admit::heavy(self.durable().expect("a durable reader")?, durable),
        }
    }

    /// How the last heavy read on this reader was admitted and what it cost (`docs/api.md` Admission); `None` before
    /// the first, and with the model backend.
    pub fn last_query_stats(&self) -> Option<QueryStats> {
        match self.durable() {
            Some(Ok(r)) => r.admit.last(),
            _ => None,
        }
    }

    /// The store's id (`format.md` A.1), as read at open: no file is read and
    /// the lease is not renewed. The model backend draws one when the
    /// store is created, from the environment's entropy.
    pub fn store_id(&self) -> [u8; 16] {
        match &self.inner {
            ReaderInner::Model(s) => s.store_id(),
            ReaderInner::Process(r) => r.store_id(),
            ReaderInner::Store(w) => w.store_id(),
        }
    }

    /// Re-reads the mark, the manifest tail and the new entries, and renews
    /// the lease when its epoch changes or half of `lease_refresh` has passed.
    pub fn refresh(&self) -> Result<ReaderState, QueryError> {
        self.on(
            |s| s.with(|s| s.refresh()).map_err(|e| e.query()),
            durable::refresh,
        )
    }

    /// The position a `Tail` from `start` delivers above, lowered to the mark; `None` for `Start::Now`. A saved point
    /// is judged as `Start::Position` (Q-1401); a time `t` is the as-of position of `t - 1`, so a batch committed
    /// exactly at `t` is delivered, as for a consumer (Q-10784).
    pub(crate) fn tail_start(&self, start: Start) -> Result<Option<Position>, QueryError> {
        let at = match start {
            Start::Now => return Ok(None),
            Start::Position(p) => judged(p, self.check(p)?)?,
            Start::Time(t) => {
                let before = t.0.saturating_sub(1);
                self.on(
                    |s| {
                        s.with(|s| {
                            s.reads()
                                .position_at(before)
                                .map(crate::backend::convert::pos)
                        })
                        .map_err(|e| e.query())
                    },
                    |r| {
                        r.with_latest_again(|v| {
                            r.position_at(v, before).map(crate::durable::index_pos)
                        })
                    },
                )?
            }
        };
        Ok(Some(at.min(self.refresh()?.durable)))
    }

    /// Judges a point kept with the stamp it was read under against the resets since (spec §7 Readers, Reset stamp
    /// and saved points), after the ordinary refresh; reads no byte at the point.
    pub fn check(&self, point: SavedPoint) -> Result<PointCheck, QueryError> {
        self.light(
            |s| s.with(|s| s.check_point(point)).map_err(|e| e.query()),
            |r| r.check_point(point),
        )
    }

    /// Live state: the latest valid value, with staleness (spec §2.3).
    pub fn live(&self, id: SeriesId) -> Result<Live, QueryError> {
        self.light(
            |s| s.with(|s| s.live(id)).map_err(|e| e.query()),
            |r| durable::live(r, id),
        )
    }

    /// Static reads at one cut: live state, series and losses as of one durable position, with `now` taken once
    /// (`docs/api.md` Snapshot).
    pub fn snapshot(&self) -> Result<Snapshot, QueryError> {
        self.on_arc(
            |s| {
                s.with(|s| s.snapshot())
                    .map(Snapshot::model)
                    .map_err(|e| e.query())
            },
            Snapshot::durable,
        )
    }

    /// One statement of several heavy calls (`docs/api.md` Admission, Q-11161, Q-11280): admitted by one query slot
    /// before it takes its cut; the slot is given up when the [`Statement`] and every clone of its snapshot are dropped
    /// (Q-11689).
    pub fn statement(&self) -> Result<Statement, QueryError> {
        match &self.inner {
            ReaderInner::Model(s) => s
                .with(|s| s.snapshot())
                .map(|m| Statement::new(Snapshot::model(m)))
                .map_err(|e| e.query()),
            _ => admit::heavy_with_stats(self.durable().expect("a durable reader")?, |r, slot| {
                Ok(Statement::new(Snapshot::durable_admitted(r, slot.take())?))
            })
            .map(|(st, q)| st.admitted(Some(q))),
        }
    }

    /// A session of live reads with the default pacing (`docs/api.md` Live reads).
    pub fn session(&self) -> LiveSession {
        LiveSession::new(self, SessionOptions::default()).expect("the default options are valid")
    }

    /// A session of live reads paced by `options`; intervals below their least are [`QueryError::Invalid`].
    pub fn session_with(&self, options: SessionOptions) -> Result<LiveSession, QueryError> {
        LiveSession::new(self, options)
    }

    /// What the writer of this process wakes its live sessions with; `None` in a reader process.
    pub(crate) fn progress(&self) -> Option<kvik_log::writer::Watch> {
        match &self.inner {
            ReaderInner::Store(w) => w.progress(),
            _ => None,
        }
    }

    /// A window result (spec §6).
    pub fn window(
        &self,
        id: SeriesId,
        window: Window,
        aggregate: Aggregate,
    ) -> Result<WindowResult, QueryError> {
        self.heavy(
            |s| {
                s.with(|s| s.window(id, &window, &aggregate))
                    .map_err(|e| e.query())
            },
            |r, _| durable::window(&r, id, &window, &aggregate),
        )
    }

    /// A chart query: raw facts or buckets with count, min, max, mean and
    /// coverage.
    pub fn buckets(
        &self,
        id: SeriesId,
        range: impl Into<TimeRange>,
        resolution: Resolution,
    ) -> Result<ChartData, QueryError> {
        let range = range.into();
        self.heavy(
            |s| {
                s.with(|s| s.buckets(id, range, resolution))
                    .map_err(|e| e.query())
            },
            |r, _| durable::buckets(&r, id, range, resolution),
        )
    }

    /// Facts with `t` in a range, in a view (spec §2.3).
    pub fn facts(
        &self,
        id: SeriesId,
        range: impl Into<TimeRange>,
        view: View,
    ) -> Result<Facts, QueryError> {
        let range = range.into();
        self.heavy(
            |s| s.with(|s| s.facts(id, range, view)).map_err(|e| e.query()),
            |r, slot| Ok(durable::facts(r, id, range, view)?.hold(slot.take())),
        )
    }

    /// Facts of several series with `t` in a range, in a view, streamed in
    /// event-time order, then series, then position: one read of the log
    /// for them all (Q-1062, Q-1131).
    pub fn facts_of(
        &self,
        ids: &[SeriesId],
        range: impl Into<TimeRange>,
        view: View,
    ) -> Result<Facts, QueryError> {
        let range = range.into();
        self.heavy(
            |s| {
                let (set, _) = durable::distinct(ids);
                let held = s
                    .with(|s| {
                        set.iter()
                            .map(|id| s.facts(*id, range, view))
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .map_err(|e| e.query())?;
                let mut all = Vec::new();
                for facts in held {
                    for f in facts {
                        all.push(f?);
                    }
                }
                all.sort_by_key(|f| (f.t, f.series, f.position));
                Ok(Facts::new(all))
            },
            |r, slot| {
                durable::facts_of(r, ids, range, view).map(|f| Facts::stream(f).hold(slot.take()))
            },
        )
    }

    /// Chart queries of several series over one range, each as
    /// [`Reader::buckets`] answers it, from one read of the range (Q-1131).
    pub fn buckets_of(
        &self,
        ids: &[SeriesId],
        range: impl Into<TimeRange>,
        resolution: Resolution,
    ) -> Result<Vec<ChartData>, QueryError> {
        let range = range.into();
        self.heavy(
            |s| {
                let (set, at) = durable::distinct(ids);
                let charts = s
                    .with(|s| {
                        set.iter()
                            .map(|id| s.buckets(*id, range, resolution))
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .map_err(|e| e.query())?;
                Ok(at.iter().map(|&k| charts[k].clone()).collect())
            },
            |r, _| durable::buckets_of(&r, ids, range, resolution),
        )
    }

    /// Window results of several series over one window, each as
    /// [`Reader::window`] answers it, from one read of its span (Q-1131).
    pub fn window_of(
        &self,
        ids: &[SeriesId],
        window: Window,
        aggregate: Aggregate,
    ) -> Result<Vec<WindowResult>, QueryError> {
        self.heavy(
            |s| {
                let (set, at) = durable::distinct(ids);
                let results = s
                    .with(|s| {
                        set.iter()
                            .map(|id| s.window(*id, &window, &aggregate))
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .map_err(|e| e.query())?;
                Ok(at.iter().map(|&k| results[k].clone()).collect())
            },
            |r, _| durable::window_of(&r, ids, &window, &aggregate),
        )
    }

    /// The latest fact at or before `t` that a window can credit (not bad
    /// quality, not displaced), in a view, ignoring the staleness limit; for
    /// a versioned series the version the view selects.
    pub fn at(
        &self,
        id: SeriesId,
        t: Timestamp,
        view: View,
    ) -> Result<Option<FactRow>, QueryError> {
        let model = |s: &Shared| s.with(|s| s.at(id, t, view)).map_err(|e| e.query());
        // As of a time it may read the compacted files' commit times: heavy (Q-8327).
        if matches!(view, View::AsOfTime(_)) {
            return self.heavy(model, |r, _| durable::at(&r, id, t, view));
        }
        self.light(model, |r| durable::at(r, id, t, view))
    }

    /// The static `query` at the latest durable cut: the same as its typed call ([`Snapshot::read`] for
    /// `Latest`). `Tail` is [`QueryError::NotLive`].
    ///
    /// ```
    /// # use kvik::{Query, ReadAnswer, Reader, SeriesId, View};
    /// # fn f(reader: &Reader, id: SeriesId) -> Result<(), kvik::QueryError> {
    /// let q = Query::At { series: id, t: kvik::Timestamp(1_000), view: View::Current };
    /// if let ReadAnswer::At(row) = reader.read(&q)? {
    ///     let _ = row;
    /// }
    /// # Ok(()) }
    /// ```
    pub fn read(&self, query: &Query) -> Result<ReadAnswer, QueryError> {
        Ok(match query {
            Query::Latest(_) | Query::Facts { .. } => return self.snapshot()?.read(query),
            Query::At { series, t, view } => ReadAnswer::At(self.at(*series, *t, *view)?),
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
            q => return Err(crate::read::not_static(q)),
        })
    }

    /// A calendar day or month result in the site zone: a window over its
    /// span (spec §5.7).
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

    /// A calendar day or month result in a named IANA zone for the whole
    /// span (spec §5.7).
    pub fn calendar_in(
        &self,
        id: SeriesId,
        period: impl Into<CalendarPeriod>,
        zone: &ZoneName,
        aggregate: Aggregate,
    ) -> Result<WindowResult, QueryError> {
        let window = Window::Calendar {
            window: CalendarWindow::Period(period.into()),
            zone: Some(zone.clone()),
        };
        self.window(id, window, aggregate)
    }

    /// The interval of an interval series that contains `t`: `[start, end)`.
    pub fn interval(
        &self,
        id: SeriesId,
        t: Timestamp,
    ) -> Result<(Timestamp, Timestamp), QueryError> {
        self.light(
            |s| s.with(|s| s.interval(id, t)).map_err(|e| e.query()),
            |r| durable::interval(r, id, t),
        )
    }

    /// What the store knows about a series, by id or by name.
    pub fn series(&self, key: impl Into<SeriesKey>) -> Result<SeriesInfo, QueryError> {
        let key = key.into();
        self.light(
            |s| s.with(|s| s.series(key.clone())).map_err(|e| e.query()),
            |r| r.with_latest(|v| crate::durable::series_at(v, &key)),
        )
    }

    /// What the files report: loss reports, not the writer's counters; loss
    /// reports that cannot be read are a reason too.
    pub fn health(&self) -> Health {
        let (losses, error) = match &self.inner {
            ReaderInner::Process(r) => match r.losses() {
                Ok(v) => (v, None),
                Err(e) => (Vec::new(), Some(e.to_string())),
            },
            ReaderInner::Store(w) => w.loss_reports(),
            ReaderInner::Model(_) => (self.losses(), None),
        };
        let mut reasons: Vec<_> = losses
            .into_iter()
            .filter(|l| !l.acknowledged && l.kind == crate::health::LossKind::DataLost)
            .map(crate::health::Reason::DataLost)
            .collect();
        if let Some(error) = error {
            reasons.push(crate::health::Reason::LossesUnknown { error });
        }
        match &self.inner {
            ReaderInner::Process(r) => {
                reasons.extend(r.suspect());
                reasons.extend(r.damage_reasons());
            }
            ReaderInner::Store(w) => reasons.extend(w.suspect()),
            ReaderInner::Model(s) => reasons.extend(s.with(|s| s.suspect())),
        }
        if reasons.is_empty() {
            Health::Ok
        } else {
            Health::Degraded { reasons }
        }
    }

    /// What asks for a person (spec §8 Attention). A reader in another process reports corruptions and
    /// `StorageSuspect`, by its own `repair` keys; it knows no fault and no backup.
    pub fn attention(&self) -> Vec<crate::health::Alert> {
        match &self.inner {
            ReaderInner::Model(s) => s.with(|s| s.attention()),
            ReaderInner::Store(w) => w.attention(),
            ReaderInner::Process(r) => r.attention(),
        }
    }

    /// The refusal `Store::record_file_lost` would return, or what it would abandon, as far as a reader can tell;
    /// writes nothing. A reader in another process sees neither the chunk job nor the writer's hold (Q-9510).
    pub fn lost_check(
        &self,
        file: crate::CompactedFile,
        abandon_sources: bool,
    ) -> Result<crate::Abandoned, crate::LostRefusal> {
        match &self.inner {
            ReaderInner::Model(_) => Err(crate::LostRefusal::NotCompacted),
            ReaderInner::Store(w) => w.lost_check(file, abandon_sources),
            ReaderInner::Process(r) => r.lost_check(file, abandon_sources),
        }
    }

    /// Every loss report, for ever.
    pub fn losses(&self) -> Vec<LossReport> {
        match &self.inner {
            ReaderInner::Model(s) => s.with(|s| s.losses()),
            ReaderInner::Store(w) => w.losses(),
            ReaderInner::Process(r) => r.losses().unwrap_or_default(),
        }
    }
}
