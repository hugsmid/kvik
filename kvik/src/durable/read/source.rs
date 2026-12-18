//! Sources and the passes over them (the query design's §2.2): a pass reads several series over one event-time range
//! from every source within one memory grant; a read that would pass the grant narrows its range and reads again,
//! pass by pass, down to one key's positions, so that results are equal at any cap (Q-1063, Q-1068). Static `facts`
//! streams pass by pass; `at` searches back from its time in spans that double.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};

use kvik_log::reader::Wanted;
use kvik_log::writer::Position as LogPos;

use super::cache::{Grant, Shelf, held};
use super::log_source::{LogTail, wanted};
use super::merge;
use super::view::View;
use crate::durable::index::{Stored, fact_into, fact_out};
use crate::durable::reader::DurableReader;
use crate::error::QueryError;
use crate::types::Fact;

/// One pass: series ids in ascending order, an inclusive event-time range, and the positions read: above `above`
/// and at or below `upto`; `revisions` when revision files are read too (chunk design 5.1 C2d).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pass<'a> {
    pub(crate) series: &'a [u32],
    pub(crate) from: i64,
    pub(crate) to: i64,
    pub(crate) above: Option<LogPos>,
    pub(crate) upto: LogPos,
    pub(crate) revisions: bool,
}

/// What a source read for a pass.
#[derive(Debug)]
pub(crate) enum Read {
    /// The pass's facts in the merge's order ([`merge::sort`]).
    Rows(Vec<Stored>),
    /// They would pass the budget.
    TooMany,
}

/// A stream of facts within a position bound (the query design's §2.2 One trait, two homes).
pub(crate) trait Source {
    /// The facts of `pass`, keeping at most `budget` bytes, with room taken at once for the `expect` facts estimated
    /// (`kvik_log::reader::Within`).
    fn read(&mut self, pass: &Pass<'_>, budget: u64, expect: u64) -> Result<Read, QueryError>;
}

/// What a read selects: series with whether each is versioned, ascending by id; history or the current view; the
/// position bound (the cut, or a position or time as of which it reads).
#[derive(Clone, Debug)]
pub(crate) struct Plan {
    pub(crate) series: Vec<(u32, bool)>,
    pub(crate) history: bool,
    pub(crate) bound: LogPos,
}

impl Plan {
    fn versioned(&self, id: u32) -> bool {
        self.series
            .binary_search_by_key(&id, |(s, _)| *s)
            .is_ok_and(|k| self.series[k].1)
    }
}

fn segment_gone() -> QueryError {
    QueryError::NotAvailable {
        reason: "a log segment the read listed is gone".into(),
    }
}

/// The facts of one pass at `v`'s cut, merged from every source, with the grant that counts them; `None` when they
/// would pass the grant. A pass is read again rather than kept: a lookup verifies every batch it reads, so damage
/// after an earlier read is found (Q-1063). `listed` holds the segments the read's first pass listed: one gone at a
/// later pass ends the read (Q-1066).
fn pass(
    r: &DurableReader,
    v: &View,
    p: &Pass<'_>,
    expect: u64,
    listed: &mut Option<Vec<u64>>,
) -> Result<Option<(Vec<Stored>, Grant)>, QueryError> {
    let (rows, now) = match pass_once(r, v, p, expect) {
        Err(QueryError::NotAvailable { .. }) => {
            r.find_losses()?;
            pass_once(r, v, p, expect)?
        }
        other => other?,
    };
    if let Some(now) = now {
        still_listed(listed, now)?;
    }
    Ok(rows)
}

/// Fails when a segment of `listed` is not in `now`; notes `now` as the first listing (Q-1066).
fn still_listed(listed: &mut Option<Vec<u64>>, now: Vec<u64>) -> Result<(), QueryError> {
    match listed {
        Some(first) if first.iter().any(|id| now.binary_search(id).is_err()) => Err(segment_gone()),
        Some(_) => Ok(()),
        None => {
            *listed = Some(now);
            Ok(())
        }
    }
}

/// The rows of a pass, and the segments its log reads listed; `None` when it read nothing from the log.
type Once = (Option<(Vec<Stored>, Grant)>, Option<Vec<u64>>);

fn pass_once(r: &DurableReader, v: &View, p: &Pass<'_>, expect: u64) -> Result<Once, QueryError> {
    let grant = r.memory().admit();
    let budget = grant.rows();
    let mut parts: Vec<Vec<Stored>> = Vec::new();
    let mut listed: Option<Vec<u64>> = None;
    // Positions at or below C(g) from chunks, the rest from the log (chunk design 5.1 C2c, V-2).
    let chunks = v.chunks();
    if !chunks.files().is_empty() {
        match r.chunk_source(v, p.revisions).read(p, budget, expect)? {
            Read::Rows(rows) => parts.push(rows),
            Read::TooMany => return Ok((None, None)),
        }
    }
    for (above, upto) in chunks.tail_spans(p.above, p.upto) {
        let room = budget.saturating_sub(parts.iter().map(held).sum());
        let mut tail = LogTail {
            reader: r,
            view: v,
            listed: Vec::new(),
        };
        let read = tail.read(&Pass { above, upto, ..*p }, room, expect)?;
        let all = listed.get_or_insert_with(Vec::new);
        all.append(&mut tail.listed);
        all.sort_unstable();
        all.dedup();
        match read {
            Read::Rows(rows) => parts.push(rows),
            Read::TooMany => return Ok((None, listed)),
        }
    }
    Ok((Some((merge::merge(parts), grant)), listed))
}

/// A part of a read: an inclusive event-time range over the plan's series from `lo` to `hi`, exclusive, and the
/// positions above `above` and at or below `upto`; `last` when no part of the same key follows it.
#[derive(Clone, Copy, Debug)]
struct Part {
    from: i64,
    to: i64,
    lo: usize,
    hi: usize,
    above: Option<LogPos>,
    upto: LogPos,
    last: bool,
}

/// Whether a plan's passes read revision files: history, or a bound below the cut (Q-4043).
fn revisions(plan: &Plan, v: &View) -> bool {
    plan.history || plan.bound != v.cut().durable
}

/// A position as one number, generation then sequence.
fn linear(p: Option<LogPos>) -> u128 {
    p.map_or(0, |p| {
        (u128::from(p.generation) << 64) | u128::from(p.sequence)
    })
}

fn position(n: u128) -> LogPos {
    LogPos {
        generation: u32::try_from(n >> 64).expect("from two positions"),
        sequence: n as u64,
    }
}

impl Part {
    fn whole(plan: &Plan, from: i64, to: i64) -> Self {
        Part {
            from,
            to,
            lo: 0,
            hi: plan.series.len(),
            above: None,
            upto: plan.bound,
            last: true,
        }
    }

    /// Whether the part is one key's positions narrowed from the plan's.
    fn narrowed(&self, plan: &Plan) -> bool {
        self.above.is_some() || self.upto != plan.bound
    }

    /// The part in two, in the order they are read (earlier time, lower series or lower positions first, or the
    /// reverse when `later_first`); `None` for one key at one position.
    fn halves(self, later_first: bool) -> Option<(Part, Part)> {
        let (a, b) = if self.from < self.to {
            let mid = i64::try_from((i128::from(self.from) + i128::from(self.to)).div_euclid(2))
                .expect("between two i64");
            (
                Part { to: mid, ..self },
                Part {
                    from: mid + 1,
                    ..self
                },
            )
        } else if self.hi - self.lo > 1 {
            let mid = self.lo + (self.hi - self.lo) / 2;
            (Part { hi: mid, ..self }, Part { lo: mid, ..self })
        } else {
            let (lo, hi) = (linear(self.above), linear(Some(self.upto)));
            if hi - lo < 2 {
                return None;
            }
            let mid = position(lo + (hi - lo) / 2);
            let (a, b) = (
                Part { upto: mid, ..self },
                Part {
                    above: Some(mid),
                    ..self
                },
            );
            // The key's fold ends at the half read last.
            return Some(if later_first {
                (
                    Part { last: false, ..b },
                    Part {
                        last: self.last,
                        ..a
                    },
                )
            } else {
                (
                    Part { last: false, ..a },
                    Part {
                        last: self.last,
                        ..b
                    },
                )
            });
        };
        Some(if later_first { (b, a) } else { (a, b) })
    }
}

fn too_large() -> QueryError {
    QueryError::NotAvailable {
        reason: "one fact passes the reader's memory cap".into(),
    }
}

/// `TooLarge` when the estimate of a read of `series` from `from` to `to` passes `max_scan`, before its cut is taken
/// or any pass reads (I3). An estimate the log cannot give yet (no lookup of this reader has listed the segments) is
/// no refusal: the count as the read goes still bounds it (Q-11170).
pub(crate) fn within_max_scan(
    r: &DurableReader,
    series: &[u32],
    from: i64,
    to: i64,
) -> Result<(), QueryError> {
    let Some(max) = r.limits.max_scan else {
        return Ok(());
    };
    if from > to {
        return Ok(());
    }
    let wanted: Vec<Wanted> = series
        .iter()
        .map(|&series_id| Wanted {
            series_id,
            from,
            to,
        })
        .collect();
    match r.estimate(&wanted) {
        Some(facts) if facts > max => Err(QueryError::TooLarge { facts }),
        _ => Ok(()),
    }
}

/// The parts of a read still to come and the state of one key read in several parts (Q-1068).
#[derive(Debug)]
struct Parts {
    stack: Vec<Part>,
    later_first: bool,
    listed: Option<Vec<u64>>,
    /// The current view's fact of a key read in parts, so far.
    fold: Option<Stored>,
    /// Facts read by every pass so far, parts read again included, against `max_scan`.
    read: u64,
}

/// The next rows of a read, in order.
enum Unit {
    Rows(Vec<Stored>, Grant, Part),
    /// The current view's fact of a key read in several parts.
    Folded(Stored),
}

impl Parts {
    fn new(part: Option<Part>, later_first: bool, listed: Option<Vec<u64>>) -> Self {
        Parts {
            stack: part.into_iter().collect(),
            later_first,
            listed,
            fold: None,
            read: 0,
        }
    }

    /// The next part's rows of `plan`'s view, narrowing parts that do not fit; `None` at the end.
    fn next(
        &mut self,
        r: &DurableReader,
        v: &View,
        plan: &Plan,
    ) -> Result<Option<Unit>, QueryError> {
        let ids: Vec<u32> = plan.series.iter().map(|(s, _)| *s).collect();
        while let Some(p) = self.stack.pop() {
            r.check(v)?;
            let pass_of = Pass {
                series: &ids[p.lo..p.hi],
                from: p.from,
                to: p.to,
                above: p.above,
                upto: p.upto,
                revisions: revisions(plan, v),
            };
            // Sized from the facts the log reader expects, so that a part too large is split before it is read
            // rather than after (Q-1132); a part whose estimate is wrong still meets `TooMany` below.
            let expect = if p.narrowed(plan) {
                0
            } else {
                r.estimate(&wanted(&pass_of)).unwrap_or(0)
            };
            let fits = r.memory().rows_hint() / (2 * std::mem::size_of::<Stored>() as u64);
            if expect > fits
                && let Some((first, second)) = p.halves(self.later_first)
            {
                self.stack.extend([second, first]);
                continue;
            }
            let expect = expect.saturating_add(expect / 8);
            let Some((mut rows, grant)) = pass(r, v, &pass_of, expect, &mut self.listed)? else {
                let (first, second) = p.halves(self.later_first).ok_or_else(too_large)?;
                self.stack.extend([second, first]);
                continue;
            };
            self.read = self.read.saturating_add(rows.len() as u64);
            // Bytes are charged at the decoded rows' size until reads count their own bytes (Q-12035).
            let n = rows.len() as u64;
            super::admit::budget::charge(n.saturating_mul(std::mem::size_of::<Stored>() as u64), n);
            if r.limits.max_scan.is_some_and(|m| self.read > m) {
                return Err(QueryError::TooLarge { facts: self.read });
            }
            merge::keep_view(&mut rows, plan.history, |id| plan.versioned(id));
            if !plan.history && p.narrowed(plan) {
                let v = plan.versioned(ids[p.lo]);
                for s in rows {
                    if self
                        .fold
                        .as_ref()
                        .is_none_or(|b| merge::rank(&s, v) > merge::rank(b, v))
                    {
                        self.fold = Some(s);
                    }
                }
                drop(grant);
                if p.last
                    && let Some(s) = self.fold.take()
                {
                    return Ok(Some(Unit::Folded(s)));
                }
                continue;
            }
            if !rows.is_empty() {
                return Ok(Some(Unit::Rows(rows, grant, p)));
            }
        }
        Ok(None)
    }
}

/// Parts read again because an admission emptied their shelf, over the process (the query design's QE-9a, Q-9970).
pub(crate) static PASS_REREADS: AtomicU64 = AtomicU64::new(0);

/// Static `facts` (spec §2.3), streamed pass by pass at one cut: event-time order, then series, then position. The
/// rows of a pass wait for delivery on a shelf under their grant; an admission that empties the shelf has the stream
/// read that part again and pass over every row up to the last it yielded (Q-1067, Q-1096).
#[derive(Debug)]
pub(crate) struct FactStream {
    reader: Arc<DurableReader>,
    view: Option<Arc<View>>,
    plan: Plan,
    parts: Parts,
    shelf: Option<(Arc<Shelf>, Part)>,
    /// The key of the last row yielded: the stream's rows come in strictly ascending keys.
    yielded: Option<(i64, u32, LogPos)>,
    /// The next row, taken off its part before the rest is shelved, or a key's fold.
    ready: Option<Stored>,
    /// The query slot held until the stream ends (the query design's §3.4).
    slot: Option<super::admit::Slot>,
    /// A statement's slot, kept until the stream drops (Q-11689).
    statement: Option<Arc<super::admit::Slot>>,
}

impl FactStream {
    /// The facts of `plan` with `t` from `from` to `to`, both inclusive, at `view`'s cut.
    pub(crate) fn new(
        reader: Arc<DurableReader>,
        view: Arc<View>,
        plan: Plan,
        from: i64,
        to: i64,
    ) -> Self {
        let whole = (from <= to && !plan.series.is_empty()).then(|| Part::whole(&plan, from, to));
        FactStream {
            reader,
            view: Some(view),
            parts: Parts::new(whole, false, None),
            plan,
            shelf: None,
            yielded: None,
            ready: None,
            slot: None,
            statement: None,
        }
    }

    /// Holds `slot` until the stream ends or goes unread for [`super::admit::IDLE`].
    pub(crate) fn hold(&mut self, slot: Option<super::admit::Slot>) {
        if let Some(s) = &slot {
            s.for_stream();
        }
        self.slot = slot;
    }

    /// Keeps a statement's slot until the stream drops (Q-11689).
    pub(crate) fn keep(&mut self, slot: Option<Arc<super::admit::Slot>>) {
        self.statement = slot;
    }

    fn end(&mut self) {
        self.slot = None;
        self.parts.stack.clear();
        self.shelf = None;
        if self.view.take().is_some() {
            self.reader.release_dropped();
        }
    }

    /// The next row of the shelf; `None` once it is empty or emptied.
    fn pop(&mut self) -> Option<Stored> {
        let (shelf, part) = self.shelf.as_ref()?;
        let mut g = shelf.lock().unwrap_or_else(PoisonError::into_inner);
        let Some((rows, _)) = g.as_mut() else {
            let part = *part;
            drop(g);
            PASS_REREADS.fetch_add(1, Ordering::Relaxed);
            self.shelf = None;
            self.parts.stack.push(part);
            return None;
        };
        if let Some(s) = rows.next() {
            if rows.as_slice().is_empty() {
                *g = None;
                drop(g);
                self.shelf = None;
            }
            return Some(s);
        }
        *g = None;
        drop(g);
        self.shelf = None;
        None
    }

    /// Whether `s` comes after the last row yielded ([`beyond`]).
    fn beyond_yielded(&self, s: &Stored) -> bool {
        beyond(self.plan.history, self.yielded, s)
    }

    fn step(&mut self) -> Result<bool, QueryError> {
        let v = self.view.clone().expect("a view while parts remain");
        match self.parts.next(&self.reader, &v, &self.plan)? {
            None => Ok(false),
            Some(Unit::Folded(s)) => {
                self.ready = Some(s);
                Ok(true)
            }
            Some(Unit::Rows(rows, grant, part)) => {
                let bytes = held(&rows);
                let mut rows = rows.into_iter();
                // The first new row is taken before the rest is shelved, so every read of a part yields one or ends
                // it, whatever other threads' admissions empty (Q-1067).
                let (history, yielded) = (self.plan.history, self.yielded);
                let old = rows
                    .as_slice()
                    .partition_point(|s| !beyond(history, yielded, s));
                self.ready = rows.nth(old);
                if self.ready.is_some() && !rows.as_slice().is_empty() {
                    let shelf = self.reader.memory().shelve(rows, grant, bytes);
                    self.shelf = Some((shelf, part));
                }
                Ok(true)
            }
        }
    }
}

impl Iterator for FactStream {
    type Item = Result<Fact, QueryError>;

    fn next(&mut self) -> Option<Self::Item> {
        let Some(slot) = self.slot.take() else {
            let _charging = self.statement.as_ref().map(|s| s.charging());
            return self.rows();
        };
        if !slot.enter() {
            self.ready = None;
            self.end();
            return Some(Err(QueryError::Idle));
        }
        let charging = slot.charging();
        let out = self.rows();
        drop(charging);
        slot.leave();
        if self.view.is_some() {
            self.slot = Some(slot);
        }
        out
    }
}

impl FactStream {
    fn rows(&mut self) -> Option<Result<Fact, QueryError>> {
        loop {
            if let Some(s) = self.ready.take().or_else(|| self.pop()) {
                if !self.beyond_yielded(&s) {
                    continue;
                }
                self.yielded = Some((s.row.t, s.row.series_id, s.position));
                return Some(Ok(fact_into(s)));
            }
            if self.shelf.is_some() {
                continue;
            }
            self.view.as_ref()?;
            match self.step() {
                Ok(true) => {}
                Ok(false) => {
                    self.end();
                    return None;
                }
                Err(e) => {
                    self.end();
                    return Some(Err(e));
                }
            }
        }
    }
}

impl Drop for FactStream {
    fn drop(&mut self) {
        self.end();
    }
}

/// Whether `s` comes after the last row yielded, `yielded`: by `(t, series, position)` in history, by `(t, series)` in
/// the current view, whose fact at a key a part read again may hold at another position (Q-1096).
fn beyond(history: bool, yielded: Option<(i64, u32, LogPos)>, s: &Stored) -> bool {
    let Some((t, series, position)) = yielded else {
        return true;
    };
    if history {
        (s.row.t, s.row.series_id, s.position) > (t, series, position)
    } else {
        (s.row.t, s.row.series_id) > (t, series)
    }
}

#[cfg(test)]
thread_local! {
    /// The event-time span [`each_row`] has read on this thread, in nanoseconds summed over calls.
    pub(crate) static EACH_ROW_SPAN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// What a [`FactStream`] of `plan` from `from` to `to`, both inclusive, at `v`'s cut yields, given to `each` as each
/// pass is read, for a caller that takes every row at once: no row waits on a shelf or is read again (Q-1132).
pub(crate) fn each_row(
    r: &DurableReader,
    v: &View,
    plan: &Plan,
    from: i64,
    to: i64,
    mut each: impl FnMut(Stored),
) -> Result<(), QueryError> {
    #[cfg(test)]
    EACH_ROW_SPAN.with(|c| {
        c.set(
            c.get()
                .saturating_add(to.saturating_sub(from).max(0) as u64),
        )
    });
    if from > to || plan.series.is_empty() {
        return Ok(());
    }
    let mut parts = Parts::new(Some(Part::whole(plan, from, to)), false, None);
    while let Some(unit) = parts.next(r, v, plan)? {
        match unit {
            Unit::Rows(rows, grant, _) => {
                rows.into_iter().for_each(&mut each);
                drop(grant);
            }
            Unit::Folded(s) => each(s),
        }
    }
    Ok(())
}

/// The span `at` first searches back over, doubled at each step.
const FIRST_SPAN: i64 = 3_600_000_000_000;

/// The facts a series' first span of [`search_back_each`] is cut to hold.
const FIRST_FACTS: u64 = 64;

/// What a probe for earlier facts may keep: past it, there are some.
const PROBE: u64 = 4 << 10;

/// Whether the plan's series hold no fact at or before `to`, from one lookup that keeps a few facts at most; `false`
/// when it cannot tell. Its listing is checked against the call's (Q-1066).
fn nothing_at_or_before(
    r: &DurableReader,
    v: &View,
    plan: &Plan,
    to: i64,
    listed: &mut Option<Vec<u64>>,
) -> Result<bool, QueryError> {
    let grant = r.memory().admit();
    let wanted: Vec<kvik_log::reader::Wanted> = plan
        .series
        .iter()
        .map(|&(series_id, _)| kvik_log::reader::Wanted {
            series_id,
            from: i64::MIN,
            to,
        })
        .collect();
    let within = kvik_log::reader::Within {
        budget: PROBE.min(grant.rows()),
        above: None,
        upto: Some(plan.bound),
        expect: 0,
    };
    match r.lookup_within(v, &wanted, within) {
        Ok((found, now)) => {
            still_listed(listed, now)?;
            Ok(found.is_some_and(|f| f.is_empty()))
        }
        Err(QueryError::NotAvailable { .. }) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The fact `pick` chooses among the view's facts at or before `t`, searching back from `t` in spans that double,
/// each read in passes that fit, later first; the first span holding one decides. After the first empty span one
/// probe ends the search when the series hold no earlier fact (Q-1065). One listing holds for the whole call (Q-1066).
pub(crate) fn search_back(
    r: &DurableReader,
    v: &View,
    plan: &Plan,
    t: i64,
    pick: &dyn Fn(&Fact) -> bool,
) -> Result<Option<Fact>, QueryError> {
    if plan.series.is_empty() {
        return Ok(None);
    }
    let mut to = t;
    let mut span = FIRST_SPAN;
    let mut probed = false;
    let mut listed = None;
    loop {
        let from = to.saturating_sub(span - 1);
        let mut parts = Parts::new(Some(Part::whole(plan, from, to)), true, listed.take());
        while let Some(unit) = parts.next(r, v, plan)? {
            let found = match &unit {
                Unit::Rows(rows, _, _) => rows
                    .iter()
                    .map(fact_out)
                    .filter(|f| pick(f))
                    .max_by_key(|f| (f.t, f.position)),
                Unit::Folded(s) => Some(fact_out(s)).filter(|f| pick(f)),
            };
            if found.is_some() {
                return Ok(found);
            }
        }
        listed = parts.listed;
        if from == i64::MIN {
            return Ok(None);
        }
        if !probed {
            probed = true;
            if nothing_at_or_before(r, v, plan, from - 1, &mut listed)? {
                return Ok(None);
            }
        }
        to = from - 1;
        span = span.saturating_mul(2);
    }
}

/// For each series of `plan`, in its order, the fact `pick` chooses among its view's facts at or before `t`, as
/// [`search_back`] finds it for that series alone, from one search of them all: spans that double, each read once for
/// the series still unfound, and after the first span one probe for each of those (Q-1131). The first span is cut to
/// hold about [`FIRST_FACTS`] facts a series by the lookups' counts (Q-1132): the first span holding a series' fact
/// holds its latest, whatever the spans.
pub(crate) fn search_back_each(
    r: &DurableReader,
    v: &View,
    plan: &Plan,
    t: i64,
    pick: &dyn Fn(&Fact) -> bool,
) -> Result<Vec<Option<Fact>>, QueryError> {
    let mut found: Vec<Option<Fact>> = vec![None; plan.series.len()];
    let at = |id: u32| {
        plan.series
            .binary_search_by_key(&id, |(s, _)| *s)
            .expect("a series of the plan")
    };
    let mut left = plan.clone();
    let first = Pass {
        series: &plan.series.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
        from: t.saturating_sub(FIRST_SPAN - 1),
        to: t,
        above: None,
        upto: plan.bound,
        revisions: revisions(plan, v),
    };
    let span = match r.estimate(&super::log_source::wanted(&first)) {
        Some(n) if n > FIRST_FACTS * plan.series.len() as u64 => {
            let cut = i128::from(FIRST_SPAN) * i128::from(FIRST_FACTS) * plan.series.len() as i128
                / i128::from(n);
            i64::try_from(cut).unwrap_or(FIRST_SPAN).max(1)
        }
        _ => FIRST_SPAN,
    };
    let (mut to, mut span, mut probed, mut listed) = (t, span, false, None);
    while !left.series.is_empty() {
        let from = to.saturating_sub(span - 1);
        let mut parts = Parts::new(Some(Part::whole(&left, from, to)), true, listed.take());
        while let Some(unit) = parts.next(r, v, &left)? {
            let picked: Vec<Fact> = match &unit {
                Unit::Rows(rows, _, _) => rows.iter().map(fact_out).filter(|f| pick(f)).collect(),
                Unit::Folded(s) => Some(fact_out(s)).filter(|f| pick(f)).into_iter().collect(),
            };
            for f in picked {
                let slot = &mut found[at(f.series.0)];
                if slot
                    .as_ref()
                    .is_none_or(|g| (f.t, f.position) > (g.t, g.position))
                {
                    *slot = Some(f);
                }
            }
        }
        listed = parts.listed;
        left.series.retain(|(id, _)| found[at(*id)].is_none());
        if from == i64::MIN {
            break;
        }
        if !probed {
            probed = true;
            let mut still = Vec::with_capacity(left.series.len());
            for &s in &left.series {
                let one = Plan {
                    series: vec![s],
                    history: left.history,
                    bound: left.bound,
                };
                if !nothing_at_or_before(r, v, &one, from - 1, &mut listed)? {
                    still.push(s);
                }
            }
            left.series = still;
        }
        to = from - 1;
        span = span.saturating_mul(2);
    }
    Ok(found)
}

#[cfg(test)]
mod tests;
