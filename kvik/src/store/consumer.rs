//! The [`Consumer`] handle (`docs/api.md` Consuming).

use super::*;

/// A consumer: its funnels, deliveries and confirmations (spec §4). `Send`,
/// not `Clone`; it holds a share of the store.
///
/// Deliveries are at least once: de-duplicate fact deliveries by position and
/// condition deliveries by funnel and sequence. A consumer that emits
/// readings uses [`Consumer::try_emit`], never the store's handle.
#[derive(Debug)]
pub struct Consumer {
    pub(super) inner: ConsumerInner,
    pub(super) name: String,
}

#[derive(Debug)]
pub(super) enum ConsumerInner {
    Model(Arc<Writer>),
    Durable(Arc<durable::Writer>),
}

impl Consumer {
    fn dir(&self) -> &Path {
        match &self.inner {
            ConsumerInner::Model(w) => w.shared.dir(),
            ConsumerInner::Durable(d) => d.dir(),
        }
    }

    /// The consumer's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Adds a funnel; a log entry that takes effect at its position. A funnel
    /// equal to one in force is that funnel: its id is returned and nothing
    /// is written (Q-91 (c)).
    pub async fn route(&self, funnel: Funnel) -> Result<FunnelId, ConsumerError> {
        match &self.inner {
            ConsumerInner::Model(w) => w.shared.with(|s| s.route(w.epoch, &self.name, funnel)),
            ConsumerInner::Durable(d) => d.route(&self.name, &funnel),
        }
        .map_err(|e| e.consumer(self.dir()))
    }

    /// Removes a funnel; a log entry that takes effect at its position.
    pub async fn unroute(&self, funnel: FunnelId) -> Result<(), ConsumerError> {
        match &self.inner {
            ConsumerInner::Model(w) => w.shared.with(|s| s.unroute(w.epoch, &self.name, funnel)),
            ConsumerInner::Durable(d) => d.unroute(&self.name, funnel),
        }
        .map_err(|e| e.consumer(self.dir()))
    }

    /// The funnels in force.
    pub fn routes(&self) -> Result<Vec<(FunnelId, Funnel)>, ConsumerError> {
        match &self.inner {
            ConsumerInner::Model(w) => w.shared.with(|s| s.routes(w.epoch, &self.name)),
            ConsumerInner::Durable(d) => d.routes(&self.name),
        }
        .map_err(|e| e.consumer(self.dir()))
    }

    /// Watches a gate under a name (spec §6 Gates); a log entry that takes effect at its position. An equal gate
    /// under the name is the gate in force: its id is returned and nothing is written.
    pub async fn watch(&self, name: &str, gate: Gate) -> Result<GateId, ConsumerError> {
        match &self.inner {
            ConsumerInner::Model(w) => w.shared.with(|s| s.watch(w.epoch, &self.name, name, gate)),
            ConsumerInner::Durable(d) => d.watch(&self.name, name, &gate),
        }
        .map_err(|e| e.consumer(self.dir()))
    }

    /// Unwatches the gate under a name; a log entry that takes effect at its position.
    pub async fn unwatch(&self, name: &str) -> Result<(), ConsumerError> {
        match &self.inner {
            ConsumerInner::Model(w) => w.shared.with(|s| s.unwatch(w.epoch, &self.name, name)),
            ConsumerInner::Durable(d) => d.unwatch(&self.name, name),
        }
        .map_err(|e| e.consumer(self.dir()))
    }

    /// The gates in force, with their names (series by id).
    pub fn gates(&self) -> Result<Vec<(GateId, String, Gate)>, ConsumerError> {
        match &self.inner {
            ConsumerInner::Model(w) => w.shared.with(|s| s.gates(w.epoch, &self.name)),
            ConsumerInner::Durable(d) => d.gates(&self.name),
        }
        .map_err(|e| e.consumer(self.dir()))
    }

    /// The next delivery, waiting for one; `None` when no more will come.
    /// After `None`, call [`Consumer::try_next`]: `Err(ConsumerError::Closed)`
    /// is a clean close, anything else a fault.
    ///
    /// A fault of the store wakes it. It then still gives what is ready and
    /// what the consumer's timers owe, such as a stale-for trigger, before
    /// `None` (spec §4 Timers); after a failed cursor file write, nothing.
    ///
    /// At most [`Limits::consumer_queue`](crate::Limits::consumer_queue)
    /// deliveries are handed out and not confirmed: at the bound it waits
    /// until a confirmation frees room, so confirm at least once every
    /// `consumer_queue` deliveries, and never from a task that first awaits
    /// another `next`. The parts of one resync are handed out whole.
    ///
    /// With the model backend nothing runs in the background: a waiting call
    /// is woken by the next emit, routing change, confirmation or
    /// [`Store::tick`]. With the durable backend it is woken when a batch is
    /// acknowledged, by the timers, by a fault, and a second after a read of
    /// the log it needs failed.
    pub async fn next(&mut self) -> Option<Delivery> {
        poll_fn(|cx| match &self.inner {
            ConsumerInner::Model(w) => {
                w.shared
                    .with(|s| match s.poll_delivery(w.epoch, &self.name) {
                        Ok(Some(d)) => Poll::Ready(Some(d)),
                        Ok(None) => {
                            s.register(Some(&self.name), cx.waker());
                            Poll::Pending
                        }
                        Err(_) => Poll::Ready(None),
                    })
            }
            ConsumerInner::Durable(d) => match d.poll_delivery(&self.name, Some(cx.waker())) {
                Ok(Some(x)) => Poll::Ready(Some(x)),
                Ok(None) => Poll::Pending,
                Err(_) => Poll::Ready(None),
            },
        })
        .await
    }

    /// The next delivery if one is ready, without waiting for one; a consumer
    /// that is behind reads the log for it. `Ok(None)` too at the bound on
    /// unconfirmed deliveries, until a confirmation frees room
    /// ([`Consumer::next`]). `Err(ConsumerError::Write)` with the store's
    /// fault once nothing is ready nor owed after one.
    pub fn try_next(&mut self) -> Result<Option<Delivery>, ConsumerError> {
        match &self.inner {
            ConsumerInner::Model(w) => w.shared.with(|s| s.poll_delivery(w.epoch, &self.name)),
            ConsumerInner::Durable(d) => d.poll_delivery(&self.name, None),
        }
        .map_err(|e| e.consumer(self.dir()))
    }

    /// Confirms a delivery and every delivery received before it. A resync is
    /// confirmed by its last part; nothing further is delivered until then.
    /// Confirm at least once every
    /// [`Limits::consumer_queue`](crate::Limits::consumer_queue) deliveries:
    /// at most that many are handed out and not confirmed.
    pub async fn confirm(&self, id: DeliveryId) -> Result<(), ConsumerError> {
        match &self.inner {
            ConsumerInner::Model(w) => w.shared.with(|s| s.confirm(w.epoch, &self.name, id)),
            ConsumerInner::Durable(d) => d.confirm(&self.name, id),
        }
        .map_err(|e| e.consumer(self.dir()))
    }

    /// Emits readings on behalf of this consumer, without waiting (spec §4
    /// Concurrency): a reading on a series outside its `emits` is refused
    /// [`Refusal::NotDeclared`](crate::Refusal::NotDeclared). With the model
    /// backend a consumer emits nothing, so every reading is refused.
    pub fn try_emit(&self, readings: &[Reading]) -> Result<Pending, EmitError> {
        match &self.inner {
            ConsumerInner::Model(w) => w
                .shared
                .with(|s| s.consumer_emit(w.epoch, &self.name, readings))
                .map(|ack| Pending::ready(Ok(ack)))
                .map_err(|e| e.emit(self.dir())),
            ConsumerInner::Durable(d) => match d.consumer_emit(&self.name, readings)? {
                Emitted::Ready(ack) => Ok(Pending::ready(Ok(ack))),
                Emitted::Queued(q) => Ok(Pending::queued(q)),
            },
        }
    }
}

impl Drop for Consumer {
    fn drop(&mut self) {
        match &self.inner {
            ConsumerInner::Model(w) => w.shared.with(|s| s.release(w.epoch, &self.name)),
            ConsumerInner::Durable(d) => d.release(&self.name),
        }
    }
}
