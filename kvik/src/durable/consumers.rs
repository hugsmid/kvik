//! The consumer calls of a durable store (`docs/api.md` Consuming): registering a consumer, routing changes as log
//! entries, deliveries, confirmations and a consumer's own emits. The work is in [`super::deliver`] and
//! [`super::routing`].

use std::sync::Arc;
use std::task::Waker;

use kvik_log::entries::{Entry, RouteOp, Routing, Selection, consumer_name_ok};

use super::deliver::{Ctx, CursorError, Deliverer, Hub, Polled, ReadBack};
use super::routing::{add_change, emits_in, funnel_out};
use super::{Decided, Emitted, Queued, Writer, lock};
use crate::backend::Error;
use crate::consume::{Delivery, DeliveryId, Funnel, FunnelId, Select, Start};
use crate::error::EmitError;
use crate::error::Refusal;
use crate::health::ConsumerStats;
use crate::types::{Ack, Intent, Outcome, Reading};

/// A take's hold on its name and slot, given up when the take ends however it ends.
struct Taking<'a> {
    hub: &'a Hub,
    name: &'a str,
    held: bool,
}

impl Drop for Taking<'_> {
    fn drop(&mut self) {
        if self.held {
            self.hub.run_quiet(|dl, _| dl.end_taking(self.name));
        }
    }
}

impl Writer {
    pub(super) fn hub(&self) -> Result<&Arc<Hub>, Error> {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(Error::Closed);
        }
        self.hub
            .as_ref()
            .ok_or_else(|| Error::ReadOnly("the start could not read the log".into()))
    }

    /// Notes an acknowledged emit for the deliverer, which takes its batch off the emit's path, as of now (Q-1119);
    /// with no consumer there is nothing to take it for (Q-706).
    pub(crate) fn deliver(&self, last: kvik_log::writer::Position) {
        if let Some(h) = self.hub.as_ref().filter(|h| h.has_consumers()) {
            h.acked(last);
        }
    }

    /// Runs the timers due (`spec.md` §4 Timers), after taking the batches acknowledged, and writes the cursor
    /// files that are due.
    pub(crate) fn tick(&self) {
        self.drive_repair();
        if let Some(h) = &self.hub {
            h.tick();
        }
    }

    /// Takes the batches acknowledged and runs the timers due, without a tick's cursor file writes.
    #[cfg(test)]
    pub(crate) fn run_timers(&self) {
        self.hub().unwrap().run(|d, c| {
            d.pump(c);
            d.tick(c);
        });
    }

    /// Notes that the timers due run before the call being decided, as the model backend runs them (Q-1119, Q-13317).
    /// With no consumer there is nothing to evaluate (Q-706).
    pub(crate) fn owe_timers(&self) {
        if let Some(h) = self.hub.as_ref().filter(|h| h.has_consumers()) {
            h.owe_timers();
        }
    }

    /// Writes the registry file again after a routing change (Q-130), so that a start knows every consumer from the
    /// registry file and the unsealed segments: up to the last synced mark, which the change's acknowledgement
    /// moved past it. From the deliverer's index once it has taken the log that far; the store's own reader
    /// otherwise.
    pub(super) fn write_registry_file(&self) -> Result<(), Error> {
        let mut written = lock(&self.registry_written);
        let Some(st) = self.log().as_ref().map(kvik_log::writer::Log::stats) else {
            return Err(Error::Closed);
        };
        let held = self.hub.as_ref().and_then(|h| {
            h.run_quiet(|d, c| d.routing_registry_file(c, st.mark_synced, st.max_series_id))
        });
        let file = match held {
            Some(f) => f,
            None => self
                .reader()
                .map_err(|e| Error::Internal(e.to_string()))?
                .with_latest_again(|v| {
                    Ok(v.latest().registry_file(st.mark_synced, st.max_series_id))
                })
                .map_err(|e| Error::Internal(e.to_string()))?,
        };
        let wall = self.env.clock.wall().0;
        kvik_log::registry::write(&*self.env.fs, &self.dir, self.store_id, wall, &file).map_err(
            |e| {
                let f = super::open::registry_fault(&self.dir, &e);
                *lock(&self.own_fault) = Some(f);
                // Woken once the entry is no longer in progress ([`Writer::commit_decided`]).
                if let Some(h) = &self.hub {
                    h.run_quiet(|d, _| d.wake_all_next());
                }
                Error::ReadOnly(e.to_string())
            },
        )?;
        *written = Some(st.mark_synced);
        Ok(())
    }

    /// A consumer by name (`docs/api.md` `Store::consumer`). A change of `emits` is a routing change, written first
    /// and refused if it closes a cycle.
    pub(crate) fn take_consumer(
        &self,
        name: &str,
        start: Start,
        emits: &Select,
    ) -> Result<(), Error> {
        let hub = self.hub()?.clone();
        if !consumer_name_ok(name) {
            return Err(Error::Route(
                "a consumer name is [a-z0-9][a-z0-9._-]{0,63} (format.md A.12)".into(),
            ));
        }
        if let Select::Names(p) = emits {
            crate::pattern::check(p).map_err(Error::Pattern)?;
        }
        let emits = emits_in(emits);
        // Before the pumps below (Q-706). A take refused after this leaves the flag raised for the run, which
        // only costs emits the work they would skip.
        hub.consumer_coming();
        let mut taking = Taking {
            hub: &hub,
            name,
            held: false,
        };
        let mut read = None;
        while let Some(job) = self.commit_prepared(|| {
            hub.run_quiet(|dl, c| {
                dl.pump(c);
                // Decided again after another entry or a wait for room.
                if std::mem::take(&mut taking.held) {
                    dl.end_taking(name);
                }
                if dl.is_bound(name) {
                    return Err(Error::ConsumerInUse(name.to_string()));
                }
                let view = dl.view();
                let known = view.consumers.contains_key(name);
                if view.emits(name) == emits || (!known && emits == Selection::None) {
                    return Ok(Decided::Done(None));
                }
                let change = Routing {
                    consumer: name.to_string(),
                    op: RouteOp::Emits,
                    funnel: None,
                    selection: None,
                    operator: None,
                    emits: emits.clone(),
                    condition: None,
                    gate: None,
                };
                if let Some(cycle) = view.cycle_with(Some(&change), None) {
                    return Err(Error::RouteCycle(cycle.join(" -> ")));
                }
                if let Some(job) = dl.start_job(name, start, read.as_ref()) {
                    return Ok(Decided::Done(Some(job)));
                }
                // Nothing the take below refuses may be found once the change is committed.
                dl.begin_taking(name, start, read.as_ref())?;
                taking.held = true;
                Ok(Decided::Entry(Entry::Routing(Box::new(change)), None))
            })
        })? {
            read = Some(hub.read_start(&job)?);
        }
        #[cfg(test)]
        super::pause::at(&self.dir, super::pause::Point::TakeCommitted);
        #[cfg(test)]
        super::pause::at(&self.dir, super::pause::Point::BeforeDeliverer);
        let mut starter = hub.starter(name);
        let set_up = |dl: &mut Deliverer, c: &Ctx<'_>| {
            #[cfg(test)]
            super::pause::at(&self.dir, super::pause::Point::SetUpPump);
            self.hub()?;
            dl.pump(c);
            Ok(())
        };
        let written = hub.take(name, start, read, set_up, |dl| {
            if std::mem::take(&mut taking.held) {
                dl.end_taking(name);
            }
        })?;
        #[cfg(test)]
        super::pause::at(&self.dir, super::pause::Point::TakeSetUp);
        starter.judge(None);
        drop(starter);
        self.written(written)
    }

    /// Adds a funnel: a routing change that takes effect at its position.
    pub(crate) fn route(&self, name: &str, funnel: &Funnel) -> Result<FunnelId, Error> {
        let hub = self.hub()?.clone();
        self.writable()?;
        let id = self.commit_prepared(|| {
            hub.run_quiet(|dl, c| {
                dl.pump(c);
                if !dl.is_bound(name) {
                    return Err(Error::Closed);
                }
                // Before the shortcut below, so that a funnel stored with a pattern the grammar refuses is refused when
                // routed again (Q-670 (b)).
                if let Select::Names(p) = &funnel.series {
                    crate::pattern::check(p).map_err(Error::Pattern)?;
                }
                let view = dl.view();
                // The same definition again (a consumer that routes at every start) is the funnel in force, with its
                // latch (Q-91 (c)).
                if let Some((id, _)) = view
                    .funnels(name)
                    .find(|(_, f)| funnel_out(f, &view.registry) == *funnel)
                {
                    return Ok(Decided::Done(FunnelId(id)));
                }
                let id = view.consumers.get(name).map_or(0, |r| r.max_funnel) + 1;
                let change = add_change(
                    &view.registry,
                    name,
                    id,
                    funnel,
                    view.emits(name),
                    self.tree.is_some(),
                )?;
                if let Some(cycle) = view.cycle_with(Some(&change), None) {
                    return Err(Error::RouteCycle(cycle.join(" -> ")));
                }
                Ok(Decided::Entry(
                    Entry::Routing(Box::new(change)),
                    FunnelId(id),
                ))
            })
        })?;
        hub.run(|_, _| ());
        Ok(id)
    }

    /// Removes a funnel: a routing change; its latch is dropped.
    pub(crate) fn unroute(&self, name: &str, funnel: FunnelId) -> Result<(), Error> {
        let hub = self.hub()?.clone();
        self.writable()?;
        self.commit_prepared(|| {
            hub.run_quiet(|dl, c| {
                dl.pump(c);
                if !dl.is_bound(name) {
                    return Err(Error::Closed);
                }
                let view = dl.view();
                if !view.funnels(name).any(|(id, _)| id == funnel.0) {
                    return Err(Error::Route("no such funnel".into()));
                }
                let change = Routing {
                    consumer: name.to_string(),
                    op: RouteOp::Remove,
                    funnel: Some(funnel.0),
                    selection: None,
                    operator: None,
                    emits: view.emits(name),
                    condition: None,
                    gate: None,
                };
                Ok(Decided::Entry(Entry::Routing(Box::new(change)), ()))
            })
        })?;
        hub.run(|dl, _| dl.forget_latch(name, funnel.0));
        Ok(())
    }

    /// The funnels in force.
    pub(crate) fn routes(&self, name: &str) -> Result<Vec<(FunnelId, Funnel)>, Error> {
        self.hub()?.run(|dl, c| {
            dl.pump(c);
            dl.routes(name)
        })
    }

    /// The next delivery if one is ready; registers `waker` to wake when one may be.
    pub(crate) fn poll_delivery(
        &self,
        name: &str,
        waker: Option<&Waker>,
    ) -> Result<Option<Delivery>, Error> {
        let hub = self.hub()?;
        let mut polled = hub.run(|dl, c| {
            dl.pump(c);
            self.poll_step(hub, dl, name, None, waker, c)
        });
        loop {
            // Also between the reads of a long catch-up.
            self.hub()?;
            let job = match polled? {
                Polled::Ready(d) => return Ok(Some(d)),
                Polled::Nothing => return Ok(None),
                Polled::Read(job) => job,
            };
            polled = hub.read_back(job, |dl, read, c| {
                self.poll_step(hub, dl, name, Some(read), waker, c)
            });
        }
    }

    /// A poll in one turn of the deliverer, `read` being the read of the log the turn before asked for. On a store with
    /// a fault, a consumer nothing is ready for and nothing owed is refused with it (Q-13321). With nothing ready,
    /// `waker` is registered in the same turn, so that a fault set since the turn began wakes it.
    fn poll_step(
        &self,
        hub: &Hub,
        dl: &mut Deliverer,
        name: &str,
        read: Option<ReadBack>,
        waker: Option<&Waker>,
        c: &Ctx<'_>,
    ) -> Result<Polled, Error> {
        let fault = c.fault.map(|f| self.fault_of(f));
        if dl.cursor_failed() && dl.is_bound(name) {
            return Err(fault.map_or_else(
                || Error::ReadOnly("a cursor file write failed".into()),
                Error::Fault,
            ));
        }
        dl.note_fault(fault.is_some(), c);
        if fault.is_some() {
            if read.is_none() {
                // Also for a consumer whose poll stops before its timers: what is owed is judged once they have run.
                dl.tick(c);
            } else {
                // Batches committed during the read come before the end too.
                dl.pump(c);
            }
        }
        let polled = dl.poll(name, read, waker.is_some(), c)?;
        if let Polled::Nothing = polled {
            if let Some(f) = fault
                && !hub.owes(dl, name, c)
            {
                return Err(Error::Fault(f));
            }
            if let Some(w) = waker {
                dl.register(name, w);
            }
        }
        Ok(polled)
    }

    /// Confirms a delivery and those handed out before it.
    pub(crate) fn confirm(&self, name: &str, id: DeliveryId) -> Result<(), Error> {
        let hub = self.hub()?;
        #[cfg(test)]
        super::pause::at(&self.dir, super::pause::Point::BeforeDeliverer);
        // Checked again once the deliverer is held: a shutdown may have written the last cursor files (Q-13298).
        let written = hub.confirm(name, id, || self.hub().map(|_| ()))?;
        self.written(written)
    }

    /// Answers a call whose cursor file write is over. One a shutdown kept from being written is not promised: a clean
    /// one writes it last, a faulted one never (Q-13298).
    fn written(&self, r: Result<bool, CursorError>) -> Result<(), Error> {
        // The fault health and `try_next` name, whatever refused the write.
        let named = |e| {
            let fault = self.fault().map(|f| Error::Fault(self.fault_of(&f)));
            fault.unwrap_or_else(|| Error::from(e))
        };
        if !r.map_err(named)? {
            self.hub()?;
        }
        Ok(())
    }

    /// The handle was dropped.
    pub(crate) fn release(&self, name: &str) {
        if let Some(h) = &self.hub {
            h.run(|dl, _| dl.release(name));
        }
    }

    /// Per-consumer statistics.
    pub(crate) fn consumer_stats(&self, name: &str) -> Option<ConsumerStats> {
        self.hub.as_ref()?.consumer_stats(name)
    }

    /// Readings a consumer emits through its own handle (`spec.md` §4 Routing): a reading on a series outside its
    /// `emits` is refused [`Refusal::NotDeclared`] and counted; the others are emitted without waiting.
    pub(crate) fn consumer_emit(
        self: &Arc<Self>,
        name: &str,
        readings: &[Reading],
    ) -> Result<Emitted, EmitError> {
        let hub = self.hub().map_err(|e| e.emit(&self.dir))?;
        // A routing change or a definition is published before the call that made it returns.
        let emits = hub
            .emits(name)
            .ok_or_else(|| Error::Closed.emit(&self.dir))?;
        let declared: Vec<bool> = {
            let d = lock(&self.decider);
            let holds = |r: &Reading| emits.holds(&d.registry, r.series.0);
            readings.iter().map(holds).collect()
        };
        {
            let mut c = lock(&self.counters);
            for (r, ok) in readings.iter().zip(&declared) {
                if !ok {
                    *c.series
                        .entry(r.series.0)
                        .or_default()
                        .refused
                        .entry(Refusal::NotDeclared)
                        .or_insert(0) += 1;
                }
            }
        }
        let subset: Vec<Reading> = readings
            .iter()
            .zip(&declared)
            .filter(|(_, ok)| **ok)
            .map(|(r, _)| r.clone())
            .collect();
        let splice = move |ack: Ack| {
            let mut got = ack.outcomes.into_iter();
            Ack::new(
                declared
                    .iter()
                    .map(|ok| {
                        if *ok {
                            got.next().unwrap_or(Outcome::Refused(Refusal::NotDeclared))
                        } else {
                            Outcome::Refused(Refusal::NotDeclared)
                        }
                    })
                    .collect(),
            )
        };
        if subset.is_empty() {
            return Ok(Emitted::Ready(splice(Ack::new(Vec::new()))));
        }
        Ok(match self.emit(&subset, Intent::Normal, false)? {
            Emitted::Ready(ack) => Emitted::Ready(splice(ack)),
            Emitted::Queued(q) => {
                let Queued { completion, finish } = q;
                Emitted::Queued(Queued {
                    completion,
                    finish: Box::new(move |r| finish(r).map(splice)),
                })
            }
        })
    }
}

#[cfg(test)]
mod take_tests;
#[cfg(test)]
mod timer_tests;
#[cfg(test)]
mod turn_tests;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    use kvik_log::entries::{Entry, RouteOp, Routing, Selection};

    use super::super::{Emitted, Writer};
    use crate::backend::Error;
    use crate::config::{LogConfig, StoreConfig};
    use crate::consume::{DeliveryKind, Funnel, Select, Start};
    use crate::env::{Env, ManualClock, MemFs};
    use crate::error::PatternError;
    use crate::series::{Kind, SeriesSpec, ValueType};
    use crate::types::{Intent, Reading, SeriesId, Value};

    fn emit(w: &Arc<Writer>, id: SeriesId, clock: &ManualClock) {
        let r = [Reading::new(id, clock.wall(), Value::F64(1.0))];
        if let Emitted::Queued(mut q) = w.emit(&r, Intent::Normal, true).unwrap() {
            let mut cx = Context::from_waker(Waker::noop());
            loop {
                if let Poll::Ready(r) = q.poll(&mut cx) {
                    q.finish(r).unwrap();
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// Q-670 (b): a funnel a log holds with a pattern the grammar refuses stays in force and is read as built, each
    /// segment a literal; routing it again is refused, not taken as the funnel in force (Q-91 (c)).
    #[test]
    fn a_stored_funnel_with_a_refused_pattern_is_read_literally_and_refused_when_routed_again() {
        let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
        let mut env = Env::test(clock.clone());
        env.fs = Arc::new(MemFs::new());
        env.background_timers = false;
        let log = LogConfig {
            segment_size: 16 << 20,
            ..LogConfig::default()
        };
        let config = StoreConfig::new(PathBuf::from("durable-unit/refused-pattern"), "UTC")
            .create_if_missing(true)
            .env(env)
            .log(log);
        let gauge = |name: &str| {
            SeriesSpec::new(
                name,
                Kind::Gauge {
                    value: ValueType::F64,
                },
                "W",
            )
        };
        let wide = "plant/line-*/power";
        let w = Writer::open(&config).unwrap();
        let line = w.define(&gauge("plant/line-1/power")).unwrap();
        let literal = w.define(&gauge(wide)).unwrap();
        w.take_consumer("c", Start::Now, &Select::None).unwrap();
        let change = Routing {
            consumer: "c".into(),
            op: RouteOp::Add,
            funnel: Some(1),
            selection: Some(Selection::Pattern {
                pattern: wide.into(),
                resolved: Vec::new(),
            }),
            operator: None,
            emits: Selection::None,
            condition: None,
            gate: None,
        };
        w.commit_given(Entry::Routing(Box::new(change))).unwrap();
        w.release("c");
        w.shutdown().unwrap();
        drop(w);

        let w = Writer::open(&config).unwrap();
        w.take_consumer("c", Start::Now, &Select::None).unwrap();
        let funnel = Funnel::facts(Select::Names(wide.into()));
        let routes = w.routes("c").unwrap();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].1, funnel);
        assert!(matches!(
            w.route("c", &funnel),
            Err(Error::Pattern(PatternError::PartialWildcard))
        ));
        emit(&w, line, &clock);
        emit(&w, literal, &clock);
        let mut got = Vec::new();
        while let Some(d) = w.poll_delivery("c", None).unwrap() {
            w.confirm("c", d.id).unwrap();
            if let DeliveryKind::Fact(f) = d.kind {
                got.push(f.series);
            }
        }
        assert_eq!(got, vec![literal]);
        w.shutdown().unwrap();
    }
}
