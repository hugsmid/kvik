//! The part merge read and written by block (design tree-memory section 6 Merge): per `(series, level)` an
//! [`Overlay`] over the inputs gives the winners in key order, kept or dropped as [`merge`](super::merge) keeps them
//! and sent to the output of their period; roll-ups are folded from their children's stream as it passes. Publishes
//! what `merge` publishes on the same inputs (M5) while holding one block per input, the open runs and one series'
//! roll-ups (M2). Resumable after any winner: the position is `(series, level, start)`.

use std::collections::BTreeMap;

use kvik_log::writer::Position;

use super::merge::MergeError;
use super::{
    Overlay, OverlayError, Plan, QUARTER, SetError, cover_levels, covered, interleaved,
    period_overlaps, rollups, width,
};
use crate::fold::merge as merge_nodes;
use crate::level::Level;
use crate::node::{Node, Params};
use crate::part::{ENTRY_WEIGHT, Entry, PartFile};
use crate::read::PartError;
use crate::root::Root;

/// The output an entry goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct At {
    /// Its index in `plan.periods`.
    pub period: usize,
    /// Its place among the outputs, which take `file_id`s in period order.
    pub ordinal: usize,
    /// How many outputs the merge writes: one for a single period, else the periods that keep an entry.
    pub outputs: usize,
}

/// Where a streamed merge's kept entries go.
pub trait MergeOut {
    /// What the output fails with.
    type Error;
    /// Adds `e` of `(series, level)` to the output `at`; per output, keys ascend.
    fn push(&mut self, at: At, series: u64, level: u8, e: &Entry) -> Result<(), Self::Error>;
    /// Heap the outputs hold now.
    fn held(&self) -> usize;
}

/// Why a streamed merge stopped.
#[derive(Debug)]
pub enum MergeStop<E> {
    /// What [`merge`](super::merge) refuses.
    Merge(MergeError),
    /// An input's block would not read or check.
    Part {
        /// The input.
        file_id: u64,
        /// What failed.
        source: PartError,
    },
    /// The output failed.
    Out(E),
}

impl<E> From<MergeError> for MergeStop<E> {
    fn from(e: MergeError) -> Self {
        MergeStop::Merge(e)
    }
}

impl<E> From<OverlayError> for MergeStop<E> {
    fn from(e: OverlayError) -> Self {
        match e {
            OverlayError::Part { file_id, source } => MergeStop::Part { file_id, source },
            OverlayError::Set(e) => MergeStop::Merge(e.into()),
        }
    }
}

/// Whether a merge under `levels` can be streamed: every roll-up level's id above its child's, so that a series'
/// roll-ups are folded before their run is written (format T.11 orders runs by level id).
pub fn streams(levels: &[Level]) -> bool {
    rollups(levels).iter().all(|(p, c)| p.id > c.id)
}

/// A roll-up span being folded from its children, as `merge`'s `rolled` folds them.
#[derive(Debug)]
struct Acc {
    x: i64,
    as_of: Position,
    stale: bool,
    kind_bad: bool,
    node: Node,
}

/// A merge in progress over its inputs read by block.
#[derive(Debug)]
pub struct MergeStream {
    plan: Plan,
    /// The root at the plan with only the inputs live: floors and `covered` as the merge saw them.
    view: Root,
    complete: bool,
    hi: u64,
    through: Position,
    series: Vec<u64>,
    at: usize,
    level: usize,
    after: Option<i64>,
    /// The first pass of a plan of several periods, which only finds the periods that keep an entry.
    dry: bool,
    kept: Vec<bool>,
    params: Option<Option<Params>>,
    acc: BTreeMap<u8, Acc>,
    made: BTreeMap<u8, Vec<Entry>>,
    high: usize,
}

impl MergeStream {
    /// Checks `plan` against `root` as [`merge`](super::merge) does and opens the merge; `files` holds the inputs.
    pub fn new<E>(root: &Root, files: &[&PartFile], plan: Plan) -> Result<Self, MergeStop<E>> {
        if plan.inputs.is_empty()
            || plan.periods.iter().any(|p| p.1 == 0)
            || plan
                .periods
                .windows(2)
                .any(|w| w[0].0.saturating_add(w[0].1 as i64) > w[1].0)
        {
            return Err(MergeError::Plan.into());
        }
        let mut hi = 0;
        let mut through = Position::default();
        let mut series: Vec<u64> = Vec::new();
        for (i, id) in plan.inputs.iter().enumerate() {
            if plan.inputs[..i].contains(id) || !root.parts.iter().any(|r| r.file_id == *id) {
                return Err(MergeError::NotLive(*id).into());
            }
            let f = files
                .iter()
                .find(|f| f.header().file_id == *id)
                .ok_or(MergeError::Set(SetError::Missing(*id)))?;
            let runs = f.runs().map_err(|source| MergeStop::Part {
                file_id: *id,
                source,
            })?;
            for &(s, level) in &runs {
                if width(f.levels(), level) != width(&root.levels, level) {
                    return Err(MergeError::Levels(*id).into());
                }
                series.push(s);
            }
            hi = hi.max(f.seq());
            through = through.max(f.through());
        }
        if let Some(id) = interleaved(root, &plan.inputs, &plan.periods) {
            return Err(MergeError::Interleaved(id).into());
        }
        let complete = !root.parts.iter().any(|r| {
            !plan.inputs.contains(&r.file_id)
                && plan.periods.iter().any(|&(s, l)| period_overlaps(r, s, l))
        });
        if plan.rollups && !complete {
            return Err(MergeError::Incomplete.into());
        }
        debug_assert!(streams(&root.levels), "the caller merges whole otherwise");
        series.sort_unstable();
        series.dedup();
        let mut view = root.clone();
        view.parts.retain(|r| plan.inputs.contains(&r.file_id));
        let periods = plan.periods.len();
        Ok(MergeStream {
            plan,
            view,
            complete,
            hi,
            through,
            series,
            at: 0,
            level: 0,
            after: None,
            dry: periods > 1,
            kept: vec![false; periods],
            params: None,
            acc: BTreeMap::new(),
            made: BTreeMap::new(),
            high: 0,
        })
    }

    /// The plan merged.
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// The outputs' `seq`: the inputs' highest.
    pub fn seq(&self) -> u64 {
        self.hi
    }

    /// The outputs' `through`: the inputs' highest.
    pub fn through(&self) -> Position {
        self.through
    }

    /// Whether no live part outside the inputs overlaps the periods (empty markers are then dropped).
    pub fn complete(&self) -> bool {
        self.complete
    }

    /// The high-water mark of the blocks held, the outputs' runs and the series' roll-ups (M2).
    pub fn high_water(&self) -> usize {
        self.high
    }

    /// Merges up to `budget` more winners into `out`; true once every input is merged. `files` holds the inputs.
    pub fn step<O, F>(
        &mut self,
        files: &[&PartFile],
        params: &F,
        out: &mut O,
        mut budget: usize,
    ) -> Result<bool, MergeStop<O::Error>>
    where
        O: MergeOut,
        F: Fn(u64) -> Option<Params>,
    {
        loop {
            if budget == 0 {
                return Ok(false);
            }
            let Some(&series) = self.series.get(self.at) else {
                if !self.dry {
                    return Ok(true);
                }
                self.dry = false;
                self.at = 0;
                continue;
            };
            let Some(level) = self.view.levels.get(self.level).copied() else {
                self.at += 1;
                self.level = 0;
                self.params = None;
                self.acc.clear();
                self.made.clear();
                continue;
            };
            let p = *self.params.get_or_insert_with(|| params(series));
            if self.level_unit(files, series, level, p, out, &mut budget)? {
                self.end_level(series, level, p, out)?;
                self.level += 1;
                self.after = None;
            }
        }
    }

    fn at(&self, period: usize) -> At {
        let kept = |k: &[bool]| k.iter().filter(|&&k| k).count();
        At {
            period,
            ordinal: kept(&self.kept[..period]),
            outputs: match self.kept.len() {
                1 => 1,
                _ => kept(&self.kept),
            },
        }
    }

    fn period_of(&self, start: i64, w: i64) -> Option<usize> {
        self.plan
            .periods
            .iter()
            .position(|&(s, l)| s <= start && start.saturating_add(w) <= s.saturating_add(l as i64))
    }

    fn parent_of(&self, child: u8) -> Option<Level> {
        rollups(&self.view.levels)
            .into_iter()
            .find(|(_, c)| c.id == child)
            .map(|(p, _)| p)
    }

    fn rolls(&self, level: u8) -> bool {
        self.plan.rollups
            && rollups(&self.view.levels)
                .iter()
                .any(|(p, _)| p.id == level)
    }

    /// Streams the winners of `(series, level)` past `after`; true once its stream has ended.
    fn level_unit<O: MergeOut>(
        &mut self,
        files: &[&PartFile],
        series: u64,
        level: Level,
        p: Option<Params>,
        out: &mut O,
        budget: &mut usize,
    ) -> Result<bool, MergeStop<O::Error>> {
        let from = self.after.map_or(i64::MIN, |a| a.saturating_add(1));
        let view = self.view.clone();
        let mut o = Overlay::new(&view, files, series, level.id, from, i64::MAX)?;
        let parent = self.rolls(level.id);
        let cover = cover_levels(&self.view.levels)
            .iter()
            .any(|l| l.id == level.id);
        let feeds = self.plan.rollups && !self.dry && p.is_some();
        let up = self.parent_of(level.id).filter(|_| feeds);
        while *budget > 0 {
            let Some(w) = o.next_won()? else {
                return Ok(true);
            };
            if self.after.is_some_and(|a| w.start <= a) {
                continue;
            }
            *budget -= 1;
            self.after = Some(w.start);
            let (start, e) = (w.start, w.entry);
            let minute_dropped =
                level.width < QUARTER && start.saturating_add(level.width) <= self.plan.minute_from;
            let empty_dropped = self.complete && !e.stale && e.node.is_none();
            if minute_dropped || empty_dropped {
                continue;
            }
            if self.plan.rollups && cover && p.is_none() {
                return Err(MergeError::NoParams(series).into());
            }
            let at = self.period_of(start, level.width);
            if parent && at.is_some() {
                continue;
            }
            let Some(at) = at else {
                return Err(MergeError::Outside {
                    series,
                    level: level.id,
                    start,
                }
                .into());
            };
            if self.dry {
                self.kept[at] = true;
                continue;
            }
            out.push(self.at(at), series, level.id, &e)
                .map_err(MergeStop::Out)?;
            if let (Some(up), Some(p)) = (up, p.as_ref()) {
                self.feed(up, p, series, start, &e)?;
            }
            self.note(o.held() + out.held());
        }
        Ok(false)
    }

    /// Ends `level`'s stream: the roll-ups over it are closed, and a roll-up level's own entries written.
    fn end_level<O: MergeOut>(
        &mut self,
        series: u64,
        level: Level,
        p: Option<Params>,
        out: &mut O,
    ) -> Result<(), MergeStop<O::Error>> {
        if self.dry {
            return Ok(());
        }
        if let Some(p) = p.filter(|_| self.plan.rollups) {
            let mut child = level.id;
            while let Some(up) = self.parent_of(child) {
                self.close(up, &p, series)?;
                child = up.id;
            }
        }
        if self.rolls(level.id) {
            for e in self.made.remove(&level.id).unwrap_or_default() {
                let at = self
                    .period_of(e.start, level.width)
                    .expect("a roll-up is made only inside a period");
                out.push(self.at(at), series, level.id, &e)
                    .map_err(MergeStop::Out)?;
            }
            self.note(out.held());
        }
        Ok(())
    }

    /// Folds child `e` at `start` into its span of roll-up level `up`, closing the span before it.
    fn feed<E>(
        &mut self,
        up: Level,
        p: &Params,
        series: u64,
        start: i64,
        e: &Entry,
    ) -> Result<(), MergeStop<E>> {
        let Some(x) = start.checked_sub(start.rem_euclid(up.width)) else {
            return Ok(());
        };
        if self.acc.get(&up.id).is_some_and(|a| a.x != x) {
            self.close(up, p, series)?;
        }
        let a = self.acc.entry(up.id).or_insert_with(|| Acc {
            x,
            as_of: e.as_of,
            stale: false,
            kind_bad: false,
            node: Node::empty(p.kind, x, x),
        });
        a.as_of = a.as_of.max(e.as_of);
        a.stale |= e.stale;
        if a.stale || a.kind_bad {
            return Ok(());
        }
        let Some(n) = e.node.as_ref() else {
            return Ok(());
        };
        if n.body.kind() != p.kind {
            a.kind_bad = true;
            return Ok(());
        }
        if a.node.end < n.start {
            a.node = merge_nodes(p, &a.node, &Node::empty(p.kind, a.node.end, n.start));
        }
        a.node = merge_nodes(p, &a.node, n);
        Ok(())
    }

    /// Ends the open span of `up`: written as `merge`'s `rolled` writes it when inside a period and covered at the
    /// finest cover level, and folded into the level above.
    fn close<E>(&mut self, up: Level, p: &Params, series: u64) -> Result<(), MergeStop<E>> {
        let Some(a) = self.acc.remove(&up.id) else {
            return Ok(());
        };
        let Some(end) = a.x.checked_add(up.width) else {
            return Ok(());
        };
        let base = cover_levels(&self.view.levels).last().map(|l| l.id);
        let made = self.period_of(a.x, up.width).is_some()
            && base.is_some_and(|b| covered(&self.view, b, a.x, end));
        if !made {
            return Ok(());
        }
        let e = if a.stale {
            Entry {
                start: a.x,
                stale: true,
                as_of: a.as_of,
                node: None,
            }
        } else if a.kind_bad {
            return Err(MergeError::Kind(series).into());
        } else {
            let mut node = a.node;
            if node.end < end {
                node = merge_nodes(p, &node, &Node::empty(p.kind, node.end, end));
            }
            Entry {
                start: a.x,
                stale: false,
                as_of: a.as_of,
                node: Some(node),
            }
        };
        if let Some(next) = self.parent_of(up.id) {
            self.feed(next, p, series, a.x, &e)?;
        }
        self.made.entry(up.id).or_default().push(e);
        Ok(())
    }

    fn note(&mut self, held: usize) {
        let rolled = self.made.values().map(Vec::len).sum::<usize>() + self.acc.len();
        self.high = self.high.max(held + rolled * ENTRY_WEIGHT);
    }
}
