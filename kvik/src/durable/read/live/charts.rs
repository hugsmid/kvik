//! Live `Buckets` and `Calendar` (roadmap 9.0j (b), the query design's section 3.6). Each keeps the result its
//! consumer holds, the `now` it was judged at and, for an observed point series, the open span's fold ([`Edge`]); no
//! cut (I7). A batch extends the fold by the series' facts in `t` order and judges it at the batch's `now`; a late or
//! corrected fact, and a span `now` moved over, has the spans it touches read again at the batch's cut. A reset, a
//! loss or a lag opens either again. A read whose result cannot change with `now` reads nothing while idle.

use crate::durable::windows::edge::{self, Edge};
use crate::read::{
    Aggregate, Bucket, CalendarWindow, ChartData, Resolution, Window, WindowResult, chart_change,
};
use crate::time::TimeRange;

use super::walk::lost;
use super::*;

#[cfg(test)]
thread_local! {
    /// Reads of charts, calendar results and open spans on this thread, for the tests of idle reads.
    pub(super) static READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn counted() {
    #[cfg(test)]
    READS.with(|c| c.set(c.get() + 1));
}

#[derive(Clone, Debug)]
pub(super) struct BucketsRead {
    pub(super) series: SeriesId,
    range: TimeRange,
    resolution: Resolution,
    /// The chart the consumer holds, once opened.
    pub(super) shown: Option<ChartData>,
    /// The `now` it was judged at.
    judged: i64,
    /// The fold of the bucket holding `judged`.
    edge: Option<Edge>,
    /// When it may change with no new fact: the next bucket edge after `judged` (Q-11503).
    pub(super) due: Option<i64>,
}

impl BucketsRead {
    pub(super) fn new(series: SeriesId, range: TimeRange, resolution: Resolution) -> Self {
        BucketsRead {
            series,
            range,
            resolution,
            shown: None,
            judged: i64::MIN,
            edge: None,
            due: None,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct CalendarRead {
    pub(super) series: SeriesId,
    window: Window,
    aggregate: Aggregate,
    pub(super) shown: Option<WindowResult>,
    /// The period's span under the zones at the last cut.
    span: (i64, i64),
    judged: i64,
    edge: Option<Edge>,
    pub(super) due: Option<i64>,
}

impl CalendarRead {
    pub(super) fn new(
        series: SeriesId,
        period: crate::read::CalendarPeriod,
        zone: Option<crate::time::ZoneName>,
        aggregate: Aggregate,
    ) -> Self {
        CalendarRead {
            series,
            window: Window::Calendar {
                window: CalendarWindow::Period(period),
                zone,
            },
            aggregate,
            shown: None,
            span: (0, 0),
            judged: i64::MIN,
            edge: None,
            due: None,
        }
    }
}

pub(super) fn series_at(
    registry: &Registry,
    id: SeriesId,
) -> Result<&crate::durable::registry::Series, QueryError> {
    registry
        .get(id.0)
        .ok_or_else(|| crate::backend::Error::UnknownSeries(id.to_string()).query())
}

impl At<'_> {
    fn bound(&self) -> Option<LogPos> {
        self.inside.then_some(self.cut)
    }

    fn chart(
        &self,
        id: SeriesId,
        range: TimeRange,
        resolution: Resolution,
    ) -> Result<ChartData, QueryError> {
        counted();
        Ok(windows::buckets_in(
            self.r,
            (self.v, self.bound()),
            self.now,
            &[id],
            range,
            resolution,
        )?
        .remove(0))
    }

    fn edge(
        &self,
        s: &crate::durable::registry::Series,
        span: (i64, i64),
    ) -> Result<Option<Edge>, QueryError> {
        counted();
        Edge::read(self.r, (self.v, self.bound()), s, span)
    }
}

/// Whether results of series `p` change with `now` alone: an observed series' credit limit is `now` (spec §6).
fn observed(p: &km::summary::Params) -> bool {
    p.timing == KmTiming::Observed
}

/// How far past a span's end `now` still changes it: an interval reading counts once `t + d` has passed (spec §6).
fn settles(p: &km::summary::Params) -> i64 {
    p.interval.map_or(0, |iv| iv.length)
}

/// Brings `Buckets` `b` to the batch's cut and `now`.
pub(super) fn buckets_read(
    at: &At<'_>,
    registry: &Registry,
    b: &mut BucketsRead,
    w: &Walk,
    lagged: bool,
    out: &mut Vec<LiveEvent>,
) -> Result<(), QueryError> {
    let id = b.series;
    if b.shown.is_none() {
        return reopen_buckets(at, registry, b, out);
    }
    lost(w, out);
    if w.reset.is_some() || !w.gaps.is_empty() || lagged {
        return reopen_buckets(at, registry, b, out);
    }
    let facts: Vec<&Stored> = w
        .charted
        .iter()
        .filter(|s| s.row.series_id == id.0)
        .collect();
    if facts.is_empty() && b.judged == at.now && !(w.entries && w.touched.contains(&id.0)) {
        return Ok(());
    }
    let Some(shown) = b.shown.take() else {
        unreachable!("checked above")
    };
    let s = series_at(registry, id)?;
    let p = windows::params(&s.def);
    let new = match &shown {
        ChartData::Buckets { step, buckets } if !(w.entries && w.touched.contains(&id.0)) => {
            let step = i64::try_from(step.as_nanos()).unwrap_or(i64::MAX);
            let buckets = patch(at, (s, &p), b, (step, buckets), &facts)?;
            ChartData::Buckets {
                step: convert_step(step),
                buckets,
            }
        }
        // Raw facts depend on the facts of the range alone.
        ChartData::Facts(_)
            if !(w.entries && w.touched.contains(&id.0))
                && !facts
                    .iter()
                    .any(|f| f.row.t >= b.range.from.0 && f.row.t < b.range.to.0) =>
        {
            shown.clone()
        }
        _ => {
            b.edge = None;
            at.chart(id, b.range, b.resolution)?
        }
    };
    b.judged = at.now;
    settle_buckets(at, (s, &p), b, &new)?;
    out.extend(chart_change(id, &shown, &new));
    b.shown = Some(new);
    Ok(())
}

fn convert_step(step: i64) -> Duration {
    Duration::from_nanos(u64::try_from(step).unwrap_or(0))
}

fn reopen_buckets(
    at: &At<'_>,
    registry: &Registry,
    b: &mut BucketsRead,
    out: &mut Vec<LiveEvent>,
) -> Result<(), QueryError> {
    let chart = at.chart(b.series, b.range, b.resolution)?;
    let s = series_at(registry, b.series)?;
    let p = windows::params(&s.def);
    b.edge = None;
    b.judged = at.now;
    settle_buckets(at, (s, &p), b, &chart)?;
    out.push(LiveEvent::Opened(Answer::Buckets(chart.clone())));
    b.shown = Some(chart);
    Ok(())
}

/// The bucket of `buckets` holding `t`, if any.
fn holding(buckets: &[Bucket], t: i64) -> Option<usize> {
    let k = buckets.partition_point(|x| x.to.0 <= t);
    (k < buckets.len() && buckets[k].from.0 <= t).then_some(k)
}

/// The edge of the bucket holding the batch's `now`, read when it is not the one kept, and the next due time.
fn settle_buckets(
    at: &At<'_>,
    (s, p): (&crate::durable::registry::Series, &km::summary::Params),
    b: &mut BucketsRead,
    chart: &ChartData,
) -> Result<(), QueryError> {
    let ChartData::Buckets { buckets, .. } = chart else {
        b.edge = None;
        b.due = None;
        return Ok(());
    };
    if !observed(p) {
        b.edge = None;
        b.due = None;
        return Ok(());
    }
    let open = holding(buckets, at.now).map(|k| (buckets[k].from.0, buckets[k].to.0));
    if b.edge.as_ref().map(|e| e.span) != open {
        b.edge = match open {
            Some(span) if p.interval.is_none() => at.edge(s, span)?,
            _ => None,
        };
    }
    let last = buckets.last().map_or(i64::MIN, |x| x.to.0);
    let settle = settles(p);
    b.due = buckets
        .iter()
        .map(|x| x.from.0)
        .chain([last])
        .chain(
            buckets
                .iter()
                .map(|x| x.to.0.saturating_add(settle))
                .filter(|_| settle > 0),
        )
        .filter(|t| *t > at.now)
        .min();
    Ok(())
}

/// The buckets after the batch: the open one from its fold, the ones its facts or `now` touched read again.
fn patch(
    at: &At<'_>,
    (s, p): (&crate::durable::registry::Series, &km::summary::Params),
    b: &mut BucketsRead,
    (step, held): (i64, &[Bucket]),
    facts: &[&Stored],
) -> Result<Vec<Bucket>, QueryError> {
    let n = held.len();
    let mut redo = vec![false; n];
    let mut late = vec![false; n];
    let (lo, hi) = (b.judged.min(at.now), b.judged.max(at.now));
    let settle = settles(p);
    // Wholly ahead of `now` before and after: empty whatever its facts (spec §6 Windows).
    let ahead = |k: usize| observed(p) && held[k].from.0 > hi;
    let edge_k = b.edge.as_ref().and_then(|e| holding(held, e.span.0));
    for f in facts {
        let t = f.row.t;
        if t >= b.range.to.0 {
            continue;
        }
        if let Some(e) = b.edge.as_mut()
            && e.take(fact_out(f)).is_none()
        {
            if let Some(k) = edge_k {
                redo[k] = true;
            }
            continue;
        }
        let first = holding(held, t).unwrap_or(0);
        match p.interval {
            Some(iv) => {
                for (k, x) in held.iter().enumerate().skip(first) {
                    if x.from.0 >= t.saturating_add(iv.length) {
                        break;
                    }
                    late[k] = true;
                }
            }
            // A reading carries into later buckets up to the first holding one of its own (spec §6 edge stretches).
            None => {
                for k in first..n {
                    late[k] = true;
                    if k > first && held[k].count > 0 {
                        break;
                    }
                }
            }
        }
    }
    if edge_k.is_some_and(|k| late[k]) {
        b.edge = None;
    }
    for (r, l) in redo.iter_mut().zip(&late) {
        *r |= *l;
    }
    if observed(p) && lo != hi {
        for (k, x) in held.iter().enumerate() {
            if x.from.0 <= hi && x.to.0.saturating_add(settle) > lo {
                redo[k] = true;
            }
        }
    }
    let mut out = held.to_vec();
    // The bucket `now` left is judged once more from its fold; the one it entered is read as a fold.
    if let Some(e) = b.edge.as_mut()
        && let Some(k) = holding(held, e.span.0)
        && redo[k]
        && let Some(node) = e.node(at.now)
    {
        out[k] = edge::bucket(s, node, e.span);
        redo[k] = false;
    }
    let open = holding(held, at.now).filter(|_| observed(p) && p.interval.is_none());
    if let Some(k) = open
        && b.edge.as_ref().is_none_or(|e| e.span.0 != held[k].from.0)
    {
        b.edge = at.edge(s, (held[k].from.0, held[k].to.0))?;
        if redo[k]
            && let Some(e) = b.edge.as_mut()
            && let Some(node) = e.node(at.now)
        {
            out[k] = edge::bucket(s, node, e.span);
            redo[k] = false;
        }
    }
    let mut k = 0;
    while k < n {
        if !redo[k] || ahead(k) {
            k += 1;
            continue;
        }
        let mut j = k;
        while j + 1 < n && redo[j + 1] && !ahead(j + 1) {
            j += 1;
        }
        let range = TimeRange::new(held[k].from, held[j].to);
        let ChartData::Buckets { buckets, .. } =
            at.chart(b.series, range, Resolution::Step(convert_step(step)))?
        else {
            unreachable!("a fixed step gives buckets")
        };
        out[k..=j].clone_from_slice(&buckets);
        k = j + 1;
    }
    Ok(out)
}

/// Brings `Calendar` `c` to the batch's cut and `now`.
pub(super) fn calendar_read(
    at: &At<'_>,
    registry: &Registry,
    c: &mut CalendarRead,
    w: &Walk,
    lagged: bool,
    out: &mut Vec<LiveEvent>,
) -> Result<(), QueryError> {
    let id = c.series;
    let opened = c.shown.is_some();
    if opened {
        lost(w, out);
    }
    let reopen = !opened || w.reset.is_some() || !w.gaps.is_empty() || lagged;
    let facts: Vec<&Stored> = w
        .charted
        .iter()
        .filter(|s| s.row.series_id == id.0)
        .collect();
    if !reopen && !w.entries && facts.is_empty() && c.judged == at.now {
        return Ok(());
    }
    let s = series_at(registry, id)?;
    let p = windows::params(&s.def);
    // A zone entry may move the period (Q-10693: none is the site zone).
    let span = windows::span_in(at.r, registry, &c.window, at.now)
        .map_err(crate::backend::Error::query)?;
    let mut whole = reopen || span != c.span || (w.entries && w.touched.contains(&id.0));
    let (lo, hi) = (c.judged.min(at.now), c.judged.max(at.now));
    let settle = settles(&p);
    let moved = observed(&p) && lo != hi && span.0 <= hi && span.1.saturating_add(settle) > lo;
    let mut changed = moved;
    for f in &facts {
        let t = f.row.t;
        if t >= span.1
            || p.interval
                .is_some_and(|iv| t.saturating_add(iv.length) <= span.0)
        {
            continue;
        }
        changed = true;
        if let Some(e) = c.edge.as_mut()
            && e.take(fact_out(f)).is_none()
        {
            continue;
        }
        whole = true;
    }
    if !whole && !changed {
        c.judged = at.now;
        return Ok(());
    }
    let from_edge = match c.edge.as_mut() {
        Some(e) if !whole => e.node(at.now),
        _ => None,
    };
    let result = match from_edge {
        Some(node) => edge::window(s, node, &c.aggregate, span)?,
        None => {
            counted();
            let zones = registry;
            let r = windows::window_in(
                at.r,
                (at.v, at.bound()),
                zones,
                at.now,
                &[id],
                &c.window,
                &c.aggregate,
            )?;
            c.edge = if observed(&p) && at.now < span.1 {
                at.edge(s, span)?
            } else {
                None
            };
            r.into_iter().next().expect("one series")
        }
    };
    if at.now >= span.1 {
        c.edge = None;
    }
    c.span = span;
    c.judged = at.now;
    c.due = if observed(&p) {
        [span.0, span.1, span.1.saturating_add(settle)]
            .into_iter()
            .filter(|t| *t > at.now)
            .min()
    } else {
        None
    };
    match &c.shown {
        None => out.push(LiveEvent::Opened(Answer::Calendar(result.clone()))),
        Some(_) if reopen => out.push(LiveEvent::Opened(Answer::Calendar(result.clone()))),
        Some(was) if *was != result => out.push(LiveEvent::Updated(Updated::Window {
            series: id,
            result: result.clone(),
        })),
        Some(_) => {}
    }
    c.shown = Some(result);
    Ok(())
}
