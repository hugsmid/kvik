//! The window fold (roadmap 5.4): one per (series, width), the §6 window
//! `[now − width, now)` exact at every evaluation. Whole UTC minutes inside the window are cached as nodes, merged
//! into quarters and hours on a wide fold; the minutes holding the edges stay raw, as does every minute of a narrow
//! fold. Readings it does not hold come from a [`Source`]. Parameters are fixed at creation: a registry change of the
//! series drops the fold.

mod units;

#[cfg(test)]
mod measure;
#[cfg(test)]
mod node_tests;
#[cfg(test)]
mod tests;

use crate::fold::{self, Reading};
use kvik_model::summary::Params;
use kvik_model::types::{HOUR, MINUTE, Nanos, QUARTER};
use kvik_tree as kt;
use units::{Coalesce, Unit, edit, minute_floor, minutes, node_bytes, reading_bytes};

/// Widest narrow fold: the recent window's span.
pub(crate) const RAW_WIDTH: Nanos = 15 * MINUTE;

/// Widest range a seed asks its source for at once, so that a wide window is not read into one answer (Q-8240);
/// an interval series is asked for an interval length where that is longer.
pub(crate) const SEED_SPAN: Nanos = 60 * MINUTE;

/// Clean minutes a seed gathers before it merges them, so that a window of years never holds a node a minute.
const SEED_UNITS: usize = 8 * 60;

/// Where a fold gets readings it does not hold: current, not bad quality, strictly increasing `t`.
pub(crate) trait Source {
    /// Readings with `t` in `[from, to)` and the last one before `from`.
    fn readings(&mut self, series: u32, from: Nanos, to: Nanos) -> Sourced;

    /// The node of the aligned quarter or hour `[from, to)`: exactly `kt::fold` over its current readings, bit for
    /// bit. No edge stretch, no prior reading and no held `last`: the fold adds the stretches itself, so a window
    /// evaluation in place of the bare core would count them twice. `None`: ask for the readings. A source as of an
    /// older position, a replay's or a gate's, never overrides this (Q-12756).
    fn node(&mut self, _series: u32, _from: Nanos, _to: Nanos) -> Option<kt::Node> {
        None
    }
}

/// A source's answer; `complete` is false when a read failed or found damage and `within` holds what was read.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Sourced {
    pub before: Option<Reading>,
    pub within: Vec<Reading>,
    pub complete: bool,
}

/// One evaluation: the window's node, whether every source answer it used was complete, the calls for readings made
/// and the units taken as nodes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Evaluated {
    pub node: kt::Node,
    pub complete: bool,
    pub reopened: u32,
    pub nodes: u32,
}

/// A fold of one series over one width.
#[derive(Clone, Debug)]
pub(crate) struct Fold {
    series: u32,
    params: Params,
    np: kt::Params,
    width: Nanos,
    coalesce: Coalesce,
    seeded: bool,
    /// An answer behind the held state was incomplete: the next evaluation seeds again.
    partial: bool,
    /// Contiguous, from the minute holding the last start through the minute holding the last `now`; empty for an
    /// interval series.
    units: Vec<Unit>,
    /// The merge of the units between the first and the last; held only while they are clean, folded and coalesced,
    /// and unchanged since (Q-12757).
    middle: Option<kt::Node>,
    /// Readings at or after the units' end; for an interval series every reading from the last start's reach.
    ahead: Vec<Reading>,
    /// The last reading before the first unit, unless `before_dirty`.
    before: Option<Reading>,
    before_dirty: bool,
    last_now: Nanos,
    #[cfg(test)]
    seed_peak: usize,
    #[cfg(test)]
    unit_peak: usize,
}

impl Fold {
    /// An empty fold; its first evaluation seeds it from the source.
    pub(crate) fn new(series: u32, params: Params, width: Nanos) -> Self {
        assert!(width > 0, "a window has a positive width");
        Fold {
            series,
            np: fold::node_params(&params),
            params,
            width,
            coalesce: Coalesce::default(),
            seeded: false,
            partial: false,
            units: Vec::new(),
            middle: None,
            ahead: Vec::new(),
            before: None,
            before_dirty: false,
            last_now: Nanos::MIN,
            #[cfg(test)]
            seed_peak: 0,
            #[cfg(test)]
            unit_peak: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_coalesce(mut self, c: Coalesce) -> Self {
        self.coalesce = c;
        self
    }

    fn narrow(&self) -> bool {
        self.width <= RAW_WIDTH
    }

    fn interval(&self) -> bool {
        self.params.interval.is_some()
    }

    /// A fact of the series was taken, withdrawn or outranked at `t`: `r` is the reading now current there, `None`
    /// when no usable reading is.
    pub(crate) fn touched(&mut self, t: Nanos, r: Option<&Reading>) {
        if !self.seeded {
            return;
        }
        let (lo, hi) = match (self.units.first(), self.units.last()) {
            (Some(a), Some(b)) => (a.start, b.end),
            _ => (Nanos::MIN, Nanos::MIN),
        };
        if self.interval() || t >= hi {
            edit(&mut self.ahead, t, r);
        } else if t >= lo {
            let i = self.units.partition_point(|u| u.end <= t);
            self.units[i].edit(t, r);
            if i > 0 && i + 1 < self.units.len() {
                self.middle = None;
            }
        } else if !self.before_dirty {
            // only a later reading or a change of the held one can alter the last reading before `lo`.
            let held = self.before.as_ref().map(|b| b.0);
            match r {
                Some(r) if held.is_none_or(|h| t >= h) => self.before = Some(r.clone()),
                Some(_) => {}
                None if held.is_some_and(|h| t < h) => {}
                None => self.before_dirty = true,
            }
        }
    }

    /// Positions were voided: everything held is dropped.
    pub(crate) fn reset(&mut self) {
        self.seeded = false;
        self.partial = false;
        self.units = Vec::new();
        self.middle = None;
        self.ahead = Vec::new();
        self.before = None;
        self.before_dirty = false;
    }

    /// The §6 window `[now − width, now)` with credit limit `now`. `now` never decreases between calls.
    pub(crate) fn node(&mut self, now: Nanos, src: &mut dyn Source) -> Evaluated {
        debug_assert!(now >= self.last_now, "now never decreases");
        self.last_now = now;
        let start = now.saturating_sub(self.width);
        let mut reader = Reader {
            src,
            series: self.series,
            kind: self.np.kind,
            calls: 0,
            nodes: 0,
            complete: true,
        };
        if self.partial {
            self.reset();
        }
        let node = if self.interval() {
            self.interval_node(start, now, &mut reader)
        } else {
            self.minute_node(start, now, &mut reader)
        };
        self.partial = !reader.complete;
        Evaluated {
            node,
            complete: reader.complete,
            reopened: reader.calls,
            nodes: reader.nodes,
        }
    }

    fn interval_node(&mut self, start: Nanos, now: Nanos, rd: &mut Reader<'_>) -> kt::Node {
        let reach = fold::reach(&self.params, start);
        if !self.seeded {
            let hi = minute_floor(now).saturating_add(MINUTE).max(reach);
            let mut held = Vec::new();
            let mut at = reach;
            // A range of one interval length holds one reading at most.
            let length = self.params.interval.map_or(0, |iv| iv.length);
            while at < hi {
                let to = at.saturating_add(SEED_SPAN.max(length)).min(hi);
                held.extend(rd.read(at, to).within);
                at = to;
            }
            held.extend(rd.read(hi, Nanos::MAX).within);
            self.ahead = held;
            self.seeded = true;
        }
        let keep = self.ahead.partition_point(|(t, _)| *t < reach);
        self.ahead.drain(..keep);
        fold::interval_window(&self.params, &self.ahead, start, now, now)
    }

    fn minute_node(&mut self, start: Nanos, now: Nanos, rd: &mut Reader<'_>) -> kt::Node {
        let lo = minute_floor(start);
        let hi = minute_floor(now).saturating_add(MINUTE);
        if self.seeded {
            self.advance(lo, hi);
        } else {
            let wide = !self.narrow();
            let mut units: Vec<Unit> = Vec::new();
            let mut before = None;
            // `units[merged..]` may still hold minutes; `merged` lies on an hour's edge, so no hour is left split.
            let mut merged = 1;
            let mut at = lo;
            #[cfg(test)]
            let mut raw_held = 0;
            let mut probe = wide.then(|| Probe::new(lo, hi));
            while at < hi {
                let to = at.saturating_add(SEED_SPAN).min(hi);
                let found = probe.as_mut().and_then(|p| p.next_before(to, rd));
                let to = found.as_ref().map_or(to, |n| n.start);
                if to > at {
                    let s = rd.read(at, to);
                    if at == lo {
                        before = s.before;
                    }
                    let first = units.is_empty();
                    let mut chunk = minutes(at, to, &s.within);
                    #[cfg(test)]
                    {
                        let held = raw_held + units::raw_readings(&chunk) + s.within.len();
                        self.seed_peak = self.seed_peak.max(held);
                        self.unit_peak = self.unit_peak.max(units.len() + chunk.len());
                    }
                    // the rider bounds the fold's own peak, not only each answer: a wide fold keeps only its edge
                    // minutes raw (Q-8240).
                    if wide {
                        for (i, u) in chunk.iter_mut().enumerate() {
                            if !(first && i == 0) && u.end != hi {
                                u.node(&self.np);
                                u.raw = None;
                            }
                        }
                    }
                    #[cfg(test)]
                    {
                        raw_held += units::raw_readings(&chunk);
                    }
                    units.extend(chunk);
                    at = to;
                }
                if let Some(n) = found {
                    at = n.end;
                    units.push(Unit::of_node(n));
                }
                if wide && at < hi && units.len() >= merged + SEED_UNITS {
                    let mut tail = units.split_off(merged);
                    units::coalesce(&self.np, self.coalesce, &mut tail);
                    units.append(&mut tail);
                    let hour = units.iter().rposition(|u| u.end - u.start == HOUR);
                    merged = hour.map_or(merged, |i| i + 1);
                }
            }
            self.units = units;
            self.ahead = rd.read(hi, Nanos::MAX).within;
            self.before = before;
            self.before_dirty = false;
            self.seeded = true;
        }
        self.reopen_head(lo, rd);
        if self.before_dirty {
            self.before = rd.read(lo, lo).before;
            self.before_dirty = false;
        }
        if self.middle.is_none() {
            self.settle_middle(rd);
        }
        self.evaluate(start, now)
    }

    /// Reads and folds the units between the first and the last, coalesces them on a wide fold, and merges them.
    fn settle_middle(&mut self, rd: &mut Reader<'_>) {
        let last = self.units.len() - 1;
        if last < 2 {
            return;
        }
        let narrow = self.narrow();
        for u in &mut self.units[1..last] {
            if u.dirty() && !narrow && u.end - u.start > MINUTE {
                u.node = rd.node(u.start, u.end);
            }
            if u.dirty() {
                u.raw = Some(rd.read(u.start, u.end).within);
            }
            u.node(&self.np);
            if !narrow {
                u.raw = None;
            }
        }
        if !narrow {
            let mut middle: Vec<Unit> = self.units.drain(1..last).collect();
            units::coalesce(&self.np, self.coalesce, &mut middle);
            self.units.splice(1..1, middle);
            // `bytes()` counts units, not the room a seed from readings grew.
            if self.units.capacity() > 2 * self.units.len() {
                self.units.shrink_to_fit();
            }
        }
        let last = self.units.len() - 1;
        let middle = &self.units[1..last];
        self.middle = Some(kt::merge_all(
            &self.np,
            middle[0].start,
            middle.iter().filter_map(|u| u.node.as_ref()),
        ));
    }

    /// Moves the held span to `[lo, hi)`: units left behind give `before`, minutes entered take their readings from
    /// `ahead`.
    fn advance(&mut self, lo: Nanos, hi: Nanos) {
        let gone = self.units.partition_point(|u| u.end <= lo);
        for u in self.units.drain(..gone) {
            match u.last() {
                Ok(Some(r)) => {
                    self.before = Some(r.clone());
                    self.before_dirty = false;
                }
                Ok(None) => {}
                Err(()) => self.before_dirty = true,
            }
        }
        let below = self.ahead.partition_point(|(t, _)| *t < lo);
        if let Some(r) = self.ahead[..below].last() {
            self.before = Some(r.clone());
            self.before_dirty = false;
        }
        let from = self.units.last().map_or(lo, |u| u.end);
        if gone > 0 || from < hi {
            self.middle = None;
        }
        let k = self.ahead.partition_point(|(t, _)| *t < hi);
        let entered: Vec<Reading> = self.ahead.drain(..k).skip(below).collect();
        self.units.extend(minutes(from, hi, &entered));
    }

    /// The minute holding the start is raw: a node there, coalesced or dirty, is read again from `lo`, which also
    /// refreshes `before`.
    fn reopen_head(&mut self, lo: Nanos, rd: &mut Reader<'_>) {
        let head = &self.units[0];
        if head.raw.is_some() {
            return;
        }
        let end = head.end;
        let s = rd.read(lo, end);
        self.before = s.before;
        self.before_dirty = false;
        self.units.splice(0..1, minutes(lo, end, &s.within));
        self.middle = None;
    }

    fn evaluate(&self, start: Nanos, now: Nanos) -> kt::Node {
        let Fold {
            np, units, before, ..
        } = self;
        let head_raw = units[0].raw.as_deref().expect("the head is raw");
        let prior = fold::before(head_raw, start).or(before.as_ref()).cloned();
        let last = units.len() - 1;
        let core = if last == 0 {
            kt::fold(np, start, now, fold::within(head_raw, start, now))
        } else {
            let head_end = units[0].end;
            let head = kt::fold(np, start, head_end, fold::within(head_raw, start, head_end));
            let tail = &units[last];
            let tail_raw = tail.raw.as_deref().expect("the tail is raw");
            let tail = kt::fold(np, tail.start, now, fold::within(tail_raw, tail.start, now));
            let body = match &self.middle {
                Some(m) => kt::merge(np, &head, m),
                None => head,
            };
            kt::merge(np, &body, &tail)
        };
        let mut n = kt::with_stretches(np, core, prior.as_ref(), now);
        n.end = now;
        n
    }

    /// About the bytes held (reading vectors by length), for the deliverer's budget.
    pub(crate) fn bytes(&self) -> usize {
        std::mem::size_of::<Fold>()
            + self.units.iter().map(Unit::bytes).sum::<usize>()
            + self.middle.as_ref().map_or(0, node_bytes)
            + self.ahead.iter().map(reading_bytes).sum::<usize>()
            + self.before.as_ref().map_or(0, reading_bytes)
    }

    #[cfg(test)]
    pub(crate) fn spans(&self) -> Vec<(Nanos, Nanos)> {
        self.units.iter().map(|u| (u.start, u.end)).collect()
    }

    /// Most raw readings a seed held at once.
    #[cfg(test)]
    pub(crate) fn seed_peak(&self) -> usize {
        self.seed_peak
    }

    /// Most units a seed held at once.
    #[cfg(test)]
    pub(crate) fn unit_peak(&self) -> usize {
        self.unit_peak
    }

    /// Units held, raw or as nodes.
    pub(crate) fn units_held(&self) -> usize {
        self.units.len()
    }
}

struct Reader<'a> {
    src: &'a mut dyn Source,
    series: u32,
    kind: kt::Kind,
    calls: u32,
    nodes: u32,
    complete: bool,
}

impl Reader<'_> {
    fn read(&mut self, from: Nanos, to: Nanos) -> Sourced {
        self.calls += 1;
        let s = self.src.readings(self.series, from, to);
        self.complete &= s.complete;
        s
    }
    /// The source's node, unless it is of another span or kind: such an answer is no answer.
    fn node(&mut self, from: Nanos, to: Nanos) -> Option<kt::Node> {
        let n = self
            .src
            .node(self.series, from, to)
            .filter(|n| (n.start, n.end, n.body.kind()) == (from, to, self.kind))?;
        self.nodes += 1;
        Some(n)
    }
}

/// A wide seed's walk over the aligned units it may take as nodes: each hour, then its quarters, asked for once. The
/// minutes holding the window's edges stay raw, so no unit reaches into them.
struct Probe {
    at: Nanos,
    limit: Nanos,
}

impl Probe {
    fn new(lo: Nanos, hi: Nanos) -> Probe {
        let from = lo.saturating_add(MINUTE);
        let to_edge = (QUARTER - from.rem_euclid(QUARTER)) % QUARTER;
        Probe {
            at: from.saturating_add(to_edge),
            limit: hi - MINUTE,
        }
    }

    /// The first node answered for a unit starting before `to`.
    fn next_before(&mut self, to: Nanos, rd: &mut Reader<'_>) -> Option<kt::Node> {
        while self.at < to {
            let from = self.at;
            for len in [HOUR, QUARTER] {
                let end = from.saturating_add(len);
                if from.rem_euclid(len) == 0
                    && end <= self.limit
                    && let Some(n) = rd.node(from, end)
                {
                    self.at = end;
                    return Some(n);
                }
            }
            self.at = from.saturating_add(QUARTER);
        }
        None
    }
}
