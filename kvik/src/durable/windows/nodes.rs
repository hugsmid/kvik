//! Chart buckets from the summary tree (design 7.1b section 6 Charts): each bucket's core is the merge of the stored
//! nodes covering its whole quarter-hours, with facts for its edges, for quarter-hours dirty in the stretch, stale,
//! uncovered or not yet past the credit limit, then evaluated as [`super::stream::Core`] evaluates the fact path's.
//! At a whole-minute step off the quarter-hours the edges take the stored minute level where it serves (Q-2071).
//! Merge is associative and agrees with the fold (spec §5.3), so the buckets equal the fact path's (invariant T7).

use km::summary::Params;
use kvik_log::writer::Position;
use kvik_model as km;
use kvik_tree as kt;
use kvik_tree::MINUTE;
use kvik_tree::set::{QUARTER, Version, served};

use super::super::read::view::View;
use super::super::reader::DurableReader;
use super::super::registry::Series;
use super::super::tree::read::{Miss, TreeAt, Window};
use super::params;
use crate::backend::convert;
use crate::error::QueryError;
use crate::fold::{self, Reading};
use crate::read::ChartData;
use crate::rules;

/// The level the tree's cover rests on: 15 minutes (design section 2).
const LEVEL: u8 = 2;
/// The shortest window read from the tree (design 7.1b A1.5); shorter ones fold their facts. Set at the measured
/// crossover, `docs/measurements/tree-windows.md` (Q-8600).
#[cfg(not(test))]
pub(crate) const TREE_MIN: i64 = 7 * 86_400 * 1_000_000_000;
/// Short enough for the test rigs' day or two of history to reach the tree path.
#[cfg(test)]
pub(crate) const TREE_MIN: i64 = 2 * 3_600 * 1_000_000_000;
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
    /// The visible minute entries planned from: `(start, stale, holds a node, version)`, ascending.
    minutes: Vec<(i64, bool, bool, Position)>,
    /// The current readings of the spans fetched for it, in `t` order.
    fetched: Vec<Reading>,
    /// The log position of each of `fetched`.
    positions: Vec<Position>,
}

/// A chart to evaluate: its place among the series asked for, and each bucket's evaluation and pieces.
type Planned<'w> = (usize, Chart<'w>, Vec<Bucket>);

/// A bucket's evaluation and pieces.
type Bucket = (Eval, Vec<Piece>);

/// A span's core from the tree, before the series' state names are applied, and its version: the higher of the
/// version of its stored nodes and the highest position among the facts it folded (Q-8287, Q-8431).
pub(crate) struct Spanned {
    pub(crate) node: kt::Node,
    // No caller keys anything by it: it does not cover the reading before the span (Q-12760). Pinned by tests.
    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) version: Version,
}

/// Where bucket edges may take stored minute nodes.
#[derive(Clone, Copy)]
pub(super) enum Minutes {
    /// Nowhere.
    None,
    /// Through the whole range: a chart at a step off the quarter-hours.
    Range,
    /// Within the quarter-hours holding each span's ends: windows.
    Ends,
}

/// The charts of `series` over `[a, b)` at `step` from the tree; `None` for a series [`spans`] declines, a step off
/// whole minutes, or an automatic resolution that may give raw facts. `Ok(None)` when a part was found damaged: the
/// caller takes the window again, without it.
pub(super) fn charts(
    r: &DurableReader,
    v: &View,
    tw: (&TreeAt, &Window),
    series: &[&Series],
    (a, b, step): (i64, i64, i64),
    max: Option<usize>,
    now: i64,
) -> Result<Option<Vec<Option<ChartData>>>, QueryError> {
    if step % MINUTE != 0 {
        return Ok(Some(vec![None; series.len()]));
    }
    let bounds: Vec<(i64, i64)> = rules::bucket_spans(a, b, step).collect();
    let minutes = if step % QUARTER != 0 {
        Minutes::Range
    } else {
        Minutes::None
    };
    let Some(found) = run(r, v, tw, series, &bounds, (max, minutes), now)? else {
        return Ok(None);
    };
    Ok(Some(
        found
            .into_iter()
            .zip(series)
            .map(|(f, s)| {
                f.map(|nodes| ChartData::Buckets {
                    step: convert::dur(i128::from(step)),
                    buckets: nodes
                        .into_iter()
                        .zip(&bounds)
                        .map(|(x, &(lo, hi))| {
                            let node = fold::model_node(x.node, &s.def.state_names);
                            rules::bucket(&s.spec, &node, lo, hi, false)
                        })
                        .collect(),
                })
            })
            .collect(),
    ))
}

/// For each series the tree serves, one core per span of `bounds` (adjacent, ascending, free nanosecond edges; a gap would take a point series' prior reading from the span before
/// it), equal to the fact path's fold of that span; `None` in a series' place when the tree cannot serve it: a series that stores
/// no 15-minute level, is not served or was changed in the stretch. The facts every series needs are read once for
/// them all; the tiles are listed first, then their nodes fetched through the reader's block cache (design
/// tree-memory section 7). `Ok(None)` when a part was found damaged.
pub(super) fn spans(
    r: &DurableReader,
    v: &View,
    tw: (&TreeAt, &Window),
    series: &[&Series],
    bounds: &[(i64, i64)],
    now: i64,
) -> Result<Option<Vec<Option<Vec<Spanned>>>>, QueryError> {
    run(r, v, tw, series, bounds, (None, Minutes::Ends), now)
}

fn run(
    r: &DurableReader,
    v: &View,
    (tree, w): (&TreeAt, &Window),
    series: &[&Series],
    bounds: &[(i64, i64)],
    (max, minutes): (Option<usize>, Minutes),
    now: i64,
) -> Result<Option<Vec<Option<Vec<Spanned>>>>, QueryError> {
    let mut out: Vec<Option<Vec<Spanned>>> = series.iter().map(|_| None).collect();
    let (Some(&(a, _)), Some(&(_, b))) = (bounds.first(), bounds.last()) else {
        return Ok(Some(out));
    };
    debug_assert!(bounds.windows(2).all(|w| w[0].1 == w[1].0));
    let mut planned: Vec<Planned<'_>> = Vec::new();
    let mut wanted: Vec<(i64, i64)> = Vec::new();
    for (k, s) in series.iter().enumerate() {
        let id = s.def.id;
        let p = params(&s.def);
        if !p.stores(1) || !served(&w.root, u64::from(id)) || tree.changed(id) {
            continue;
        }
        let stores_minutes = p.stores(0);
        let mut c = Chart {
            tree,
            w,
            series: s,
            id,
            np: fold::node_params(&p),
            by_minute: stores_minutes && !matches!(minutes, Minutes::None),
            p,
            now,
            minutes: Vec::new(),
            fetched: Vec::new(),
            positions: Vec::new(),
        };
        let seen = match minutes {
            Minutes::None => Ok(()),
            _ if !c.by_minute => Ok(()),
            Minutes::Range => c.seen_minutes(&[(a, b)]),
            Minutes::Ends => {
                let mut ends = Vec::with_capacity(bounds.len() * 2);
                for &(lo, hi) in bounds {
                    // A point series is evaluated up to its credit limit, so a span's last edge may end there.
                    let until = if c.p.interval.is_none() {
                        c.p.credit_limit(hi, now).max(lo)
                    } else {
                        hi
                    };
                    ends.extend([(lo, ceil_q(lo)), (floor_q(until), until)]);
                }
                c.seen_minutes(&ends)
            }
        };
        if let Err(m) = seen {
            match m {
                Miss::Unserved => continue,
                Miss::Damaged => return Ok(None),
            }
        }
        match c.plan(bounds, (a, b, max), &mut wanted) {
            Ok(Some(buckets)) => planned.push((k, c, buckets)),
            Ok(None) | Err(Miss::Unserved) => {}
            Err(Miss::Damaged) => return Ok(None),
        }
    }
    if !fetch(r, v, &mut planned, wanted)? {
        return Ok(Some(out));
    }
    for (k, c, buckets) in planned {
        match c.evaluate(r, v, bounds, buckets, a)? {
            Ok(nodes) => out[k] = Some(nodes),
            Err(Miss::Unserved) => {}
            Err(Miss::Damaged) => return Ok(None),
        }
    }
    Ok(Some(out))
}

/// [`spans`] for `ids` at the reader's current view, the tree required.
#[cfg(test)]
pub(crate) fn spans_now(
    r: &std::sync::Arc<DurableReader>,
    ids: &[u32],
    bounds: &[(i64, i64)],
) -> Vec<Option<Vec<Spanned>>> {
    let v = r.snapshot().unwrap();
    let tree = r.tree_at(&v).expect("a tree");
    let all: Vec<&Series> = ids
        .iter()
        .map(|id| v.latest().registry().get(*id).expect("a series"))
        .collect();
    let w = tree.window(
        bounds[0].0 - kvik_tree::set::DAY,
        bounds[bounds.len() - 1].1,
    );
    let out = spans(r, &v, (&tree, &w), &all, bounds, r.now())
        .unwrap()
        .expect("no damaged part");
    r.end(v).unwrap();
    out
}
