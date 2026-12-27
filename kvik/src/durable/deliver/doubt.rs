//! What an evaluation or a delivery rests on that it did not have: facts that could not be read (Q-750), or a wide
//! window whose stored nodes were not there, so that its evaluation was put off (Q-12926). Both are `unchecked`; only
//! the first is `LocalDataUnreadable`, since the second passes by itself; a deferral that no tree can end counts as the
//! first too, and one that lasts has a reason of its own (Q-12928, [`super::lasting`]).

use super::Deliverer;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Doubt {
    /// A read met data it could not read, or a window was deferred with no tree to wait for.
    pub(super) incomplete: bool,
    /// A window evaluation was deferred.
    pub(super) deferred: bool,
}

impl Doubt {
    pub(super) fn any(self) -> bool {
        self.incomplete || self.deferred
    }

    fn passes(self) -> bool {
        self.deferred && !self.incomplete
    }
}

/// Deliveries and evaluations counted `unchecked`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Doubted {
    pub(super) deliveries: u64,
    pub(super) evaluations: u64,
    /// Of those, the ones a deferral alone made so.
    deliveries_passing: u64,
    evaluations_passing: u64,
    /// Evaluations deferred.
    pub(super) deferred: u64,
}

impl Doubted {
    pub(super) fn delivery(&mut self, d: Doubt) {
        self.deliveries += u64::from(d.any());
        self.deliveries_passing += u64::from(d.passes());
    }

    pub(super) fn evaluation(&mut self, d: Doubt) {
        self.evaluations += u64::from(d.any());
        self.evaluations_passing += u64::from(d.passes());
        self.deferred += u64::from(d.deferred);
    }

    /// Deliveries and evaluations made without data that could not be read.
    fn unreadable(&self) -> (u64, u64) {
        (
            self.deliveries - self.deliveries_passing,
            self.evaluations - self.evaluations_passing,
        )
    }
}

impl Deliverer {
    /// The doubt met since it was last taken.
    pub(super) fn take_doubt(&self) -> Doubt {
        Doubt {
            incomplete: self.incomplete.replace(false),
            deferred: self.deferred.replace(false),
        }
    }

    /// Deliveries and evaluations for `Reason::LocalDataUnreadable` (Q-750, Q-12928).
    pub(crate) fn unreadable(&self) -> (u64, u64) {
        self.doubted.unreadable()
    }
}
