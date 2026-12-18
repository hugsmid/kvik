//! The open edge of a live chart or calendar result (the query design's section 3.6): one span of a point series
//! folded as [`super::stream::Core`] folds and closes it, extended by readings in `t` order and evaluated at any
//! later `now`. Merges are exact (Q-180), so an in-order append gives the identical node (spec §5.6).

use std::sync::Arc;

use km::summary::Params;
use kvik_log::writer::Position as LogPos;
use kvik_model as km;
use kvik_tree as kt;

use super::super::read::source::{FactStream, search_back};
use super::super::read::view::View;
use super::super::reader::DurableReader;
use super::super::reader::facts::plan;
use super::super::registry::Series;
use super::stream::{readable, reading};
use crate::backend::Error;
use crate::error::QueryError;
use crate::fold::{self, Reading};
use crate::read::{Aggregate, Bucket, View as ReadView, WindowResult};
use crate::rules;
use crate::types::{Fact, SeriesId};

/// One span's fold: the reading before it, `core` over `[span.0, from)`, and the readings at or after `from` not yet
/// folded because they lay at or past the credit limit.
#[derive(Clone, Debug)]
pub(crate) struct Edge {
    p: Params,
    np: kt::Params,
    states: usize,
    /// The span folded.
    pub(crate) span: (i64, i64),
    before: Option<Reading>,
    core: Option<kt::Node>,
    from: i64,
    pending: Vec<Reading>,
    /// The latest `t` of any fact of the span taken, readable or not: a fact at or below it may displace one.
    last: i64,
}

impl Edge {
    /// The edge of `span` for `series` at the cut `v` holds, read no further than `bound`; `None` for an interval
    /// series, which credits readings pro rata across spans instead.
    pub(crate) fn read(
        r: &Arc<DurableReader>,
        (v, bound): (&Arc<View>, Option<LogPos>),
        series: &Series,
        span: (i64, i64),
    ) -> Result<Option<Self>, QueryError> {
        let p = super::params(&series.def);
        if p.interval.is_some() {
            return Ok(None);
        }
        let states = series.def.state_names.len();
        let mut plan = plan(r, v, &[SeriesId(series.def.id)], ReadView::Current)?;
        if let Some(b) = bound {
            plan.bound = plan.bound.min(b);
        }
        let before = match span.0 {
            i64::MIN => None,
            a => search_back(r, v, &plan, a - 1, &|f| readable(states, f))?
                .and_then(|f| reading(states, f)),
        };
        let mut edge = Edge {
            p,
            np: fold::node_params(&p),
            states,
            span,
            before,
            core: None,
            from: span.0,
            pending: Vec::new(),
            last: i64::MIN,
        };
        for f in FactStream::new(r.clone(), v.clone(), plan, span.0, span.1 - 1) {
            edge.take(f?);
        }
        Ok(Some(edge))
    }

    /// Takes `f` when it comes after every fact taken and inside the span; otherwise gives it back.
    pub(crate) fn take(&mut self, f: Fact) -> Option<Fact> {
        let t = f.t.0;
        if (self.last != i64::MIN && t <= self.last) || t < self.span.0 || t >= self.span.1 {
            return Some(f);
        }
        self.last = t;
        self.pending.extend(reading(self.states, f));
        None
    }

    /// The span's node at `now`; `None` when `now` lies below readings already folded (a clock stepped back), so the
    /// edge must be read again.
    pub(crate) fn node(&mut self, now: i64) -> Option<kt::Node> {
        let (start, end) = self.span;
        if self.p.wholly_future(start, now) {
            return (self.from == start).then(|| kt::Node::empty(self.np.kind, start, end));
        }
        let until = self.p.credit_limit(end, now).max(start);
        if until < self.from {
            return None;
        }
        let k = self.pending.partition_point(|r| r.0 < until);
        if k > 0 {
            let to = self.pending[k - 1].0 + 1;
            let folded = kt::fold(&self.np, self.from, to, &self.pending[..k]);
            self.core = Some(match self.core.take() {
                Some(c) => kt::merge(&self.np, &c, &folded),
                None => folded,
            });
            self.from = to;
            self.pending.drain(..k);
        }
        let rest = kt::fold(&self.np, self.from, until, &[]);
        let core = match &self.core {
            Some(c) => kt::merge(&self.np, c, &rest),
            None => rest,
        };
        let mut n = kt::with_stretches(&self.np, core, self.before.as_ref(), until);
        n.end = end;
        Some(n)
    }
}

/// The chart bucket `[lo, hi)` of `series` from its node.
pub(crate) fn bucket(series: &Series, node: kt::Node, (lo, hi): (i64, i64)) -> Bucket {
    let node = fold::model_node(node, &series.def.state_names);
    rules::bucket(&series.spec, &node, lo, hi, false)
}

/// The window result over `span` of `series` from its node.
pub(crate) fn window(
    series: &Series,
    node: kt::Node,
    agg: &Aggregate,
    span: (i64, i64),
) -> Result<WindowResult, QueryError> {
    let p = super::params(&series.def);
    let a = rules::aggregate_for(&series.spec, p.kind, agg).map_err(Error::query)?;
    let node = fold::model_node(node, &series.def.state_names);
    Ok(rules::window_result(
        Some(&series.spec),
        &node,
        &a,
        span,
        false,
        false,
    ))
}
