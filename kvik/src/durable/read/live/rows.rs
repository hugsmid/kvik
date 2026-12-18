//! Live `Facts` and `At` (roadmap 9.0j (a), the query design's section 3.6). A `Facts` read keeps no rows and no cut,
//! only the key of the last row it delivered (I7): its consumer holds the static read at each batch's cut up to that
//! key. Rows after it are read at the cut, at most `max_rows` a batch, until none is left; a fact the batch brings at
//! or below the key has its key read again at the cut, as `Corrected`. An `At` is read again at the cut when the batch
//! brings a fact of its series at or before its time. A reset, a loss or a lag opens either again.

use crate::durable::read::source::{FactStream, Plan, search_back};
use crate::durable::reader::facts::plan;
use crate::read::{Part, View as ReadView, at_span, row_key};
use crate::time::TimeRange;
use crate::types::{Fact, Quality};

use super::*;

#[cfg(test)]
thread_local! {
    /// Reads of rows and of `At` results on this thread, for the tests of idle reads.
    pub(super) static READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A row's place in a `Facts` read: event time, series, position.
pub(super) type RowKey = (Timestamp, SeriesId, Position);

#[derive(Clone, Debug)]
pub(super) struct FactsRead {
    sel: Selection,
    range: TimeRange,
    view: ReadView,
    opts: LiveOptions,
    pub(super) opened: bool,
    pub(super) members: Vec<SeriesId>,
    /// The key of the last row delivered.
    through: Option<RowKey>,
    /// Every row after `through` at the last cut was delivered.
    pub(super) complete: bool,
}

impl FactsRead {
    pub(super) fn new(sel: Selection, range: TimeRange, view: ReadView, opts: LiveOptions) -> Self {
        FactsRead {
            sel,
            range,
            view,
            opts,
            opened: false,
            members: Vec::new(),
            through: None,
            complete: false,
        }
    }

    fn holds(&self, k: RowKey) -> bool {
        self.through.is_some_and(|t| k <= t)
    }
}

#[derive(Clone, Debug)]
pub(super) struct AtRead {
    pub(super) series: SeriesId,
    t: Timestamp,
    view: ReadView,
    /// The result the consumer holds, once opened.
    pub(super) shown: Option<Option<Fact>>,
}

impl AtRead {
    pub(super) fn new(series: SeriesId, t: Timestamp, view: ReadView) -> Self {
        AtRead {
            series,
            t,
            view,
            shown: None,
        }
    }
}

fn stored_key(s: &Stored) -> RowKey {
    (
        Timestamp(s.row.t),
        SeriesId(s.row.series_id),
        pos(s.position),
    )
}

impl At<'_> {
    /// The plan of a read of `ids` in `view` at the batch's cut, which may lie inside the view's round.
    fn plan(&self, ids: &[SeriesId], view: ReadView) -> Result<Plan, QueryError> {
        let mut p = plan(self.r, self.v, ids, view)?;
        p.bound = p.bound.min(self.cut);
        Ok(p)
    }

    /// The rows of `ids` with `t` from `from` to `to`, both inclusive, after `after`: at most `limit`, and whether
    /// more are left.
    fn rows(
        &self,
        ids: &[SeriesId],
        view: ReadView,
        (from, to): (i64, i64),
        after: Option<RowKey>,
        limit: usize,
    ) -> Result<(Vec<Fact>, bool), QueryError> {
        #[cfg(test)]
        READS.with(|c| c.set(c.get() + 1));
        let plan = self.plan(ids, view)?;
        let stream = FactStream::new(self.r.clone(), self.v.clone(), plan, from, to);
        let mut rows = Vec::new();
        for f in stream {
            let f = f?;
            if after.is_some_and(|a| row_key(&f) <= a) {
                continue;
            }
            if rows.len() == limit {
                return Ok((rows, true));
            }
            rows.push(f);
        }
        Ok((rows, false))
    }
}

/// Keys whose times lie closer than this are read again in one pass.
const RUN: i64 = 60_000_000_000;

fn lost(w: &Walk, out: &mut Vec<LiveEvent>) {
    if let Some(above) = w.reset {
        out.push(LiveEvent::Reset { above: pos(above) });
    }
    for (a, b) in &w.gaps {
        out.push(LiveEvent::Gap {
            first: pos(*a),
            last: pos(*b),
        });
    }
}

/// Brings `Facts` `f` to the batch's cut.
pub(super) fn facts_read(
    at: &At<'_>,
    registry: &Registry,
    f: &mut FactsRead,
    w: &Walk,
    lagged: bool,
    out: &mut Vec<LiveEvent>,
) -> Result<(), QueryError> {
    if f.opened {
        lost(w, out);
    }
    // A lag leaves the batch's facts untaken, so the keys they changed are unknown: the read starts again.
    if !f.opened || w.reset.is_some() || !w.gaps.is_empty() || lagged {
        f.opened = true;
        f.members = at.resolve(&f.sel, registry);
        f.through = None;
        f.complete = false;
        out.push(LiveEvent::Opened(Answer::Facts));
    } else {
        let joined = members(at, registry, f, w, out)?;
        corrections(at, f, w, &joined, out)?;
    }
    if !f.complete {
        let from = f
            .through
            .map_or(f.range.from.0, |k| k.0.0.max(f.range.from.0));
        let to = f.range.to.0.saturating_sub(1);
        let (rows, more) = at.rows(&f.members, f.view, (from, to), f.through, f.opts.max_rows)?;
        if let Some(last) = rows.last() {
            f.through = Some(row_key(last));
        }
        f.complete = !more;
        if !rows.is_empty() {
            out.push(LiveEvent::Appended(Appended::Facts(rows)));
        }
    }
    Ok(())
}

/// The membership of `f` after the batch's entries: `Left`, and `Joined` with the rows up to `through`; returns the
/// series that joined.
fn members(
    at: &At<'_>,
    registry: &Registry,
    f: &mut FactsRead,
    w: &Walk,
    out: &mut Vec<LiveEvent>,
) -> Result<Vec<SeriesId>, QueryError> {
    if !w.entries {
        return Ok(Vec::new());
    }
    let now = at.resolve(&f.sel, registry);
    for id in f.members.iter().filter(|id| !now.contains(id)) {
        out.push(LiveEvent::Left { series: *id });
    }
    let mut joined = Vec::new();
    for (index, id) in now.iter().enumerate() {
        if f.members.contains(id) {
            continue;
        }
        let rows = match f.through {
            Some(k) if k.0 >= f.range.from => {
                let (rows, _) =
                    at.rows(&[*id], f.view, (f.range.from.0, k.0.0), None, usize::MAX)?;
                rows.into_iter().filter(|r| f.holds(row_key(r))).collect()
            }
            _ => Vec::new(),
        };
        out.push(LiveEvent::Joined {
            series: *id,
            info: Box::new(latest::series(at.v, &SeriesKey::Id(*id))?),
            index,
            part: Part::Rows(rows),
        });
        // Its rows after `through` follow in `Appended`.
        f.complete = false;
        joined.push(*id);
    }
    f.members = now;
    Ok(joined)
}

/// `Corrected` for each key at or below `through` whose rows the batch's facts changed; a fact after it leaves the
/// read owing rows.
fn corrections(
    at: &At<'_>,
    f: &mut FactsRead,
    w: &Walk,
    joined: &[SeriesId],
    out: &mut Vec<LiveEvent>,
) -> Result<(), QueryError> {
    let mut keys: BTreeMap<SeriesId, BTreeMap<Timestamp, Vec<Position>>> = BTreeMap::new();
    for s in &w.seen {
        let k = stored_key(s);
        let (t, id, p) = k;
        if !f.members.contains(&id) || joined.contains(&id) || t < f.range.from || t >= f.range.to {
            continue;
        }
        if !f.holds(k) {
            f.complete = false;
        }
        // A key is compared on (t, series): a later fact of the last key held may displace its row.
        if f.through.is_some_and(|h| (t, id) <= (h.0, h.1)) {
            keys.entry(id).or_default().entry(t).or_default().push(p);
        }
    }
    for (id, times) in keys {
        let times: Vec<(Timestamp, Vec<Position>)> = times.into_iter().collect();
        let mut i = 0;
        while i < times.len() {
            let first = times[i].0;
            let mut j = i;
            while j + 1 < times.len() && times[j + 1].0.0.saturating_sub(first.0) < RUN {
                j += 1;
            }
            let (rows, _) = at.rows(&[id], f.view, (first.0, times[j].0.0), None, usize::MAX)?;
            for (t, new) in &times[i..=j] {
                let here: Vec<&Fact> = rows.iter().filter(|r| r.t == *t).collect();
                // A fact the view does not show at its key changed nothing there.
                if !here.iter().any(|r| new.contains(&r.position)) {
                    continue;
                }
                out.push(LiveEvent::Corrected {
                    series: id,
                    span: TimeRange::new(*t, Timestamp(t.0.saturating_add(1))),
                    rows: here
                        .into_iter()
                        .filter(|r| f.holds(row_key(r)))
                        .cloned()
                        .collect(),
                });
            }
            i = j + 1;
        }
    }
    Ok(())
}

/// Brings `At` `a` to the batch's cut.
pub(super) fn at_read(
    at: &At<'_>,
    a: &mut AtRead,
    w: &Walk,
    lagged: bool,
    out: &mut Vec<LiveEvent>,
) -> Result<(), QueryError> {
    let opened = a.shown.is_some();
    if opened {
        lost(w, out);
    }
    let reopen = !opened || w.reset.is_some() || !w.gaps.is_empty();
    let touched = w
        .seen
        .iter()
        .any(|s| s.row.series_id == a.series.0 && s.row.t <= a.t.0);
    if !reopen && !lagged && !touched {
        return Ok(());
    }
    #[cfg(test)]
    READS.with(|c| c.set(c.get() + 1));
    // A reset can void the series' definition: the read answers none and the session goes on (Q-11491).
    let fact = match at
        .plan(&[a.series], a.view)
        .and_then(|plan| search_back(at.r, at.v, &plan, a.t.0, &|f| f.quality != Quality::Bad))
    {
        Err(QueryError::UnknownSeries) => None,
        x => x?,
    };
    if reopen {
        out.push(LiveEvent::Opened(Answer::At(fact.clone())));
    } else if a.shown.as_ref() != Some(&fact) {
        out.push(LiveEvent::Corrected {
            series: a.series,
            span: at_span(a.t),
            rows: fact.clone().into_iter().collect(),
        });
    }
    a.shown = Some(fact);
    Ok(())
}
