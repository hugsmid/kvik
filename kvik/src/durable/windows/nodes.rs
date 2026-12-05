//! Chart buckets from the summary tree (design 7.1b section 6 Charts): each bucket's core is the merge of the stored
//! nodes covering its whole quarter-hours, with facts for its edges, for quarter-hours dirty in the stretch, stale,
//! uncovered or not yet past the credit limit, then evaluated as [`super::stream::Core`] evaluates the fact path's.
//! At a whole-minute step off the quarter-hours the edges take the stored minute level where it serves (Q-2071).
//! Merge is associative and agrees with the fold (spec §5.3), so the buckets equal the fact path's (invariant T7).

use km::registry::Timing;
use km::summary::Params;
use kvik_model as km;
use kvik_tree as kt;
use kvik_tree::MINUTE;
use kvik_tree::set::{QUARTER, Tile, cover_by, covered, served};

use super::super::read::source::{each_row, search_back_each};
use super::super::read::view::View;
use super::super::reader::DurableReader;
use super::super::reader::facts::plan;
use super::super::registry::Series;
use super::super::tree::read::{Miss, TreeAt, Window};
use super::stream::{needs_last, readable, reading};
use super::{params, reading_of};
use crate::backend::convert;
use crate::error::QueryError;
use crate::fold::{self, Reading};
use crate::read::{ChartData, View as ReadView};
use crate::rules;
use crate::types::SeriesId;

/// The level the tree's cover rests on: 15 minutes (design section 2).
const LEVEL: u8 = 2;
/// The minute level (Q-1420), kept `tree.minute_keep` and dirty by its quarter-hour.
const MINUTE_LEVEL: u8 = 1;

fn floor_q(t: i64) -> i64 {
    t - t.rem_euclid(QUARTER)
}

fn ceil_q(t: i64) -> i64 {
    match t.rem_euclid(QUARTER) {
        0 => t,
        r => t.saturating_add(QUARTER - r),
    }
}

fn floor_m(t: i64) -> i64 {
    t - t.rem_euclid(MINUTE)
}

fn ceil_m(t: i64) -> i64 {
    match t.rem_euclid(MINUTE) {
        0 => t,
        r => t.saturating_add(MINUTE - r),
    }
}

#[cfg(test)]
thread_local! {
    /// Stored nodes this thread's chart reads have used.
    pub(crate) static NODES_USED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Stored minute nodes among them.
    pub(crate) static MINUTES_USED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The most bytes of readings this thread's chart reads have held fetched at once.
    pub(crate) static FETCHED_MOST: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

enum Piece {
    /// A covered span: the key `(level, start)` of its stored node, fetched when the bucket is evaluated; `None` for an
    /// empty one.
    Stored(Option<(u8, i64)>, i64, i64),
    Facts(i64, i64),
}

/// One series' chart read from the tree.
struct Chart<'w> {
    tree: &'w TreeAt,
    w: &'w Window,
    series: &'w Series,
    id: u32,
    p: Params,
    np: kt::Params,
    now: i64,
    /// Whether bucket edges take stored minute nodes: a step off the quarter-hours and a series that stores the
    /// minute level (T-min-2).
    by_minute: bool,
    /// The visible minute entries of the chart's range when planned: `(start, stale, holds a node)`, ascending.
    minutes: Vec<(i64, bool, bool)>,
    /// The current readings of the spans fetched for it, in `t` order.
    fetched: Vec<Reading>,
}

/// A chart to evaluate: its place among the series asked for, and each bucket's evaluation and pieces.
type Planned<'w> = (usize, Chart<'w>, Vec<Bucket>);

/// A bucket's evaluation and pieces.
type Bucket = (Eval, Vec<Piece>);

/// How a bucket is evaluated: as an interval series' credit, wholly ahead of `now`, or up to its credit limit.
enum Eval {
    Interval,
    Future,
    Point(i64),
}

/// The charts of `series` over `[a, b)` at `step` from the tree; `None` for a series the tree cannot serve: a step off
/// whole minutes, a series that stores no 15-minute level, is not served or was changed in the stretch, or an
/// automatic resolution that may give raw facts. The facts every chart needs are read once for them all. The tiles of
/// every bucket are listed first, then their nodes fetched through the reader's block cache (design tree-memory
/// section 7). `Ok(None)` when a part was found damaged: the caller takes the window again, without it.
pub(super) fn charts(
    r: &DurableReader,
    v: &View,
    (tree, w): (&TreeAt, &Window),
    series: &[&Series],
    (a, b, step): (i64, i64, i64),
    max: Option<usize>,
    now: i64,
) -> Result<Option<Vec<Option<ChartData>>>, QueryError> {
    let mut out: Vec<Option<ChartData>> = vec![None; series.len()];
    if step % MINUTE != 0 {
        return Ok(Some(out));
    }
    let spans: Vec<(i64, i64)> = rules::bucket_spans(a, b, step).collect();
    let mut planned: Vec<Planned<'_>> = Vec::new();
    let mut wanted: Vec<(i64, i64)> = Vec::new();
    for (k, s) in series.iter().enumerate() {
        let id = s.def.id;
        let p = params(&s.def);
        if !p.stores(1) || !served(&w.root, u64::from(id)) || tree.changed(id) {
            continue;
        }
        let mut c = Chart {
            tree,
            w,
            series: s,
            id,
            np: fold::node_params(&p),
            by_minute: step % QUARTER != 0 && p.stores(0),
            p,
            now,
            minutes: Vec::new(),
            fetched: Vec::new(),
        };
        if c.by_minute
            && let Err(m) = c.seen_minutes(a, b)
        {
            match m {
                Miss::Unserved => continue,
                Miss::Damaged => return Ok(None),
            }
        }
        match c.plan(&spans, (a, b, max), &mut wanted) {
            Ok(Some(buckets)) => planned.push((k, c, buckets)),
            Ok(None) | Err(Miss::Unserved) => {}
            Err(Miss::Damaged) => return Ok(None),
        }
    }
    if !fetch(r, v, &mut planned, wanted)? {
        return Ok(Some(out));
    }
    for (k, c, buckets) in planned {
        match c.evaluate(r, v, &spans, buckets, (a, step))? {
            Ok(chart) => out[k] = Some(chart),
            Err(Miss::Unserved) => {}
            Err(Miss::Damaged) => return Ok(None),
        }
    }
    Ok(Some(out))
}

/// Reads the spans `wanted` once for every chart, joined where they touch, and gives each chart its readings there;
/// `false`, holding none, once they pass what one pass of the reader's memory would be granted (Q-2130, Q-2260).
fn fetch(
    r: &DurableReader,
    v: &View,
    planned: &mut [Planned<'_>],
    mut wanted: Vec<(i64, i64)>,
) -> Result<bool, QueryError> {
    if planned.is_empty() {
        return Ok(true);
    }
    let budget = r.memory().rows_hint();
    let (mut held, mut over) = (0u64, false);
    wanted.sort_unstable();
    let ranges = joined(&wanted);
    let mut ids: Vec<(u32, usize)> = planned
        .iter()
        .enumerate()
        .map(|(i, (_, c, _))| (c.id, i))
        .collect();
    ids.sort_unstable();
    let plan = plan(
        r,
        v,
        &ids.iter().map(|(id, _)| SeriesId(*id)).collect::<Vec<_>>(),
        ReadView::Current,
    )?;
    for (s, e) in ranges {
        each_row(r, v, &plan, s, e - 1, |row| {
            if over {
                return;
            }
            if let Ok(k) = ids.binary_search_by_key(&row.row.series_id, |(id, _)| *id) {
                let c = &mut planned[ids[k].1].1;
                if let Some(x) = reading_of(c.series, &row) {
                    held = held.saturating_add(bytes_of(&x));
                    over = held > budget;
                    if !over {
                        c.fetched.push(x);
                    }
                }
            }
        })?;
        #[cfg(test)]
        note_held(planned);
        if over {
            for (_, c, _) in planned.iter_mut() {
                c.fetched = Vec::new();
            }
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
fn note_held(planned: &[Planned<'_>]) {
    let held: u64 = planned
        .iter()
        .flat_map(|(_, c, _)| &c.fetched)
        .map(bytes_of)
        .sum();
    FETCHED_MOST.with(|c| c.set(c.get().max(held)));
}

/// The bytes a fetched reading holds, its text included.
fn bytes_of(r: &Reading) -> u64 {
    let text = match &r.1 {
        kt::Value::Text(t) => t.capacity(),
        _ => 0,
    };
    (std::mem::size_of::<Reading>() + text) as u64
}

impl<'w> Chart<'w> {
    /// Each bucket's evaluation and pieces, adding the spans of facts they need to `wanted`; `None` when an automatic
    /// resolution may give raw facts.
    fn plan(
        &self,
        spans: &[(i64, i64)],
        (a, b, max): (i64, i64, Option<usize>),
        wanted: &mut Vec<(i64, i64)>,
    ) -> Result<Option<Vec<Bucket>>, Miss> {
        if let Some(max) = max
            && self.readings_at_most(ceil_q(a), floor_q(b), max)?
        {
            return Ok(None);
        }
        let limit = match self.p.timing {
            // A reading is credited once its interval has ended; every one of a quarter-hour has by its end.
            Timing::Observed => floor_q(self.now),
            Timing::Scheduled | Timing::Forecast => i64::MAX,
        };
        let mut buckets = Vec::with_capacity(spans.len());
        for &(lo, hi) in spans {
            let (eval, pieces) = if self.p.interval.is_some() {
                (Eval::Interval, self.pieces(lo, hi, limit)?)
            } else if self.p.wholly_future(lo, self.now) {
                (Eval::Future, Vec::new())
            } else {
                let until = self.p.credit_limit(hi, self.now).max(lo);
                (Eval::Point(until), self.pieces(lo, until, until)?)
            };
            for piece in &pieces {
                if let Piece::Facts(s, e) = piece {
                    wanted.push((self.reach(*s), *e));
                }
            }
            buckets.push((eval, pieces));
        }
        if needs_last(&self.p, a, self.now) && floor_q(a) < a {
            wanted.push((floor_q(a), a));
        }
        Ok(Some(buckets))
    }

    /// The chart from its planned buckets and fetched readings.
    fn evaluate(
        &self,
        r: &DurableReader,
        v: &View,
        spans: &[(i64, i64)],
        buckets: Vec<Bucket>,
        (a, step): (i64, i64),
    ) -> Result<Result<ChartData, Miss>, QueryError> {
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
        let mut out_buckets = Vec::with_capacity(spans.len());
        for (&(lo, hi), (eval, pieces)) in spans.iter().zip(buckets) {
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
            let node = fold::model_node(node, &self.series.def.state_names);
            out_buckets.push(rules::bucket(&self.series.spec, &node, lo, hi, false));
        }
        Ok(Ok(ChartData::Buckets {
            step: convert::dur(i128::from(step)),
            buckets: out_buckets,
        }))
    }

    /// Whether the nodes of the whole quarter-hours `[from, to)` hold at most `max` readings, so that the facts may be
    /// fewer than an automatic resolution's most points. A node's count stays a lower bound on its span's facts at any
    /// later cut, dirty or stale included: a fact gives at most one reading, and a `t` once held keeps a fact.
    fn readings_at_most(&self, from: i64, to: i64, max: usize) -> Result<bool, Miss> {
        let mut n: u64 = 0;
        self.tree
            .each_visible(self.w, self.id, LEVEL, (from, to), |seen| {
                n = n.saturating_add(seen.node.as_ref().map_or(0, |x| x.count));
                n <= max as u64
            })?;
        Ok(n <= max as u64)
    }

    /// The pieces of `[lo, end)`: nodes for the whole quarter-hours ending at or before `limit`, the edges as
    /// [`Chart::edge`] gives them.
    fn pieces(&self, lo: i64, end: i64, limit: i64) -> Result<Vec<Piece>, Miss> {
        let (qlo, x) = (ceil_q(lo), floor_q(end.min(limit)));
        let mut pieces = Vec::new();
        if qlo >= x {
            self.edge(&mut pieces, lo, end, limit);
        } else {
            self.edge(&mut pieces, lo, qlo, limit);
            self.tiles(&mut pieces, qlo, x)?;
            self.edge(&mut pieces, x, end, limit);
        }
        Ok(pieces)
    }

    /// An edge `[s, e)` inside quarter-hours: stored minute nodes for its whole minutes ending at or before `limit`
    /// when the chart takes them, facts elsewhere. A limit on quarter-hours holds for minutes too: every reading of a
    /// minute before it is credited there.
    fn edge(&self, out: &mut Vec<Piece>, s: i64, e: i64, limit: i64) {
        let (mlo, x) = (ceil_m(s), floor_m(e.min(limit)));
        if !self.by_minute || mlo >= x {
            push_facts(out, s, e);
            return;
        }
        push_facts(out, s, mlo);
        for m in (mlo..x).step_by(MINUTE as usize) {
            self.minute(out, m);
        }
        push_facts(out, x, e);
    }

    /// T-min-1: the minute at `m` is stored when level 1 covers it, its quarter-hour is clean in the stretch and its
    /// entry is not stale; otherwise facts.
    fn minute(&self, out: &mut Vec<Piece>, m: i64) {
        let q = floor_q(m);
        if !covered(&self.w.root, MINUTE_LEVEL, m, m + MINUTE)
            || self.tree.dirty(self.id, q, q + QUARTER)
        {
            push_facts(out, m, m + MINUTE);
            return;
        }
        match self.minutes.binary_search_by_key(&m, |x| x.0) {
            Ok(k) if self.minutes[k].1 => push_facts(out, m, m + MINUTE),
            Ok(k) => {
                let key = self.minutes[k].2.then_some((MINUTE_LEVEL, m));
                push_stored(out, key, m, m + MINUTE);
            }
            Err(_) => push_stored(out, None, m, m + MINUTE),
        }
    }

    /// Records the visible minute entries of `[a, b)`.
    fn seen_minutes(&mut self, a: i64, b: i64) -> Result<(), Miss> {
        let mut seen = Vec::new();
        self.tree
            .each_visible(self.w, self.id, MINUTE_LEVEL, (floor_m(a), b), |e| {
                seen.push((e.start, e.stale, e.node.is_some()));
                true
            })?;
        self.minutes = seen;
        Ok(())
    }

    /// The stored minute nodes the planned buckets use, read in one pass over their span, ascending.
    fn minute_nodes(&self, buckets: &[Bucket]) -> Result<Vec<(i64, kt::Node)>, Miss> {
        let mut keys: Vec<i64> = buckets
            .iter()
            .flat_map(|(_, ps)| ps)
            .filter_map(|p| match p {
                Piece::Stored(Some((MINUTE_LEVEL, m)), _, _) => Some(*m),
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

    /// Where the readings a facts piece `[s, …)` folds begin: an interval series' readings reach back into it.
    fn reach(&self, s: i64) -> i64 {
        match self.p.interval {
            Some(_) => fold::reach(&self.p, s),
            None => s,
        }
    }

    /// The core of `[lo, end)`, the merge of its pieces, stored nodes fetched again by key; minute nodes from `minutes`.
    fn core(
        &self,
        lo: i64,
        end: i64,
        pieces: Vec<Piece>,
        minutes: &[(i64, kt::Node)],
    ) -> Result<kt::Node, Miss> {
        let mut core: Option<kt::Node> = None;
        for piece in pieces {
            let n = match piece {
                Piece::Stored(Some((MINUTE_LEVEL, start)), _, _) => {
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
                Piece::Stored(Some((level, start)), _, _) => {
                    #[cfg(test)]
                    NODES_USED.with(|c| c.set(c.get() + 1));
                    // Planned from the same immutable parts, so the node is there unless a read now fails.
                    self.tree
                        .entry(self.w, self.id, level, start)?
                        .and_then(|e| e.node)
                        .ok_or(Miss::Unserved)?
                }
                Piece::Stored(None, s, e) => kt::Node::empty(self.np.kind, s, e),
                Piece::Facts(s, e) => self.folded(s, e),
            };
            core = Some(match core {
                Some(c) => kt::merge(&self.np, &c, &n),
                None => n,
            });
        }
        Ok(core.unwrap_or_else(|| kt::Node::empty(self.np.kind, lo, end)))
    }

    fn tiles(&self, out: &mut Vec<Piece>, from: i64, to: i64) -> Result<(), Miss> {
        let tiles = cover_by::<()>(&self.w.root, u64::from(self.id), from, to, |_, _| None);
        for tile in tiles {
            match tile {
                Tile::Node {
                    level, start, end, ..
                } => {
                    let seen = if self.tree.dirty(self.id, start, end) {
                        None
                    } else {
                        Some(self.tree.entry(self.w, self.id, level, start)?)
                    };
                    match seen {
                        Some(seen) if !seen.as_ref().is_some_and(|s| s.stale) => {
                            let key = seen.filter(|s| s.node.is_some()).map(|_| (level, start));
                            push_stored(out, key, start, end);
                        }
                        _ if level == LEVEL => push_facts(out, start, end),
                        // A roll-up with a dirty or stale child: its clean quarter-hours still serve.
                        _ => {
                            for q in (start..end).step_by(QUARTER as usize) {
                                self.quarter(out, q)?;
                            }
                        }
                    }
                }
                Tile::Facts { start, end } => push_facts(out, start, end),
            }
        }
        Ok(())
    }

    fn quarter(&self, out: &mut Vec<Piece>, q: i64) -> Result<(), Miss> {
        if !covered(&self.w.root, LEVEL, q, q + QUARTER) || self.tree.dirty(self.id, q, q + QUARTER)
        {
            push_facts(out, q, q + QUARTER);
            return Ok(());
        }
        match self.tree.entry(self.w, self.id, LEVEL, q)? {
            Some(s) if s.stale => push_facts(out, q, q + QUARTER),
            seen => {
                let key = seen.filter(|s| s.node.is_some()).map(|_| (LEVEL, q));
                push_stored(out, key, q, q + QUARTER);
            }
        }
        Ok(())
    }

    /// The fetched readings of `[from, to)`, in `t` order.
    fn readings(&self, from: i64, to: i64) -> &[Reading] {
        let lo = self.fetched.partition_point(|r| r.0 < from);
        let hi = self.fetched.partition_point(|r| r.0 < to);
        &self.fetched[lo..hi.max(lo)]
    }

    /// `[s, e)` folded from facts as the fact path folds it: a fold of the point readings in it, or the credit of the
    /// interval readings that reach it and are ready.
    fn folded(&self, s: i64, e: i64) -> kt::Node {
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
    fn prior(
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
    fn prior_node(&self, qa: i64) -> Result<Option<Option<Reading>>, Miss> {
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

/// Sorted spans joined where they overlap or touch.
fn joined(sorted: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = Vec::new();
    for &(s, e) in sorted {
        match out.last_mut() {
            Some(l) if s <= l.1 => l.1 = l.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

/// Pushes a stored piece; empty nodes side by side are one empty piece, as the empty node is the merge's identity.
fn push_stored(out: &mut Vec<Piece>, node: Option<(u8, i64)>, s: i64, e: i64) {
    match (out.last_mut(), node) {
        (Some(Piece::Stored(None, _, end)), None) if *end == s => *end = e,
        _ => out.push(Piece::Stored(node, s, e)),
    }
}

fn push_facts(out: &mut Vec<Piece>, s: i64, e: i64) {
    if s >= e {
        return;
    }
    match out.last_mut() {
        Some(Piece::Facts(_, end)) if *end == s => *end = e,
        _ => out.push(Piece::Facts(s, e)),
    }
}

#[cfg(test)]
mod tests {
    use super::joined;

    #[test]
    fn joined_spans_keep_a_long_span_that_holds_a_shorter_one_and_join_touching_ones() {
        assert_eq!(
            joined(&[(0, 100), (10, 20), (100, 120), (130, 140)]),
            [(0, 120), (130, 140)]
        );
    }
}
