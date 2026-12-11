//! Chart buckets from the summary tree (design 7.1b section 6 Charts): each bucket's core is the merge of the stored
//! nodes covering its whole quarter-hours, with facts for its edges, for quarter-hours dirty in the stretch, stale,
//! uncovered or not yet past the credit limit, then evaluated as [`super::stream::Core`] evaluates the fact path's.
//! At a whole-minute step off the quarter-hours the edges take the stored minute level where it serves (Q-2071).
//! Merge is associative and agrees with the fold (spec §5.3), so the buckets equal the fact path's (invariant T7).

use km::summary::Params;
use kvik_model as km;
use kvik_tree as kt;
use kvik_tree::MINUTE;
use kvik_tree::set::{QUARTER, served};

use super::super::read::view::View;
use super::super::reader::DurableReader;
use super::super::registry::Series;
use super::super::tree::read::{Miss, TreeAt, Window};
use super::params;
use crate::error::QueryError;
use crate::fold::{self, Reading};
use crate::read::ChartData;
use crate::rules;

/// The level the tree's cover rests on: 15 minutes (design section 2).
const LEVEL: u8 = 2;
/// The minute level (Q-1420), kept `tree.minute_keep` and dirty by its quarter-hour.
const MINUTE_LEVEL: u8 = 1;

// Range bounds over facts, never keys: `i64::MIN` is "from the first instant".
fn floor_q(t: i64) -> i64 {
    kt::floor_or_least(t, QUARTER)
}

fn ceil_q(t: i64) -> i64 {
    kt::ceil(t, QUARTER)
}

fn floor_m(t: i64) -> i64 {
    kt::floor_or_least(t, MINUTE)
}

fn ceil_m(t: i64) -> i64 {
    kt::ceil(t, MINUTE)
}

mod eval;
mod fetch;
mod plan;

use fetch::fetch;
use plan::{Eval, Piece};

#[cfg(test)]
thread_local! {
    /// Stored nodes this thread's chart reads have used.
    pub(crate) static NODES_USED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Stored minute nodes among them.
    pub(crate) static MINUTES_USED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The most bytes of readings this thread's chart reads have held fetched at once.
    pub(crate) static FETCHED_MOST: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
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
