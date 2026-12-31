//! The deliverer's source for a window fold with stored nodes behind it (spec §6 Conditions, Q-12756): readings come
//! from the facts taken, nodes from the tree of this process. One cut an evaluation, taken at its first call for a node
//! (Q-12932). It answers a quarter-hour that is covered, unmarked and not stale, and an hour whose four are; anything
//! else is no answer, and the fold decides whether it may read instead (Q-12926).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use kvik_log::writer::Position as LogPos;
use kvik_model::summary::Params;
use kvik_tree as kt;
use kvik_tree::root::Root;
use kvik_tree::set::{DAY, QUARTER, covered, served};
use kvik_tree::write::Identity;

use super::loss::{Latch, Served};
use super::tree::dirty::{Dirty, DirtyIn};
use super::tree::read::{Hashed, Parts, TreeAt, hash_of, losses_fit};
use crate::env::Env;
use crate::fold;
use crate::wfold::{Source, Sourced};

/// The level answers are made of: 15 minutes.
const LEVEL: u8 = 2;
/// Weight of the decoded blocks kept: an evaluation reads each day once and keeps the day itself, so this only saves
/// the blocks that hold two days.
const BLOCKS: usize = 1 << 20;
const PER_DAY: usize = (DAY / QUARTER) as usize;

/// The tree as the deliverer reaches it. The parts it opened stay open from one evaluation to the next.
#[derive(Debug)]
pub(crate) struct TreeSeat {
    dirty: Arc<Dirty>,
    latch: Arc<Latch>,
    hashed: RefCell<Hashed>,
    dir: PathBuf,
    env: Env,
    id: Identity,
    parts: Arc<Mutex<Parts>>,
    /// Calls for a node, and cuts taken.
    #[cfg(test)]
    pub(crate) asked: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    pub(crate) cuts: std::sync::atomic::AtomicU64,
}

impl TreeSeat {
    pub(crate) fn new(
        dirty: Arc<Dirty>,
        latch: Arc<Latch>,
        dir: &Path,
        env: &Env,
        id: Identity,
    ) -> Self {
        TreeSeat {
            dirty,
            latch,
            hashed: RefCell::default(),
            dir: dir.to_path_buf(),
            env: env.clone(),
            id,
            parts: Arc::new(Mutex::new(Parts::new(BLOCKS))),
            #[cfg(test)]
            asked: 0.into(),
            #[cfg(test)]
            cuts: 0.into(),
        }
    }

    /// Whether `root` serves `series` to a reader that has taken every fact through `head`: a root above it holds
    /// facts the reader has yet to take. A new store's root has the least K and covers everything. Its losses are
    /// judged as a reader's are, less one thing: the seat has no list of compacted files, so it refuses over a found
    /// loss they serve (Q-10445) until a discard has answered it, and goes by those the job then found served. The
    /// header and the reset stamp are defence: the root comes from this store's own job.
    fn fits(&self, root: &Root, series: u32, head: LogPos) -> bool {
        let recorded = self.latch.recorded();
        let left_out = self.latch.left_out(&recorded, Served::AsMet);
        root.header.generation == self.id.generation
            && root.header.store_id == self.id.store_id
            && root.reset == self.id.reset
            && root.checkpoint <= head
            && served(root, u64::from(series))
            && losses_fit(
                root,
                |k| hash_of(&self.hashed, &left_out, k),
                |k, floor| self.latch.unanswered_below(&recorded, k, floor),
            )
    }

    /// Differs from an earlier answer once nodes taken before that one may hold facts of a loss found or recorded
    /// since. It differs after a change to the marks of compacted files too, which costs a fold seeded again.
    pub(crate) fn losses(&self) -> u64 {
        self.latch.changes()
    }

    fn cut(&self, series: u32, (from, to): (i64, i64), head: LogPos) -> Option<Cut> {
        #[cfg(test)]
        self.cuts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dirty = self.dirty.dirty_in(series, from, to)?;
        if dirty.whole || !self.fits(&dirty.root, series, head) {
            return None;
        }
        let tree = TreeAt::of(
            dirty.root.clone(),
            self.env.fs.clone(),
            &self.dir,
            self.parts.clone(),
        );
        Some(Cut { tree, dirty })
    }
}

/// The tree and what is dirty over it, for one evaluation.
struct Cut {
    tree: TreeAt,
    dirty: DirtyIn,
}

/// The quarter-hours of one UTC day: a node where one is answered.
struct DayOf {
    start: i64,
    quarters: Vec<Option<kt::Node>>,
}

/// See the module documentation; made for one evaluation.
pub(crate) struct TreeSource<'a, S> {
    facts: S,
    seat: Option<&'a TreeSeat>,
    series: u32,
    np: kt::Params,
    /// The window evaluated: the cut knows nothing outside it.
    window: (i64, i64),
    head: LogPos,
    /// `Some(None)`: the tree has nothing for this evaluation.
    cut: Option<Option<Cut>>,
    day: Option<DayOf>,
}

impl<'a, S> TreeSource<'a, S> {
    /// `facts` with the nodes of `seat` for `series`, of parameters `p`, over `window` as of `head`.
    pub(crate) fn new(
        facts: S,
        seat: Option<&'a TreeSeat>,
        (series, p): (u32, &Params),
        window: (i64, i64),
        head: LogPos,
    ) -> Self {
        TreeSource {
            facts,
            seat: seat.filter(|_| p.stores(1)),
            series,
            np: fold::node_params(p),
            window,
            head,
            cut: None,
            day: None,
        }
    }

    /// Whether a node may ever be answered: the store has a tree and the series stores quarter-hours in it.
    pub(crate) fn has_tree(&self) -> bool {
        self.seat.is_some()
    }

    /// Reads the day into `self.day`, unless it is there.
    fn read_day(&mut self, start: i64) -> Option<&DayOf> {
        if self.day.as_ref().is_none_or(|d| d.start != start) {
            let cut = match &mut self.cut {
                Some(c) => c,
                None => {
                    let taken = self
                        .seat
                        .and_then(|s| s.cut(self.series, self.window, self.head));
                    self.cut.insert(taken)
                }
            };
            let quarters = cut.as_ref()?.day(self.series, start, self.np.kind)?;
            self.day = Some(DayOf { start, quarters });
        }
        self.day.as_ref()
    }
}

impl Cut {
    fn day(&self, series: u32, day: i64, kind: kt::Kind) -> Option<Vec<Option<kt::Node>>> {
        let end = day.checked_add(DAY)?;
        let w = self.tree.window(day, end);
        // No entry in a covered quarter-hour is the empty node.
        let mut out: Vec<Option<kt::Node>> = (day..end)
            .step_by(QUARTER as usize)
            .map(|q| {
                let clean = covered(&w.root, LEVEL, q, q + QUARTER) && !self.dirty.marks(q);
                clean.then(|| kt::Node::empty(kind, q, q + QUARTER))
            })
            .collect();
        if out.iter().all(Option::is_none) {
            return Some(out);
        }
        let read = self.tree.each_visible(&w, series, LEVEL, (day, end), |e| {
            let slot = usize::try_from((e.start - day) / QUARTER)
                .ok()
                .and_then(|i| out.get_mut(i));
            if let Some(slot) = slot.filter(|s| s.is_some()) {
                // T.9 lets a stale entry hold a node.
                *slot = e.node.clone().filter(|n| !e.stale && n.body.kind() == kind);
            }
            true
        });
        // A damaged part or a tie: nothing of the day is known.
        if read.is_err() {
            out.fill(None);
        }
        Some(out)
    }
}

impl<S: Source> Source for TreeSource<'_, S> {
    fn readings(&mut self, series: u32, from: i64, to: i64) -> Sourced {
        self.facts.readings(series, from, to)
    }

    fn node(&mut self, series: u32, from: i64, to: i64) -> Option<kt::Node> {
        #[cfg(test)]
        if let Some(s) = self.seat {
            s.asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // Defence: the fold asks for its own series inside its window.
        if series != self.series || from < self.window.0 || self.window.1 < to {
            return None;
        }
        let day = kt::day_of(from)?;
        let np = self.np;
        let quarters = &self.read_day(day)?.quarters;
        let at = |t: i64| {
            let d = t - day;
            (d % QUARTER == 0)
                .then(|| usize::try_from(d / QUARTER).ok())
                .flatten()
                .filter(|i| *i <= PER_DAY)
        };
        match quarters.get(at(from)?..at(to)?)? {
            [] => None,
            [one] => one.clone(),
            many => {
                let nodes: Vec<&kt::Node> =
                    many.iter().map(Option::as_ref).collect::<Option<_>>()?;
                Some(kt::merge_all(&np, from, nodes))
            }
        }
    }
}

#[cfg(test)]
mod tests;
