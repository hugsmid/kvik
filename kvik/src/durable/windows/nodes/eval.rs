//! Evaluating planned buckets from stored nodes and fetched facts.

use km::registry::Timing;
use kvik_log::writer::Position;
use kvik_model as km;
use kvik_tree as kt;
use kvik_tree::set::{Version, covered, floor_of};

use super::super::super::read::source::search_back_each;
use super::super::super::read::view::View;
use super::super::super::reader::DurableReader;
use super::super::super::reader::facts::plan;
use super::super::super::tree::read::Miss;
use super::super::stream::{needs_last, readable, reading};
use super::plan::{Eval, Piece};
use super::{Bucket, Chart, LEVEL, MINUTE_LEVEL, Spanned, floor_q};
#[cfg(test)]
use super::{MINUTES_USED, NODES_USED};
use crate::error::QueryError;
use crate::fold::Reading;
use crate::read::View as ReadView;
use crate::types::SeriesId;

impl Chart<'_> {
    /// The chart from its planned buckets and fetched readings.
    pub(super) fn evaluate(
        &self,
        r: &DurableReader,
        v: &View,
        spans: &[(i64, i64)],
        buckets: Vec<Bucket>,
        a: i64,
    ) -> Result<Result<Vec<Spanned>, Miss>, QueryError> {
        let nodes = match self.minute_nodes(&buckets) {
            Ok(n) => n,
            Err(m) => return Ok(Err(m)),
        };
        let mut last = if needs_last(&self.p, a, self.now) {
            match self.prior(r, v, a)? {
                Ok(l) => l,
                Err(m) => return Ok(Err(m)),
            }
        } else {
            None
        };
        let floor = floor_of(&self.w.root, u64::from(self.id));
        let mut out = Vec::with_capacity(spans.len());
        for (&(lo, hi), (eval, pieces)) in spans.iter().zip(buckets) {
            let as_of = pieces
                .iter()
                .map(|p| match *p {
                    Piece::Stored(_, _, _, v) => v,
                    Piece::Facts(s, e) => self.facts_as_of(self.reach(s), e),
                })
                .max()
                .unwrap_or_default();
            let node = match eval {
                Eval::Interval => match self.core(lo, hi, pieces, &nodes) {
                    Ok(n) => n,
                    Err(m) => return Ok(Err(m)),
                },
                Eval::Future => kt::Node::empty(self.np.kind, lo, hi),
                Eval::Point(until) => {
                    let core = match self.core(lo, until, pieces, &nodes) {
                        Ok(n) => n,
                        Err(m) => return Ok(Err(m)),
                    };
                    let before = last.clone();
                    if let Some(l) = &core.last {
                        last = Some(l.clone());
                    }
                    let mut n = kt::with_stretches(&self.np, core, before.as_ref(), until);
                    n.end = hi;
                    n
                }
            };
            out.push(Spanned {
                node,
                version: Version { floor, as_of },
            });
        }
        Ok(Ok(out))
    }

    /// The stored minute nodes the planned buckets use, read in one pass over their span, ascending.
    pub(super) fn minute_nodes(&self, buckets: &[Bucket]) -> Result<Vec<(i64, kt::Node)>, Miss> {
        let mut keys: Vec<i64> = buckets
            .iter()
            .flat_map(|(_, ps)| ps)
            .filter_map(|p| match p {
                Piece::Stored(Some((MINUTE_LEVEL, m)), ..) => Some(*m),
                _ => None,
            })
            .collect();
        keys.sort_unstable();
        keys.dedup();
        let mut out = Vec::new();
        let (Some(&lo), Some(&hi)) = (keys.first(), keys.last()) else {
            return Ok(out);
        };
        self.tree
            .each_visible(self.w, self.id, MINUTE_LEVEL, (lo, hi + 1), |e| {
                if let Some(n) = e
                    .node
                    .as_ref()
                    .filter(|_| keys.binary_search(&e.start).is_ok())
                {
                    out.push((e.start, n.clone()));
                }
                true
            })?;
        Ok(out)
    }

    /// The core of `[lo, end)`, the merge of its pieces, stored nodes fetched again by key; minute nodes from `minutes`.
    pub(super) fn core(
        &self,
        lo: i64,
        end: i64,
        pieces: Vec<Piece>,
        minutes: &[(i64, kt::Node)],
    ) -> Result<kt::Node, Miss> {
        let mut core: Option<kt::Node> = None;
        for piece in pieces {
            let n = match piece {
                Piece::Stored(Some((MINUTE_LEVEL, start)), ..) => {
                    // Planned from the same immutable parts, so the node is there unless a read now fails.
                    let k = minutes
                        .binary_search_by_key(&start, |x| x.0)
                        .map_err(|_| Miss::Unserved)?;
                    #[cfg(test)]
                    {
                        NODES_USED.with(|c| c.set(c.get() + 1));
                        MINUTES_USED.with(|c| c.set(c.get() + 1));
                    }
                    minutes[k].1.clone()
                }
                Piece::Stored(Some((level, start)), ..) => {
                    #[cfg(test)]
                    NODES_USED.with(|c| c.set(c.get() + 1));
                    // Planned from the same immutable parts, so the node is there unless a read now fails.
                    self.tree
                        .entry(self.w, self.id, level, start)?
                        .and_then(|e| e.node)
                        .ok_or(Miss::Unserved)?
                }
                Piece::Stored(None, s, e, _) => kt::Node::empty(self.np.kind, s, e),
                Piece::Facts(s, e) => self.folded(s, e),
            };
            core = Some(match core {
                Some(c) => kt::merge(&self.np, &c, &n),
                None => n,
            });
        }
        Ok(core.unwrap_or_else(|| kt::Node::empty(self.np.kind, lo, end)))
    }

    /// The highest log position among the fetched readings of `[from, to)`.
    fn facts_as_of(&self, from: i64, to: i64) -> Position {
        let lo = self.fetched.partition_point(|r| r.0 < from);
        let hi = self.fetched.partition_point(|r| r.0 < to);
        self.positions[lo..hi.max(lo)]
            .iter()
            .copied()
            .max()
            .unwrap_or_default()
    }

    /// The fetched readings of `[from, to)`, in `t` order.
    pub(super) fn readings(&self, from: i64, to: i64) -> &[Reading] {
        let lo = self.fetched.partition_point(|r| r.0 < from);
        let hi = self.fetched.partition_point(|r| r.0 < to);
        &self.fetched[lo..hi.max(lo)]
    }

    /// `[s, e)` folded from facts as the fact path folds it: a fold of the point readings in it, or the credit of the
    /// interval readings that reach it and are ready.
    pub(super) fn folded(&self, s: i64, e: i64) -> kt::Node {
        if self.p.interval.is_none() {
            return kt::fold(&self.np, s, e, self.readings(s, e));
        }
        let ready = |t: i64| self.p.timing != Timing::Observed || self.p.ready_at(t) <= self.now;
        let rs = self
            .readings(self.reach(s), e)
            .iter()
            .filter(|(t, _)| ready(*t));
        let mut n = kt::Node::empty(self.np.kind, s, e);
        kt::credit_intervals(&self.np, &mut n, rs, s, e);
        n
    }

    /// The last reading before `a`: from the facts of its quarter-hour before it, then the nearest stored node before
    /// that when every quarter-hour between is covered and clean; else the fact path's search back.
    pub(super) fn prior(
        &self,
        r: &DurableReader,
        v: &View,
        a: i64,
    ) -> Result<Result<Option<Reading>, Miss>, QueryError> {
        let qa = floor_q(a);
        if let Some(found) = self.readings(qa, a).last() {
            return Ok(Ok(Some(found.clone())));
        }
        match self.prior_node(qa) {
            Ok(Some(found)) => return Ok(Ok(found)),
            Ok(None) => {}
            Err(m) => return Ok(Err(m)),
        }
        let states = self.series.def.state_names.len();
        let plan = plan(r, v, &[SeriesId(self.id)], ReadView::Current)?;
        let found = search_back_each(r, v, &plan, a - 1, &|f| readable(states, f))?;
        Ok(Ok(found
            .into_iter()
            .next()
            .flatten()
            .and_then(|f| reading(states, f))))
    }

    /// `Some` with the last reading before `qa` when the chart's window tells it: from the nearest node before it,
    /// when every quarter-hour between is covered and clean. With no node before `qa` in the window the search back
    /// answers, which decodes no part (Q-2072); only the window's quarter-hours before `qa` are read.
    pub(super) fn prior_node(&self, qa: i64) -> Result<Option<Option<Reading>>, Miss> {
        let mut nearest: Option<(i64, bool, Option<Reading>)> = None;
        self.tree
            .each_visible(self.w, self.id, LEVEL, (self.w.from, qa), |seen| {
                let last = seen.node.as_ref().and_then(|n| n.last.clone());
                nearest = Some((seen.start, seen.stale, last));
                true
            })?;
        let Some((from, stale, last)) = nearest else {
            return Ok(None);
        };
        if stale || !covered(&self.w.root, LEVEL, from, qa) || self.tree.dirty(self.id, from, qa) {
            return Ok(None);
        }
        Ok(Some(last))
    }
}
