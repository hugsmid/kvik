//! Calls that append an entry that is not a fact: definitions, aliases, retirements, parameter and zone changes.

use super::*;
use crate::backend::parameters;

/// What a decision under the decision lock gives a call that may append an entry: nothing to append, or the entry.
pub(super) enum Decided<T> {
    Done(T),
    Entry(Entry, T),
}

/// The entry in progress (`Decider::entry`), from its queueing on, or from before its decision if an earlier one of the
/// call was lost to another entry; however it ends, the calls waiting then decide.
struct InProgress<'a>(&'a Writer);

impl Drop for InProgress<'_> {
    fn drop(&mut self) {
        lock(&self.0.decider).entry = false;
        self.0.entry_done.notify_all();
    }
}

impl Writer {
    /// The decision lock once no entry is in progress, waited for as `call`. Every call that decides against the
    /// decision state takes it here or in [`Writer::try_decision`]: the lock is free while an entry commits, so
    /// one taken past the flag would decide without the entry.
    pub(super) fn decision(&self, call: &mut waiting::Call<'_>) -> MutexGuard<'_, Decider> {
        let mut d = lock(&self.decider);
        if d.entry {
            call.begin(Wait::EntryInProgress);
            d = self
                .entry_done
                .wait_while(d, |d| d.entry)
                .unwrap_or_else(PoisonError::into_inner);
            call.end();
        }
        d
    }

    /// The decision lock, or `None` while an entry is in progress. Another call's decision is waited for.
    pub(super) fn try_decision(&self) -> Option<MutexGuard<'_, Decider>> {
        Some(lock(&self.decider)).filter(|d| !d.entry)
    }

    /// Fails on a store that takes no writes, then as [`Writer::commit_change`].
    pub(super) fn commit_entry<T>(
        &self,
        decide: impl FnMut(&mut Decider) -> Result<Decided<T>, Error>,
    ) -> Result<T, Error> {
        self.writable()?;
        self.commit_change(decide)
    }

    /// Decides one entry under the decision lock and queues it, then waits for its acknowledgement with the lock free
    /// and [`Decider::entry`] raised, so no later decision sees an entry that is not yet durable or is made ahead of
    /// it. Applied to the registry once acknowledged; a routing change is in the registry file on return (Q-130).
    /// While the ingest queue is full it waits for room with no lock held and decides again.
    pub(super) fn commit_change<T>(
        &self,
        mut decide: impl FnMut(&mut Decider) -> Result<Decided<T>, Error>,
    ) -> Result<T, Error> {
        let mut call = self.waiting.call();
        loop {
            let mut d = self.decision(&mut call);
            let (entry, out) = match decide(&mut d)? {
                Decided::Done(out) => return Ok(out),
                Decided::Entry(entry, out) => (entry, out),
            };
            if self.commit_decided(d, entry, &mut None, &mut call)? {
                return Ok(out);
            }
        }
    }

    /// As [`Writer::commit_change`], for a decision that needs the deliverer: `prepare` makes it with the decision
    /// lock free, as the deliverer's holder may be reading the log, and it stands unless an entry was applied since.
    /// Otherwise, and after a wait for room, it is made again; once one was lost, with [`Decider::entry`] raised from
    /// before it, so that no other entry is applied in between (Q-13316). `prepare` runs the deliverer quietly: a
    /// consumer woken may make a call that waits for the entry.
    pub(super) fn commit_prepared<T>(
        &self,
        mut prepare: impl FnMut() -> Result<Decided<T>, Error>,
    ) -> Result<T, Error> {
        let mut raised = false;
        let r = self.prepare_and_commit(&mut prepare, &mut raised);
        if raised {
            self.wake_consumers();
        }
        r
    }

    /// [`Writer::commit_prepared`]; `raised`: the flag was, so that consumers are left to be woken.
    fn prepare_and_commit<T>(
        &self,
        prepare: &mut impl FnMut() -> Result<Decided<T>, Error>,
        raised: &mut bool,
    ) -> Result<T, Error> {
        let mut call = self.waiting.call();
        let mut turn: Option<InProgress<'_>> = None;
        loop {
            let applied = self.decision_in(turn.as_ref(), &mut call).applied;
            let prepared = prepare();
            if turn.is_none() {
                self.wake_consumers();
            }
            let (entry, out) = match prepared? {
                Decided::Done(out) => return Ok(out),
                Decided::Entry(entry, out) => (entry, out),
            };
            #[cfg(test)]
            pause::at(&self.dir, pause::Point::EntryPrepared);
            let mut d = self.decision_in(turn.as_ref(), &mut call);
            if d.applied == applied {
                if self.commit_decided(d, entry, &mut turn, &mut call)? {
                    return Ok(out);
                }
            } else {
                // In this hold of the lock: another entry could take the next one.
                d.entry = true;
                drop(d);
                turn = Some(InProgress(self));
                *raised = true;
            }
        }
    }

    /// The decision lock for a call that holds the flag as its `turn`, or as [`Writer::decision`].
    fn decision_in(
        &self,
        turn: Option<&InProgress<'_>>,
        call: &mut waiting::Call<'_>,
    ) -> MutexGuard<'_, Decider> {
        match turn {
            Some(_) => lock(&self.decider),
            None => self.decision(call),
        }
    }

    fn wake_consumers(&self) {
        if let Some(h) = &self.hub {
            h.wake();
        }
    }

    /// Queues the entry decided under `d` and waits for its acknowledgement; `false` when the queue was full: there is
    /// room now, and the entry has to be decided again. `turn` is the entry's flag if it is raised already; it is given
    /// up for the wait for room.
    fn commit_decided<'a>(
        &'a self,
        mut d: MutexGuard<'_, Decider>,
        entry: Entry,
        turn: &mut Option<InProgress<'a>>,
        call: &mut waiting::Call<'_>,
    ) -> Result<bool, Error> {
        self.writable()?;
        let rebuild = self
            .tree
            .is_some()
            .then(|| tree::dirty::node_changing(&d.registry, &entry))
            .flatten();
        if let Some(id) = rebuild {
            self.dirty.rebuild(id);
        }
        let r = {
            let log = self.log();
            match log.as_ref() {
                Some(log) => log.offer(vec![Item::from(entry.clone())]),
                None => Err(SubmitError::ShutDown),
            }
        };
        if r.is_err() {
            self.settle_rebuild(rebuild, Ok(None));
        }
        let pending = match r {
            Ok(p) => p,
            Err(SubmitError::Busy(LogWait::QueueFull)) => {
                drop(d);
                *turn = None;
                self.wait_room(1, call).map_err(|e| self.submit_error(e))?;
                return Ok(false);
            }
            Err(e) => return Err(self.submit_error(e)),
        };
        d.entry = true;
        // Free before the guard exists, which locks it again.
        drop(d);
        let in_progress = turn.take().unwrap_or_else(|| InProgress(self));
        #[cfg(test)]
        pause::at(&self.dir, pause::Point::EntryQueued);
        let mut done = self.entry_acknowledged(&entry, pending, rebuild);
        if matches!(entry, Entry::Routing(_)) {
            done = done.and_then(|()| self.write_registry_file());
        }
        drop(in_progress);
        if done.is_err()
            && let Some(h) = &self.hub
        {
            // A fault wakes every consumer: only now, as one may make a call that waits for the entry.
            h.run(|_, _| ());
        }
        done.map(|()| true)
    }

    /// Commits an entry as it is given.
    #[cfg(test)]
    pub(crate) fn commit_given(&self, entry: Entry) -> Result<(), Error> {
        self.commit_change(|_| Ok(Decided::Entry(entry.clone(), ())))
    }

    /// Settles the rebuild mark of an entry, as `Dirty::settle_rebuild`.
    fn settle_rebuild(
        &self,
        series: Option<u32>,
        last: Result<Option<kvik_log::writer::Position>, ()>,
    ) {
        if let Some(id) = series {
            self.dirty.settle_rebuild(id, last);
        }
    }

    fn entry_acknowledged(
        &self,
        entry: &Entry,
        pending: LogPending,
        rebuild: Option<u32>,
    ) -> Result<(), Error> {
        let r = pending.wait();
        self.settle_rebuild(
            rebuild,
            match &r {
                Ok(a) => Ok(Some(a.last)),
                Err(CommitError::OutcomeUnknown) => Err(()),
                Err(_) => Ok(None),
            },
        );
        r.map_err(|e| match e {
            CommitError::ShutDown => Error::Closed,
            CommitError::ReadOnly => Error::ReadOnly("the store is read-only".into()),
            CommitError::OutcomeUnknown => Error::SyncFailed,
        })?;
        {
            let mut d = lock(&self.decider);
            d.registry.apply(entry);
            d.applied += 1;
        }
        // Routing sees the entry now, at its position; consumers waiting are woken once the entry is no longer in
        // progress, by the next call or the `kvik-deliver` thread.
        if let Some(h) = &self.hub {
            h.run_quiet(|dl, c| dl.pump(c));
        }
        Ok(())
    }

    /// Waits as `call` for room for `len` entries in the ingest queue, holding neither a lock nor the log.
    pub(super) fn wait_room(
        &self,
        len: usize,
        call: &mut waiting::Call<'_>,
    ) -> Result<(), SubmitError> {
        let room = self
            .log()
            .as_ref()
            .map(Log::room)
            .ok_or(SubmitError::ShutDown)?;
        call.begin(Wait::QueueFull);
        let r = room.wait(len);
        call.end();
        r
    }

    pub(super) fn submit_error(&self, e: SubmitError) -> Error {
        match e {
            SubmitError::ReadOnly => Error::ReadOnly("the store is read-only".into()),
            SubmitError::ShutDown => Error::Closed,
            SubmitError::Busy(w) => Error::Internal(format!("busy: {}", wait_out(w))),
            SubmitError::Call(c) => Error::Invalid {
                field: "entry",
                reason: c.to_string(),
            },
        }
    }

    pub(crate) fn define(&self, spec: &SeriesSpec) -> Result<SeriesId, Error> {
        let lateness = self.limits.default_lateness_bound;
        // Validate before an id is taken.
        registry::definition_of(spec, 1, lateness)?;
        self.commit_entry(|d| {
            if let Some(s) = d.registry.resolve(&spec.name) {
                let new = registry::definition_of(spec, s.def.id, lateness)?;
                return match registry::difference(spec, &new, &s.in_force()) {
                    None => Ok(Decided::Done(SeriesId(s.def.id))),
                    Some(field) => Err(Error::Conflict(field)),
                };
            }
            let ceiling = self.limits.series_ceiling as usize;
            if d.registry.len() >= ceiling {
                return Err(Error::Ceiling(ceiling));
            }
            let floor = self.log().as_ref().map_or(0, |l| l.stats().max_series_id);
            let id = d
                .registry
                .next_id(floor)
                .ok_or(Error::Ceiling(u32::MAX as usize))?;
            let def = registry::definition_of(spec, id, lateness)?;
            Ok(Decided::Entry(
                Entry::Definition(Box::new(def)),
                SeriesId(id),
            ))
        })
    }

    pub(super) fn live(&self, d: &Decider, id: SeriesId) -> Result<(), Error> {
        let s = d
            .registry
            .get(id.0)
            .ok_or_else(|| Error::UnknownSeries(id.to_string()))?;
        if s.retired() {
            return Err(Error::Retired(id));
        }
        Ok(())
    }

    pub(crate) fn alias(&self, id: SeriesId, name: &str) -> Result<(), Error> {
        self.writable()?;
        self.commit_prepared(|| {
            {
                let d = lock(&self.decider);
                self.live(&d, id)?;
                convert::check_name(name)?;
                // A name the series already carries is given again: it becomes the display name, as in the model.
                if d.registry.resolve(name).is_some_and(|s| s.def.id != id.0) {
                    return Err(Error::NameInUse(name.into()));
                }
            }
            // An alias that would close a routing cycle is refused (`spec.md` §4 Routing).
            if let Some(h) = &self.hub
                && let Some(c) = h.run_quiet(|dl, c| {
                    dl.pump(c);
                    dl.view().cycle_with(None, Some((id.0, name)))
                })
            {
                return Err(Error::RouteCycle(c.join(" -> ")));
            }
            Ok(Decided::Entry(
                Entry::Alias {
                    id: id.0,
                    name: name.into(),
                },
                (),
            ))
        })
    }

    pub(crate) fn retire(&self, id: SeriesId, t_r: Timestamp) -> Result<(), Error> {
        self.commit_entry(|d| {
            let s = d
                .registry
                .get(id.0)
                .ok_or_else(|| Error::UnknownSeries(id.to_string()))?;
            // Retiring a retired series changes nothing, as in the model.
            if s.retired() {
                return Ok(Decided::Done(()));
            }
            Ok(Decided::Entry(
                Entry::Retirement {
                    id: id.0,
                    t_r: t_r.0,
                },
                (),
            ))
        })
    }

    pub(crate) fn set_parameters(
        &self,
        id: SeriesId,
        effective_from: Timestamp,
        change: &ParameterChange,
    ) -> Result<(), Error> {
        self.commit_entry(|d| {
            let s = d
                .registry
                .get(id.0)
                .ok_or_else(|| Error::UnknownSeries(id.to_string()))?;
            let new = parameters::plan(change, effective_from, &s.spec)?;
            if new == Default::default() {
                return Ok(Decided::Done(()));
            }
            let (class, period) = match new.retention {
                None => (None, None),
                Some(kvik_model::registry::RetentionClass::LongTerm) => (Some(0), None),
                Some(kvik_model::registry::RetentionClass::Diagnostic { period }) => {
                    (Some(1), Some(period))
                }
            };
            // `format.md` A.6: field 20 goes with a dated field only, and field 7 with 8 and 27.
            let dated = new.expected_interval.is_some() || new.lateness_bound.is_some();
            Ok(Decided::Entry(
                Entry::ParameterChange(LogChange {
                    id: id.0,
                    effective: dated.then_some(effective_from.0),
                    expected_interval: new.expected_interval.map(Some),
                    staleness: new.staleness.map(|n| (Some(n), s.def.staleness_set)),
                    lateness_bound: new.lateness_bound,
                    retention_class: class,
                    retention_period: period,
                    ..LogChange::default()
                }),
                (),
            ))
        })
    }

    /// Decimal series are not supported yet: a raise or a policy change names an existing series or fails.
    #[cfg(feature = "unstable")]
    pub(crate) fn decimal_only(&self, id: SeriesId) -> Result<(), Error> {
        self.writable()?;
        let d = lock(&self.decider);
        d.registry
            .get(id.0)
            .ok_or_else(|| Error::UnknownSeries(id.to_string()))?;
        Err(Error::NotSupportedYet(
            "decimal series, their scale raises and excess-precision policy",
        ))
    }

    pub(crate) fn set_site_zone(&self, zone: &ZoneName, effective: Timestamp) -> Result<(), Error> {
        self.writable()?;
        let z = zone.as_str();
        jiff::tz::TimeZone::get(z).map_err(|_| Error::UnknownZone(z.into()))?;
        if z.is_empty() || z.len() > 63 {
            return Err(Error::UnknownZone(z.into()));
        }
        self.commit_entry(|_| {
            Ok(Decided::Entry(
                Entry::SiteZone {
                    zone: z.into(),
                    effective: effective.0,
                },
                (),
            ))
        })
    }
}
