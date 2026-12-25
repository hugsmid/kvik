//! What the calls that only ask read of the deliverer, copied at the end of each of its runs, so that they never wait
//! for one (Q-13316).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use kvik_log::entries::Selection;

use super::age::Committed;
use super::{Deliverer, Rt};
use crate::durable::index::pos;
use crate::durable::loss::Regions;
use crate::durable::registry::Registry;
use crate::durable::routing::View;
use crate::health::{ConsumerStats, DeliveryStats, Reason};
use crate::pattern;

/// The series a consumer may emit now.
#[derive(Debug)]
pub(crate) enum Emits {
    None,
    All,
    Ids(BTreeSet<u32>),
    /// Matched against a reading's series at the call: against every name of every series at each entry taken, a
    /// bulk definition would cost its square.
    Names(String),
}

impl Emits {
    fn of(view: &View, name: &str) -> Emits {
        match view.emits(name) {
            Selection::None => Emits::None,
            Selection::All => Emits::All,
            Selection::Ids(ids) => Emits::Ids(ids.into_iter().collect()),
            Selection::Pattern { pattern, .. } => Emits::Names(pattern),
        }
    }

    /// A pattern matches retired series too: a reading on one is refused as retired, not as undeclared.
    pub(crate) fn holds(&self, registry: &Registry, series: u32) -> bool {
        match self {
            Emits::None => false,
            Emits::All => true,
            Emits::Ids(ids) => ids.contains(&series),
            Emits::Names(p) => registry
                .get(series)
                .is_some_and(|s| s.names.iter().any(|n| pattern::matches(p, n))),
        }
    }
}

#[derive(Debug)]
struct Consumer {
    stats: ConsumerStats,
    age: Committed,
    /// A handle is live.
    bound: bool,
    emits: Arc<Emits>,
}

/// The copy. A leaf lock holds it: nothing else is taken under it, and no waker runs under it.
#[derive(Debug, Default)]
pub(crate) struct Published {
    delivery: DeliveryStats,
    unreadable: (u64, u64),
    deferral: Option<Reason>,
    unread: Regions,
    /// [`Deliverer::view_changes`] when the funnels were counted and `emits` resolved.
    view: Option<u64>,
    consumers: BTreeMap<String, Consumer>,
}

fn stats(rt: &Rt, funnels: usize) -> ConsumerStats {
    ConsumerStats {
        cursor: pos(rt.cursor),
        cursor_age: None,
        catching_up: rt.behind.is_some(),
        funnels,
        unconfirmed: rt.unconfirmed.len(),
    }
}

impl Published {
    /// Brings the copy up to `d`. Runs at every poll and confirmation: what follows from the routes is made again only
    /// when an entry was taken or a consumer is new.
    pub(super) fn update(&mut self, d: &Deliverer) {
        let delivery = d.delivery_stats();
        // Regions are only ever added, and each is counted.
        if delivery.regions_unread != self.delivery.regions_unread {
            self.unread.clone_from(&d.unread.borrow());
        }
        self.delivery = delivery;
        self.unreadable = d.unreadable();
        self.deferral = d.lasting_deferral();
        // A consumer once known stays, so an equal count is the same consumers in the same order.
        if self.view == Some(d.view_changes) && self.consumers.len() == d.consumers.len() {
            for (p, rt) in self.consumers.values_mut().zip(d.consumers.values()) {
                p.stats = stats(rt, p.stats.funnels);
                p.age = d.age_of(rt);
                p.bound = rt.handle;
            }
            return;
        }
        self.view = Some(d.view_changes);
        self.consumers = d
            .consumers
            .iter()
            .map(|(name, rt)| {
                let c = Consumer {
                    stats: stats(rt, d.view.funnels(name).count()),
                    age: d.age_of(rt),
                    bound: rt.handle,
                    emits: Arc::new(Emits::of(&d.view, name)),
                };
                (name.clone(), c)
            })
            .collect();
    }

    pub(super) fn delivery(&self) -> DeliveryStats {
        self.delivery.clone()
    }

    /// Deliveries and evaluations for `Reason::LocalDataUnreadable`, and the reason for a deferral that has lasted.
    pub(super) fn doubts(&self) -> ((u64, u64), Option<Reason>) {
        (self.unreadable, self.deferral.clone())
    }

    pub(super) fn unread(&self) -> Regions {
        self.unread.clone()
    }

    /// All but the cursor's age, with what that is worked out from.
    pub(super) fn stats(&self, name: &str) -> Option<(ConsumerStats, Committed)> {
        self.consumers.get(name).map(|c| (c.stats.clone(), c.age))
    }

    /// What a consumer bound to a live handle may emit.
    pub(super) fn emits(&self, name: &str) -> Option<Arc<Emits>> {
        self.consumers
            .get(name)
            .filter(|c| c.bound)
            .map(|c| c.emits.clone())
    }
}

#[cfg(test)]
mod tests;
