//! Live rolling `Window` (roadmap 9.0j (c), the query design's QE-7): the window `[now − width, now)` of current, good
//! readings, kept by a [`Fold`] that reads what it does not hold from a static read at the batch's cut, in bounded
//! ranges ([`AtCut`]); no cut is kept (I7). A source answer above the grant, or a refused read, is never shown as the
//! window: the batch carries a `Corrected` with no rows and the `Opened` follows in a later batch.

use crate::durable::windows::edge;
use crate::durable::windows::sourced::AtCut;
use crate::read::{Aggregate, WindowResult};
use crate::time::TimeRange;
use crate::wfold::{Fold, Source};

use super::charts::series_at;
use super::walk::lost;
use super::*;

#[derive(Clone, Debug)]
pub(super) struct WindowRead {
    pub(super) series: SeriesId,
    width: i64,
    aggregate: Aggregate,
    pub(super) shown: Option<WindowResult>,
    fold: Option<Fold>,
    judged: i64,
    /// Set after a refused recompute: the next batch opens it again.
    pub(super) due: Option<i64>,
}

impl WindowRead {
    pub(super) fn new(series: SeriesId, width: i64, aggregate: Aggregate) -> Self {
        WindowRead {
            series,
            width,
            aggregate,
            shown: None,
            fold: None,
            judged: i64::MIN,
            due: None,
        }
    }
}

/// Brings rolling `Window` `w` to the batch's cut and `now`.
pub(super) fn window_read(
    at: &At<'_>,
    registry: &Registry,
    w: &mut WindowRead,
    walk: &Walk,
    lagged: bool,
    out: &mut Vec<LiveEvent>,
) -> Result<(), QueryError> {
    let id = w.series;
    let opened = w.shown.is_some();
    if opened {
        lost(walk, out);
    }
    let reopen = !opened || walk.reset.is_some() || !walk.gaps.is_empty() || lagged;
    let facts: Vec<&Stored> = walk
        .charted
        .iter()
        .filter(|s| s.row.series_id == id.0)
        .collect();
    let entry = walk.entries && walk.touched.contains(&id.0);
    if !reopen && !entry && facts.is_empty() && w.judged == at.now {
        return Ok(());
    }
    let s = series_at(registry, id)?;
    if reopen || entry {
        w.fold = None;
    }
    let fresh = w.fold.is_none();
    let fold = w
        .fold
        .get_or_insert_with(|| Fold::new(id.0, windows::params(&s.def), w.width));
    let mut src = AtCut::new(at.r, (at.v, at.inside.then_some(at.cut)), s)?;
    let mut whole = true;
    // A fresh fold seeds from the source and ignores what it is told (S3).
    if !fresh && !facts.is_empty() {
        // A fact may be withdrawn or outranked at its `t`: the fold takes what the view now has there.
        let mut ts: Vec<i64> = facts.iter().map(|f| f.row.t).collect();
        ts.sort_unstable();
        ts.dedup();
        let (lo, hi) = (ts[0], ts[ts.len() - 1]);
        // One span read while the facts lie within a window's width, else a point read per `t`, so a late fact far
        // back does not read everything between it and the newest.
        let spans: Vec<(i64, i64)> = if hi.saturating_sub(lo) <= w.width {
            vec![(lo, hi)]
        } else {
            ts.iter().map(|&t| (t, t)).collect()
        };
        for (a, b) in spans {
            // `t == i64::MAX` cannot be told by a half-open read: it is left to the next reseed.
            let Some(end) = b.checked_add(1) else {
                whole = false;
                continue;
            };
            let now_there = src.readings(id.0, a, end);
            whole &= now_there.complete;
            for &t in ts.iter().filter(|&&t| a <= t && t <= b) {
                let k = now_there.within.partition_point(|r| r.0 < t);
                fold.touched(t, now_there.within.get(k).filter(|r| r.0 == t));
            }
        }
    }
    let ev = fold.node(at.now, &mut src);
    if let Some(e) = src.take_error() {
        w.fold = None;
        return Err(e);
    }
    let ev = crate::wfold::Evaluated {
        complete: ev.complete && whole,
        ..ev
    };
    let span = (at.now.saturating_sub(w.width), at.now);
    w.judged = at.now;
    if !ev.complete {
        w.fold = None;
        w.due = Some(at.unsure);
        if w.shown.take().is_some() {
            out.push(LiveEvent::Corrected {
                series: id,
                span: TimeRange::new(Timestamp(span.0), Timestamp(span.1)),
                rows: Vec::new(),
            });
        }
        return Ok(());
    }
    w.due = None;
    let result = edge::window(s, ev.node, &w.aggregate, span)?;
    match &w.shown {
        Some(was) if !reopen && *was == result => {}
        Some(_) if !reopen => out.push(LiveEvent::Updated(Updated::Window {
            series: id,
            result: result.clone(),
        })),
        _ => out.push(LiveEvent::Opened(Answer::Window(result.clone()))),
    }
    w.shown = Some(result);
    Ok(())
}
