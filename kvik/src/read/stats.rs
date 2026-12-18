//! What a heavy read cost and how it was admitted (the query design's §3.4, A1.5).

use std::sync::Arc;
use std::time::Duration;

use super::{Facts, FactsInner};

/// How a heavy read was admitted (Q-8337).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Admission {
    /// By one of the store's slot files: bounded across every process that uses them.
    Shared,
    /// By this process's own semaphore of [`ReaderConfig::query_slots`](crate::ReaderConfig::query_slots): the
    /// store had no slot file this reader could open and lock, so the bound holds for this process only.
    Local,
}

/// What the last heavy read of a reader cost (`docs/api.md` Admission).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct QueryStats {
    /// How the read was admitted.
    pub admission: Admission,
    /// How long it waited for a slot, on the reader's clock.
    pub waited: Duration,
    /// Compacted files read to place an as-of time below the kept log (Q-8327).
    pub as_of_files: u64,
}

impl Facts {
    /// Holds `slot` until the stream ends; the model's facts are in memory and hold none.
    pub(crate) fn hold(mut self, slot: Option<crate::durable::read::admit::Slot>) -> Self {
        if let FactsInner::Stream(s) = &mut self.inner {
            s.hold(slot);
        }
        self
    }

    /// Keeps a statement's slot until the stream drops (Q-11689).
    pub(crate) fn keep(mut self, slot: Option<Arc<crate::durable::read::admit::Slot>>) -> Self {
        if let FactsInner::Stream(s) = &mut self.inner {
            s.keep(slot);
        }
        self
    }
}
