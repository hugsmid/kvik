//! The reader-side [`Source`] of a live rolling `Window` (the query design's bounded-range rule, QE-7): each request is
//! a static read of current, good readings at a batch's cut, kept within one grant of the reader's cap.

use std::sync::Arc;

use kvik_log::writer::Position as LogPos;
use kvik_tree as kt;

use super::super::read::source::{FactStream, Plan, search_back};
use super::super::read::view::View;
use super::super::reader::DurableReader;
use super::super::reader::facts::plan;
use super::super::registry::Series;
use super::stream::{readable, reading};
use crate::error::QueryError;
use crate::fold::Reading;
use crate::read::View as ReadView;
use crate::types::SeriesId;
use crate::wfold::{Source, Sourced};

#[cfg(test)]
thread_local! {
    /// A smaller grant for the tests of a range above it; and the source requests made on this thread.
    pub(crate) static ROOM: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    pub(crate) static ASKED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The bytes of readings one grant of `granted` row bytes may hold.
pub(crate) fn room(granted: u64) -> u64 {
    #[cfg(test)]
    if let Some(r) = ROOM.with(std::cell::Cell::get) {
        return r.min(granted);
    }
    granted
}

/// Bytes a reading holds in a source's answer.
pub(crate) fn reading_size(r: &Reading) -> u64 {
    let text = match &r.1 {
        kt::Value::Text(t) => t.len(),
        _ => 0,
    };
    (std::mem::size_of::<Reading>() + text) as u64
}

/// Reads one series at `v`'s cut, no further than `bound`.
pub(crate) struct AtCut<'a> {
    r: &'a Arc<DurableReader>,
    v: &'a Arc<View>,
    plan: Plan,
    states: usize,
}

impl<'a> AtCut<'a> {
    /// A source for `series` at `v`'s cut, bounded by `bound`.
    pub(crate) fn new(
        r: &'a Arc<DurableReader>,
        (v, bound): (&'a Arc<View>, Option<LogPos>),
        series: &Series,
    ) -> Result<Self, QueryError> {
        let mut plan = plan(r, v, &[SeriesId(series.def.id)], ReadView::Current)?;
        if let Some(b) = bound {
            plan.bound = plan.bound.min(b);
        }
        Ok(AtCut {
            r,
            v,
            plan,
            states: series.def.state_names.len(),
        })
    }

    fn read(&self, from: i64, to: i64) -> Result<Option<Sourced>, QueryError> {
        let grant = self.r.memory().admit();
        let room = room(grant.rows());
        let states = self.states;
        let before = match from {
            i64::MIN => None,
            a => search_back(self.r, self.v, &self.plan, a - 1, &|f| readable(states, f))?
                .and_then(|f| reading(states, f)),
        };
        let mut within = Vec::new();
        let mut held = 0u64;
        if to > from {
            let stream = FactStream::new(
                self.r.clone(),
                self.v.clone(),
                self.plan.clone(),
                from,
                to - 1,
            );
            for f in stream {
                let Some(x) = reading(states, f?) else {
                    continue;
                };
                held += reading_size(&x);
                if held > room {
                    return Ok(None);
                }
                within.push(x);
            }
        }
        drop(grant);
        Ok(Some(Sourced {
            before,
            within,
            complete: true,
        }))
    }
}

impl Source for AtCut<'_> {
    fn readings(&mut self, _series: u32, from: i64, to: i64) -> Sourced {
        #[cfg(test)]
        ASKED.with(|c| c.set(c.get() + 1));
        // A range above the grant, a refusal or a failed read: the fold reads again at a later evaluation.
        self.read(from, to).ok().flatten().unwrap_or_default()
    }
}
