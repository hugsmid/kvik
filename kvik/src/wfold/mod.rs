//! The window fold (roadmap 5.4): one per (series, width), the §6 window
//! `[now − width, now)` exact at every evaluation. Whole UTC minutes inside the window are cached as nodes, merged
//! into quarters and hours on a wide fold; the minutes holding the edges stay raw, as does every minute of a narrow
//! fold. Readings it does not hold come from a [`Source`]. Parameters are fixed at creation: a registry change of the
//! series drops the fold.

mod middle;
#[cfg(test)]
pub(crate) mod present;
mod units;

#[cfg(test)]
mod measure;
#[cfg(test)]
mod node_tests;
#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::collections::VecDeque;

use crate::fold::{self, Reading};
use kvik_model::registry::Timing;
use kvik_model::summary::Params;
use kvik_model::types::{HOUR, MINUTE, Nanos, QUARTER};
use kvik_tree as kt;
use middle::{Middle, Parts};
#[cfg(test)]
use present::SEED_UNITS;
use units::{Coalesce, Unit, edit, minute_floor, minutes, reading_bytes};

/// Widest narrow fold: the recent window's span.
pub(crate) const RAW_WIDTH: Nanos = 15 * MINUTE;

/// Widest range a seed asks its source for at once, so that a wide window is not read into one answer (Q-8240);
/// an interval series is asked for an interval length where that is longer.
pub(crate) const SEED_SPAN: Nanos = 60 * MINUTE;

/// Most window time a bounded fold reads as readings in one evaluation, over the units its source answers no node for;
/// the minutes and part quarters at the window's edges are not counted (Q-12926).
pub(crate) const SEED_READ_MAX: Nanos = 24 * HOUR;

/// Readings behind an interval series' window that its fold keeps before it drops them together.
const GONE: usize = 64;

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
/// and the units taken as nodes. `deferred`: a bounded fold would have read more than [`SEED_READ_MAX`], so it read
/// nothing; `node` is then empty and `complete` false, and the next evaluation tries again (Q-12926).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Evaluated {
    pub node: kt::Node,
    pub complete: bool,
    pub reopened: u32,
    /// For the tests: no statistic counts it.
    pub nodes: u32,
    pub deferred: bool,
}

/// A fold of one series over one width.
#[derive(Clone, Debug)]
pub(crate) struct Fold {
    series: u32,
    params: Params,
    np: kt::Params,
    width: Nanos,
    coalesce: Coalesce,
    bounded: bool,
    seeded: bool,
    /// An answer behind the held state was incomplete: the next evaluation seeds again.
    partial: bool,
    /// Contiguous, from the minute holding the last start through the minute holding the last `now`; empty for an
    /// interval series.
    units: VecDeque<Unit>,
    /// The merge of the units between the first and the last; for an interval series, of its readings wholly inside.
    middle: Middle,
    /// Hours of the middle were split into quarters, which are hours again once every unit is clean.
    split: bool,
    /// Readings at or after the units' end; for an interval series every reading from the last start's reach.
    ahead: Vec<Reading>,
    /// The last reading before the first unit, unless `before_dirty`.
    before: Option<Reading>,
    before_dirty: bool,
    last_now: Nanos,
    #[cfg(test)]
    seed_peak: SeedPeak,
    /// The fold as it was before Q-13449, in place of this one: the oracle of the gates' tests.
    #[cfg(test)]
    present: Option<Box<present::Fold>>,
}

/// The most a seed held at once: raw readings, and units with the nodes gathered for it.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct SeedPeak {
    pub readings: usize,
    pub units: usize,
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
            bounded: false,
            seeded: false,
            partial: false,
            units: VecDeque::new(),
            middle: Middle::default(),
            split: false,
            ahead: Vec::new(),
            before: None,
            before_dirty: false,
            last_now: Nanos::MIN,
            #[cfg(test)]
            seed_peak: SeedPeak::default(),
            #[cfg(test)]
            present: present::on().then(|| Box::new(present::Fold::new(series, params, width))),
        }
    }

    /// Bounds the readings of one evaluation by [`SEED_READ_MAX`]: one that needs more is deferred.
    pub(crate) fn bounded(mut self) -> Self {
        self.bounded = true;
        self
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
        #[cfg(test)]
        if let Some(p) = &mut self.present {
            return p.touched(t, r);
        }
        if !self.seeded {
            return;
        }
        let (lo, hi) = match (self.units.front(), self.units.back()) {
            (Some(a), Some(b)) => (a.start, b.end),
            _ => (Nanos::MIN, Nanos::MIN),
        };
        if self.interval() || t >= hi {
            edit(&mut self.ahead, t, r);
            self.middle.touched(t, t.saturating_add(1));
        } else if t >= lo {
            let i = self.units.partition_point(|u| u.end <= t);
            let u = &mut self.units[i];
            u.edit(t, r);
            self.middle.touched(u.start, u.end);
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
        self.units = VecDeque::new();
        self.middle.clear();
        self.split = false;
        self.ahead = Vec::new();
        self.before = None;
        self.before_dirty = false;
    }

    /// The §6 window `[now − width, now)` with credit limit `now`. `now` never decreases between calls.
    pub(crate) fn node(&mut self, now: Nanos, src: &mut dyn Source) -> Evaluated {
        #[cfg(test)]
        if let Some(p) = &mut self.present {
            return p.node(now, src);
        }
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
            Some(self.interval_node(start, now, &mut reader))
        } else {
            self.minute_node(start, now, &mut reader)
        };
        // A deferral read nothing, so it leaves nothing held in doubt.
        self.partial = !reader.complete;
        let deferred = node.is_none();
        Evaluated {
            node: node.unwrap_or_else(|| kt::Node::empty(self.np.kind, start, now)),
            complete: reader.complete && !deferred,
            reopened: reader.calls,
            nodes: reader.nodes,
            deferred,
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
        let gone = self.ahead.partition_point(|(t, _)| *t < reach);
        // Left in place until they are many, so that a wide window does not move every reading at each step.
        if gone >= GONE || gone * 2 >= self.ahead.len() {
            self.ahead.drain(..gone);
        }
        self.credit(start, now)
    }

    /// [`fold::interval_window`] of `[start, now)` at `now`: the readings an edge cuts credited one by one, as there,
    /// the others from their merge.
    fn credit(&mut self, start: Nanos, now: Nanos) -> kt::Node {
        let Fold {
            params,
            np,
            ahead,
            middle,
            ..
        } = self;
        let length = np.interval.expect("an interval series");
        let head = fold::within(ahead, fold::reach(params, start), start);
        let inside = fold::within(ahead, start, now);
        let (whole, tail) =
            inside.split_at(inside.partition_point(|(t, _)| t.saturating_add(length) <= now));
        middle.pass(start);
        let parts = Whole {
            np,
            readings: whole,
        };
        if !middle.follow(np, &parts) {
            middle.rebuild(np, &parts);
        }
        let observed = params.timing == Timing::Observed;
        let ready = |r: &&Reading| !observed || params.ready_at(r.0) <= now;
        let mut n = kt::Node::empty(np.kind, start, start);
        kt::credit_intervals(np, &mut n, head.iter().filter(ready), start, now);
        let mut n = middle.after(np, n);
        kt::credit_intervals(np, &mut n, tail.iter().filter(ready), start, now);
        n.start = start;
        n.end = now;
        n
    }

    /// `None`: deferred, before any reading was asked for.
    fn minute_node(&mut self, start: Nanos, now: Nanos, rd: &mut Reader<'_>) -> Option<kt::Node> {
        let lo = minute_floor(start);
        let hi = minute_floor(now).saturating_add(MINUTE);
        // Advancing over a long gap would enter a unit for each minute of it.
        let left = |u: &Unit| hi.saturating_sub(u.end) > SEED_READ_MAX;
        if self.bounded && self.units.back().is_some_and(left) {
            self.reset();
        }
        let seeding = !self.seeded;
        if seeding {
            if !self.seed(lo, hi, rd) {
                return None;
            }
        } else {
            self.advance(lo, hi);
            if !self.ask_middle(rd) {
                // The minutes entered while it waits are not kept raw.
                self.fold_middle();
                return None;
            }
        }
        let reopened = self.reopen_head(lo, rd);
        if self.before_dirty {
            self.before = rd.read(lo, lo).before;
            self.before_dirty = false;
        }
        self.settle(reopened, rd);
        if seeding {
            // Room for the minutes a seed held before they were merged.
            self.units.shrink_to_fit();
        }
        Some(self.evaluate(start, now))
    }

    /// Reads `[lo, hi)` and what lies ahead: a wide fold's hours each into its node, the minutes short of one raw.
    /// False when a bounded fold would have to read more than [`SEED_READ_MAX`]: it has read nothing.
    fn seed(&mut self, lo: Nanos, hi: Nanos, rd: &mut Reader<'_>) -> bool {
        let wide = !self.narrow();
        let mut units: VecDeque<Unit> = VecDeque::new();
        let mut probe = wide.then(|| Probe::new(lo, hi));
        if self.bounded
            && let Some(p) = &mut probe
            && !p.gather(rd)
        {
            return false;
        }
        let mut at = lo;
        while at < hi {
            // Up to an hour's edge, so that every later range is one hour or the tail short of it.
            let edge = at.saturating_sub(at.rem_euclid(HOUR)).saturating_add(HOUR);
            let end = if wide { edge.min(hi) } else { hi };
            // One unit whatever it comes from, so that a source with few nodes leaves no more of them.
            let mut hour = (wide && at != lo && end - at == HOUR && end != hi).then(Vec::new);
            while at < end {
                let found = probe.as_mut().and_then(|p| p.next_before(end, rd));
                let to = found.as_ref().map_or(end, |n| n.start);
                if to > at {
                    let s = rd.read(at, to);
                    if at == lo {
                        self.before = s.before;
                    }
                    #[cfg(test)]
                    {
                        let held = units::raw_readings(&units) + s.within.len();
                        self.seed_peak.readings = self.seed_peak.readings.max(held);
                    }
                    match &mut hour {
                        Some(h) => h.push(kt::fold(&self.np, at, to, &s.within)),
                        None => units.extend(minutes(at, to, &s.within)),
                    }
                    at = to;
                }
                if let Some(n) = found {
                    at = n.end;
                    match &mut hour {
                        Some(h) => h.push(n),
                        None => units.push_back(Unit::of_node(n)),
                    }
                }
            }
            if let Some(h) = hour {
                let n = kt::merge_all(&self.np, end - HOUR, h.iter());
                units.push_back(Unit::of_node(n));
            }
            #[cfg(test)]
            {
                let gathered = probe.as_ref().map_or(0, |p| p.gathered.len());
                self.seed_peak.units = self.seed_peak.units.max(units.len() + gathered);
            }
        }
        self.units = units;
        self.middle.clear();
        self.split = false;
        self.ahead = rd.read(hi, Nanos::MAX).within;
        self.before_dirty = false;
        self.seeded = true;
        true
    }

    /// Asks for the nodes of the dirty units between the first and the last; false when a bounded fold would still
    /// have to read more than [`SEED_READ_MAX`]. The nodes answered are kept either way. An hour declined is split
    /// where some of its quarters are answered, as a seed would take it; past the bound none is, so a fold deferred
    /// again and again does not grow.
    fn ask_middle(&mut self, rd: &mut Reader<'_>) -> bool {
        let last = self.units.len() - 1;
        if last < 2 || self.narrow() {
            return true;
        }
        // What the merge covers holds no dirty unit.
        self.middle.pass(self.units[1].start);
        let (from, to) = self.middle.span().unwrap_or((Nanos::MAX, Nanos::MIN));
        let lead = self.units.partition_point(|u| u.start < from).min(last);
        let next = self.units.partition_point(|u| u.end <= to).max(lead).max(1);
        let within = |unread: Nanos| unread <= SEED_READ_MAX;
        let mut unread: Nanos = 0;
        let mut split = VecDeque::new();
        for i in (1..lead).chain(next..last) {
            let u = &mut self.units[i];
            if u.dirty() && u.end - u.start > MINUTE {
                u.node = rd.node(u.start, u.end);
            }
            if !u.dirty() {
                continue;
            }
            let mut open = u.end - u.start;
            if open == HOUR && within(unread) {
                let quarters = [0, 1, 2, 3].map(|k| {
                    let start = u.start + k * QUARTER;
                    Unit::asked(start, start + QUARTER, rd.node(start, start + QUARTER))
                });
                let left = quarters.iter().filter(|q| q.dirty()).count();
                if left < quarters.len() {
                    open = QUARTER * left as Nanos;
                    split.push_back((i, quarters));
                }
            }
            unread = unread.saturating_add(open);
        }
        if !split.is_empty() {
            self.split = true;
            let units = std::mem::take(&mut self.units);
            self.units.reserve(units.len() + 3 * split.len());
            for (i, u) in units.into_iter().enumerate() {
                match split.pop_front_if(|(k, _)| *k == i) {
                    Some((_, quarters)) => self.units.extend(quarters),
                    None => self.units.push_back(u),
                }
            }
        }
        !self.bounded || within(unread)
    }

    /// Of a deferred fold: folds the clean units between the first and the last, drops their readings and coalesces
    /// them.
    fn fold_middle(&mut self) {
        let last = self.units.len() - 1;
        for u in self.units.range_mut(1..last).filter(|u| !u.dirty()) {
            u.node(&self.np);
            u.raw = None;
        }
        units::coalesce_ends(&self.np, self.coalesce, &mut self.units);
        // Coalescing may merge a unit in the merge with one not.
        self.middle.clear();
    }

    /// Folds the units that entered the middle or were touched there, and brings its merge up to them.
    fn settle(&mut self, reopened: bool, rd: &mut Reader<'_>) {
        let last = self.units.len() - 1;
        if last < 2 {
            self.middle.clear();
            return;
        }
        self.middle.pass(self.units[1].start);
        let (from, to) = self.middle.span().unwrap_or((Nanos::MAX, Nanos::MIN));
        if !reopened && from == self.units[1].start && to == self.units[last].start {
            return;
        }
        let narrow = self.narrow();
        let lead = self.units.partition_point(|u| u.start < from).min(last);
        let next = self.units.partition_point(|u| u.end <= to).max(lead);
        for i in (1..lead).chain(next.max(1)..last) {
            let u = &mut self.units[i];
            if u.dirty() {
                u.raw = Some(rd.read(u.start, u.end).within);
            }
            u.node(&self.np);
            if !narrow {
                u.raw = None;
            }
        }
        // Before coalescing, which could merge a unit already in the merge with one not.
        let followed = self.middle.follow(&self.np, &Mid(&self.units));
        if std::mem::take(&mut self.split) {
            units::join_quarters(&self.np, &mut self.units);
        }
        if !narrow {
            units::coalesce_ends(&self.np, self.coalesce, &mut self.units);
        }
        if !followed {
            self.middle.rebuild(&self.np, &Mid(&self.units));
        }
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
        let from = self.units.back().map_or(lo, |u| u.end);
        let k = self.ahead.partition_point(|(t, _)| *t < hi);
        let entered: Vec<Reading> = self.ahead.drain(..k).skip(below).collect();
        self.units.extend(minutes(from, hi, &entered));
    }

    /// The minute holding the start is raw: a node there, coalesced or dirty, is read again from `lo`, which also
    /// refreshes `before`; whether it was.
    fn reopen_head(&mut self, lo: Nanos, rd: &mut Reader<'_>) -> bool {
        let head = &self.units[0];
        if head.raw.is_some() {
            return false;
        }
        let end = head.end;
        let s = rd.read(lo, end);
        self.before = s.before;
        self.before_dirty = false;
        self.units.pop_front();
        for mut u in minutes(lo, end, &s.within).into_iter().rev() {
            // The merge may hold these minutes from before they were coalesced, so nothing after this folds them.
            if u.start != lo {
                u.node(&self.np);
                u.raw = None;
            }
            self.units.push_front(u);
        }
        true
    }

    fn evaluate(&self, start: Nanos, now: Nanos) -> kt::Node {
        let Fold {
            np,
            units,
            middle,
            before,
            ..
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
            kt::merge(np, &middle.after(np, head), &tail)
        };
        let mut n = kt::with_stretches(np, core, prior.as_ref(), now);
        n.end = now;
        n
    }

    /// About the bytes held (reading vectors by length), for the deliverer's budget.
    pub(crate) fn bytes(&self) -> usize {
        #[cfg(test)]
        if let Some(p) = &self.present {
            return p.bytes();
        }
        std::mem::size_of::<Fold>()
            + self.units.iter().map(Unit::bytes).sum::<usize>()
            + self.middle.bytes()
            + self.ahead.iter().map(reading_bytes).sum::<usize>()
            + self.before.as_ref().map_or(0, reading_bytes)
    }

    #[cfg(test)]
    pub(crate) fn spans(&self) -> Vec<(Nanos, Nanos)> {
        self.units.iter().map(|u| (u.start, u.end)).collect()
    }

    #[cfg(test)]
    pub(crate) fn seed_peak(&self) -> SeedPeak {
        self.seed_peak
    }

    /// Units held, raw or as nodes.
    pub(crate) fn units_held(&self) -> usize {
        #[cfg(test)]
        if let Some(p) = &self.present {
            return p.units_held();
        }
        self.units.len()
    }
}

/// The units between the first and the last, all folded.
struct Mid<'a>(&'a VecDeque<Unit>);

impl Parts for Mid<'_> {
    fn len(&self) -> usize {
        self.0.len() - 2
    }

    fn span(&self, i: usize) -> (Nanos, Nanos) {
        let u = &self.0[i + 1];
        (u.start, u.end)
    }

    fn node(&self, i: usize) -> Cow<'_, kt::Node> {
        Cow::Borrowed(self.0[i + 1].node.as_ref().expect("folded above"))
    }

    fn young(&self) -> usize {
        // From the last hour on, or all when there is none.
        let last = self.0.len() - 1;
        match units::after_hours(self.0, 1, last) {
            after if units::is_hour(&self.0[after - 1]) => after - 2,
            _ => self.len(),
        }
    }
}

/// Readings of an interval series wholly inside the window, each a unit at its `t`.
struct Whole<'a> {
    np: &'a kt::Params,
    readings: &'a [Reading],
}

impl Parts for Whole<'_> {
    fn len(&self) -> usize {
        self.readings.len()
    }

    fn span(&self, i: usize) -> (Nanos, Nanos) {
        let t = self.readings[i].0;
        (t, t.saturating_add(1))
    }

    fn node(&self, i: usize) -> Cow<'_, kt::Node> {
        let (start, end) = self.span(i);
        let mut n = kt::Node::empty(self.np.kind, start, end);
        let r = &self.readings[i..=i];
        kt::credit_intervals(self.np, &mut n, r, start, Nanos::MAX);
        Cow::Owned(n)
    }

    fn young(&self) -> usize {
        self.readings.len() - self.readings.len().min(middle::FRONT) / 4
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
    /// Nodes a bounded seed was answered before it reads, in order.
    gathered: VecDeque<kt::Node>,
}

impl Probe {
    fn new(lo: Nanos, hi: Nanos) -> Probe {
        let from = lo.saturating_add(MINUTE);
        let to_edge = (QUARTER - from.rem_euclid(QUARTER)) % QUARTER;
        Probe {
            at: from.saturating_add(to_edge),
            limit: hi - MINUTE,
            gathered: VecDeque::new(),
        }
    }

    /// Asks for the unit at the walk's place and moves past it, or past one quarter when it is not answered.
    fn ask(&mut self, rd: &mut Reader<'_>) -> Option<kt::Node> {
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
        None
    }

    /// Walks the whole window; false as soon as more than [`SEED_READ_MAX`] of its aligned quarters went unanswered.
    fn gather(&mut self, rd: &mut Reader<'_>) -> bool {
        let mut unread: Nanos = 0;
        while self.at.saturating_add(QUARTER) <= self.limit {
            match self.ask(rd) {
                Some(n) => self.gathered.push_back(n),
                None => unread += QUARTER,
            }
            if unread > SEED_READ_MAX {
                return false;
            }
        }
        self.at = Nanos::MAX;
        true
    }

    /// The first node answered for a unit starting before `to`.
    fn next_before(&mut self, to: Nanos, rd: &mut Reader<'_>) -> Option<kt::Node> {
        if self.gathered.front().is_some_and(|n| n.start < to) {
            return self.gathered.pop_front();
        }
        while self.at < to {
            if let Some(n) = self.ask(rd) {
                return Some(n);
            }
        }
        None
    }
}
