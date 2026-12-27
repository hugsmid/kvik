//! What a reader in the writer's process may take from the tree: the root in force and what is dirty over it, from one
//! lock (Q-12932). A mark is made before its fact is offered and goes only with the root that covers the fact, so a
//! quarter-hour without one holds exactly the root's node at any position from that root's K on.

use std::collections::BTreeSet;
use std::sync::Arc;

use kvik_log::writer::Position as LogPos;
use kvik_tree::floor_or_least;
use kvik_tree::root::Root;
use kvik_tree::set::{DAY, QUARTER};

use super::{Day, Dirty, Key, State, day_of};
use crate::durable::lock;

/// The root in force and the marks of one series over it, in a range.
#[derive(Debug)]
pub(crate) struct DirtyIn {
    pub(crate) root: Arc<Root>,
    /// The series is marked for rebuilding.
    pub(crate) whole: bool,
    /// Days marked, ascending.
    pub(crate) days: Vec<i64>,
    /// Quarter-hours marked on their own, ascending.
    pub(crate) quarters: Vec<i64>,
}

impl DirtyIn {
    /// Whether quarter-hour `q` of the range is dirty: at itself, its day or its series.
    pub(crate) fn marks(&self, q: i64) -> bool {
        self.whole
            || self.days.binary_search(&day_of(q)).is_ok()
            || self.quarters.binary_search(&q).is_ok()
    }
}

impl State {
    /// Replaces the root in force by a newer one; nothing before the first is given to [`Dirty::serve_from`].
    fn root_moved(&mut self, root: &Root) {
        if let Some(r) = &mut self.root
            && r.seq != root.seq
        {
            *r = Arc::new(root.clone());
        }
    }

    pub(super) fn clear(&mut self, keys: &[Key], days: &[Day], series: &BTreeSet<u32>, k: LogPos) {
        for key in keys {
            if self.keys.get(key).is_some_and(|m| m.within(k)) {
                self.remove_key(key);
            }
        }
        for d in days {
            if self.days.get(d).is_some_and(|m| m.within(k)) {
                self.remove_day(d);
            }
        }
        self.rebuild
            .retain(|x, m| !(series.contains(x) && m.within(k)));
    }

    fn quarters_in(&self, series: u32, from: i64, to: i64) -> Vec<i64> {
        if !self.key_count.contains_key(&series) {
            return Vec::new();
        }
        let from = floor_or_least(from, QUARTER);
        let range = usize::try_from(to.saturating_sub(from) / QUARTER).unwrap_or(usize::MAX);
        if range > self.keys.len() {
            let mut v: Vec<i64> = self
                .keys
                .keys()
                .filter(|(s, q)| *s == series && from <= *q && *q < to)
                .map(|(_, q)| *q)
                .collect();
            v.sort_unstable();
            return v;
        }
        let mut v = Vec::new();
        let mut q = from;
        while q < to {
            if self.keys.contains_key(&(series, q)) {
                v.push(q);
            }
            q = q.saturating_add(QUARTER);
        }
        v
    }
}

impl Dirty {
    /// The set is complete over `root`: every fact above its K is marked. [`Dirty::dirty_in`] answers from now on.
    pub(crate) fn serve_from(&self, root: &Root) {
        lock(&self.0).root = Some(Arc::new(root.clone()));
    }

    /// The files' root is now `root`, with every mark as it was: a merge, a rebuild or a discard.
    pub(crate) fn root_moved(&self, root: &Root) {
        lock(&self.0).root_moved(root);
    }

    /// After a checkpoint at `k` published `root` with `keys` and `days` brought up to it and `series` recorded as
    /// rebuilding: clears each mark no unsettled call made and none settled above `k`. The root changes under the same
    /// lock, or a reader could find a mark gone and still hold the root without its fact.
    pub(crate) fn checkpointed(
        &self,
        (keys, days, series): (&[Key], &[Day], &BTreeSet<u32>),
        k: LogPos,
        root: &Root,
    ) {
        let mut s = lock(&self.0);
        s.root_moved(root);
        s.clear(keys, days, series, k);
    }

    /// The root in force with what is dirty of `series` over the quarter-hours that touch `[from, to)`; `None` until
    /// the set is complete.
    pub(crate) fn dirty_in(&self, series: u32, from: i64, to: i64) -> Option<DirtyIn> {
        let s = lock(&self.0);
        let root = s.root.clone()?;
        let whole = s.rebuild.contains_key(&series);
        let days = if s.day_count.contains_key(&series) && from < to {
            s.days
                .range((series, floor_or_least(from, DAY))..(series, to))
                .map(|(d, _)| d.1)
                .collect()
        } else {
            Vec::new()
        };
        Some(DirtyIn {
            root,
            whole,
            days,
            quarters: s.quarters_in(series, from, to),
        })
    }
}

#[cfg(test)]
#[path = "within_tests.rs"]
mod tests;
