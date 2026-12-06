//! A checkpoint streamed to its day parts (design tree-memory section 6 Checkpoint): entries are pushed series by
//! series as they are folded, and each series' roll-up ancestors are recomputed from the visible children read by
//! block through an [`Overlay`] over the span alone. Publishes what [`TreeFiles::checkpoint`] publishes for the same
//! entries.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kvik_log::fs::OpenMode;
use kvik_log::header::FileHeader;
use kvik_log::writer::Position;

use super::{Fact, NewPart, TreeFiles, WriteError, Written, part_name, quarter_entries};
use crate::level::{Level, day_of, span_start};
use crate::node::Params;
use crate::part::{self, Class, Entry, PartFile, PartHead};
use crate::root::{PartRef, Root};
use crate::set::{self, DAY, QUARTER, merge::rolled, period_overlaps, rollups};
use crate::set::{Overlay, OverlayError, may_hold};

/// Heap one tree task may hold (design tree-memory section 2, Q-2352).
pub const WORK_MEMORY: usize = 32 << 20;

/// Live parts a checkpoint keeps open beyond those one span needs (design tree-memory section 2, Q-2490).
pub const OPEN_PARTS: usize = 32;

/// One dirty quarter-hour a checkpoint writes: series, quarter start, and whether the series writes the finest
/// cover level (so that its roll-up ancestors are recomputed).
pub type Planned = (u64, i64, bool);

/// Where a series' write stands between pieces: its next quarter, the day's entries so far and the finest cover
/// level's entries of the widest roll-up block in hand.
#[derive(Debug, Default)]
pub struct SeriesAt {
    i: usize,
    piece: BTreeMap<u8, Vec<Entry>>,
    base: Vec<Entry>,
}

impl SeriesAt {
    /// Entries folded and not yet pushed.
    pub fn entries(&self) -> usize {
        self.piece.values().map(Vec::len).sum::<usize>() + self.base.len()
    }
}

/// A checkpoint in progress: one part per UTC day it writes, created when its first entry arrives and holding its file
/// open only while a run is open (Q-2490).
#[derive(Debug)]
pub struct Checkpoint {
    k: Position,
    seq: u64,
    wall: i64,
    levels: Vec<Level>,
    days: BTreeMap<i64, (u64, Option<NewPart>)>,
    /// The root at the start with only the parts some planned span meets, less those found damaged.
    view: Root,
    /// Live parts opened on first use, each with its last use; at most [`OPEN_PARTS`] past one span's need.
    files: Vec<(u64, PartFile)>,
    uses: u64,
    damaged: Vec<PartRef>,
    series: Option<u64>,
    touched: BTreeSet<i64>,
    /// [`NewPart::held`] summed over the day parts not in `touched`.
    idle: usize,
    high: usize,
}

/// The roll-up spans over `q` that the root covers, each `(parent, start)`.
fn spans(root: &Root, q: i64) -> impl Iterator<Item = (Level, i64)> + '_ {
    rollups(&root.levels)
        .into_iter()
        .filter_map(move |(parent, _)| {
            let x = span_start(q, parent.width)?;
            set::covered(root, parent.id, x, x + parent.width).then_some((parent, x))
        })
}

impl TreeFiles {
    /// Starts a checkpoint at `k` of the `planned` quarter-hours: reserves a part `file_id` per day written, in
    /// ascending day as [`TreeFiles::checkpoint`] does, and notes the live parts the roll-up spans meet. A part that
    /// will not open when a span first needs it is damaged: the spans over it are written stale (Q-2111).
    pub fn begin_checkpoint(
        &mut self,
        k: Position,
        synced: Position,
        planned: &[Planned],
        wall: i64,
    ) -> Result<Checkpoint, WriteError> {
        if k > synced {
            return Err(WriteError::AboveMark { k, synced });
        }
        if k < self.root.checkpoint {
            return Err(WriteError::Backwards {
                k,
                root: self.root.checkpoint,
            });
        }
        let mut days = BTreeSet::new();
        let mut reach: BTreeSet<(i64, u64)> = BTreeSet::new();
        for &(_, q, base) in planned {
            let Some(d) = day_of(q) else {
                continue;
            };
            days.insert(d);
            if base {
                for (parent, x) in spans(&self.root, q) {
                    // A roll-up lands on the day of its span's start, another day only for a level wider than a day.
                    let Some(d) = day_of(x) else {
                        continue;
                    };
                    days.insert(d);
                    reach.insert((x, parent.width as u64));
                }
            }
        }
        let days = days
            .into_iter()
            .map(|d| (d, (self.take_file_id(), None)))
            .collect();
        let mut view = self.root.clone();
        view.parts
            .retain(|r| reach.iter().any(|&(s, l)| period_overlaps(r, s, l)));
        Ok(Checkpoint {
            k,
            seq: self.next_seq,
            wall,
            levels: self.root.levels.clone(),
            days,
            view,
            files: Vec::new(),
            uses: 0,
            damaged: Vec::new(),
            series: None,
            touched: BTreeSet::new(),
            idle: 0,
            high: 0,
        })
    }

    /// A live part opened by block and checked against the root's record (Q-2390); `None` when it will not.
    pub fn open_part(&self, r: &PartRef) -> Option<PartFile> {
        let path = self.dir.join(part_name(self.id.generation, r.file_id));
        let f = self.fs.open(&path, OpenMode::Read).ok()?;
        PartFile::open(f, r).ok()
    }

    /// Ends `c`: finishes its parts in ascending day, then publishes them in a root at its K, with an open floor for
    /// each series of `rebuilding` (as [`TreeFiles::checkpoint`]). Returns the damaged parts met (Q-2111). On an
    /// error no root lists the new parts and they are removed.
    pub fn finish_checkpoint(
        &mut self,
        c: Checkpoint,
        rebuilding: &BTreeSet<u64>,
        now: Duration,
    ) -> Result<Vec<u64>, WriteError> {
        let Checkpoint {
            k,
            seq,
            wall,
            days,
            damaged,
            ..
        } = c;
        let mut written: Vec<Written> = Vec::with_capacity(days.len());
        let mut open: Vec<NewPart> = days.into_values().filter_map(|(_, p)| p).collect();
        open.reverse();
        while let Some(p) = open.pop() {
            match self.finish_part(p) {
                Ok(w) => written.push(w),
                Err(e) => {
                    self.remove_written(&written);
                    return Err(e);
                }
            }
        }
        let next = self.checkpoint_root(k, rebuilding, seq);
        self.publish(next, written, wall, now)?;
        Ok(damaged.iter().map(|r| r.file_id).collect())
    }
}

impl Checkpoint {
    /// Adds `e` of `(series, level)`: within a day series ascend, and within a series levels ascend and starts within a
    /// level.
    pub fn push(
        &mut self,
        files: &TreeFiles,
        series: u64,
        level: u8,
        e: &Entry,
    ) -> Result<(), WriteError> {
        if self.series.is_some_and(|s| s != series) {
            self.end_series()?;
        }
        self.series = Some(series);
        let Some(day) = day_of(e.start) else {
            return Ok(());
        };
        let (file_id, slot) =
            self.days
                .get_mut(&day)
                .ok_or(WriteError::Encode(crate::frame::EncodeError::Shape(
                    "an entry on a day the checkpoint did not plan",
                )))?;
        if let Some(p) = slot.as_ref().filter(|_| !self.touched.contains(&day)) {
            self.idle -= p.held();
        }
        if slot.is_none() {
            *slot = Some(files.new_part(PartHead {
                header: FileHeader::new(
                    part::KIND,
                    files.id.generation,
                    *file_id,
                    self.wall,
                    files.id.store_id,
                ),
                seq: self.seq,
                class: Class::Delta,
                period_start: day,
                period_len: DAY as u64,
                through: self.k,
                levels: self.levels.clone(),
            })?);
        }
        slot.as_mut().expect("opened").push(series, level, e)?;
        self.touched.insert(day);
        self.note(0);
        Ok(())
    }

    /// Writes `series`' entries for its dirty `quarters` (ascending) at `levels`, each block of the widest roll-up
    /// followed by its roll-up ancestors. Facts
    /// are asked of `facts` for `[from, to)`, a contiguous range within one UTC day at a time (`FACT_PIECE`), and
    /// folded and pushed before the next day's are read.
    pub fn write_series<E: From<WriteError>>(
        &mut self,
        files: &TreeFiles,
        series: u64,
        p: &Params,
        levels: &[Level],
        quarters: &[i64],
        mut facts: impl FnMut(i64, i64) -> Result<Vec<Fact>, E>,
    ) -> Result<(), E> {
        let mut at = SeriesAt::default();
        while !self.write_series_piece(
            files,
            series,
            p,
            levels,
            quarters,
            &mut at,
            usize::MAX,
            &mut facts,
        )? {}
        Ok(())
    }

    /// [`Checkpoint::write_series`] resumed at `at` for at most `most` quarters (at least one); true once the series
    /// is written. A day's entries are pushed once its last quarter is folded, as the part's runs need.
    #[allow(clippy::too_many_arguments)]
    pub fn write_series_piece<E: From<WriteError>>(
        &mut self,
        files: &TreeFiles,
        series: u64,
        p: &Params,
        levels: &[Level],
        quarters: &[i64],
        at: &mut SeriesAt,
        most: usize,
        mut facts: impl FnMut(i64, i64) -> Result<Vec<Fact>, E>,
    ) -> Result<bool, E> {
        // Spans nest inside the widest roll-up parent's, so a block of that width is rolled up once its base is in.
        let top = rollups(&self.levels).iter().map(|(p, _)| p.width).max();
        let mut left = most.max(1);
        while at.i < quarters.len() && day_of(quarters[at.i]).is_none() {
            at.i += 1;
        }
        while at.i < quarters.len() && left > 0 {
            let day = day_of(quarters[at.i]);
            let mut j = at.i;
            while j < quarters.len() && day_of(quarters[j]) == day {
                j += 1;
            }
            let a = at.i;
            let mut b = a + 1;
            while b < j && b - a < left && quarters[b] == quarters[b - 1] + QUARTER {
                b += 1;
            }
            let fs = facts(quarters[a], quarters[b - 1] + QUARTER)?;
            self.fold_quarters(p, levels, &quarters[a..b], &fs, fs.capacity(), at);
            left -= b - a;
            at.i = b;
            if b < j {
                continue;
            }
            self.push_folded(files, series, at)?;
            if let Some(w) = top
                && quarters
                    .get(at.i)
                    .is_none_or(|&q| q.div_euclid(w) != quarters[at.i - 1].div_euclid(w))
            {
                let base = std::mem::take(&mut at.base);
                self.ancestors(files, series, &base, p)?;
            }
        }
        Ok(at.i >= quarters.len())
    }

    /// Folds `facts` (ascending, the series' current facts over at least `quarters`) into `at` for `quarters`
    /// (ascending, one UTC day), pushing nothing; `held` is the caller's fact buffer in facts, for the high-water mark.
    ///
    /// Quarters before [`crate::FIRST_DAY`] are not accepted (Q-4163).
    pub fn fold_quarters(
        &mut self,
        p: &Params,
        levels: &[Level],
        quarters: &[i64],
        facts: &[Fact],
        held: usize,
        at: &mut SeriesAt,
    ) {
        for &q in quarters {
            let lo = facts.partition_point(|f| f.t < q);
            let hi = facts.partition_point(|f| f.t < q + QUARTER);
            for (l, e) in quarter_entries(p, levels, q, &facts[lo..hi]) {
                at.piece.entry(l).or_default().push(e);
            }
        }
        self.note(held * size_of::<Fact>() + at.entries() * part::ENTRY_WEIGHT);
    }

    /// Whether every roll-up block ends within a UTC day, so that a day's entries and their ancestors can be pushed
    /// day by day across series ([`Checkpoint::push_day`]).
    pub fn days_close_blocks(&self) -> bool {
        rollups(&self.levels)
            .iter()
            .all(|(p, _)| DAY % p.width == 0)
    }

    /// Pushes the day folded into `at` by [`Checkpoint::fold_quarters`] and its roll-up ancestors: what
    /// [`Checkpoint::write_series_piece`] pushes at the day's end when [`Checkpoint::days_close_blocks`].
    pub fn push_day(
        &mut self,
        files: &TreeFiles,
        series: u64,
        p: &Params,
        at: &mut SeriesAt,
    ) -> Result<(), WriteError> {
        self.push_folded(files, series, at)?;
        let base = std::mem::take(&mut at.base);
        if !rollups(&self.levels).is_empty() {
            self.ancestors(files, series, &base, p)?;
        }
        Ok(())
    }

    fn push_folded(
        &mut self,
        files: &TreeFiles,
        series: u64,
        at: &mut SeriesAt,
    ) -> Result<(), WriteError> {
        let finest = set::cover_levels(&self.levels).last().map(|l| l.id);
        for (l, es) in std::mem::take(&mut at.piece) {
            for e in &es {
                self.push(files, series, l, e)?;
            }
            if Some(l) == finest {
                at.base.extend(es);
            }
        }
        self.end_series()
    }

    /// Ends the open runs of the days touched since the last call, so that no idle day part holds a run, buffers or
    /// its file.
    fn end_series(&mut self) -> Result<(), WriteError> {
        for d in std::mem::take(&mut self.touched) {
            if let Some((_, Some(p))) = self.days.get_mut(&d) {
                p.end_run()?;
                self.idle += p.held();
            }
        }
        Ok(())
    }

    /// The roll-up entries over `series`' changed entries `base` of the finest cover level (section 5 step 3, T2),
    /// pushed after them a day at a time: each covered span recomputed from the visible children overlaid by this
    /// checkpoint's own, an empty marker where no child is left, stale over a damaged part.
    fn ancestors(
        &mut self,
        files: &TreeFiles,
        series: u64,
        base: &[Entry],
        p: &Params,
    ) -> Result<(), WriteError> {
        let Some(finest) = set::cover_levels(&self.levels).last().copied() else {
            return Ok(());
        };
        let mut pairs = rollups(&self.levels);
        pairs.reverse();
        let mut affected: BTreeMap<u8, BTreeSet<i64>> = BTreeMap::new();
        for e in base {
            for (parent, x) in spans(&self.view, e.start) {
                affected.entry(parent.id).or_default().insert(x);
            }
        }
        if affected.is_empty() {
            return Ok(());
        }
        // This checkpoint's entries by `(level, start)`; `None` hides the visible entry (an empty, fresh marker).
        let mut mine: BTreeMap<(u8, i64), Option<Entry>> = base
            .iter()
            .map(|e| ((finest.id, e.start), shown(e)))
            .collect();
        let mut out: BTreeMap<(i64, u8), Vec<Entry>> = BTreeMap::new();
        let mut outs = 0;
        for (parent, child) in &pairs {
            let Some(xs) = affected.get(&parent.id) else {
                continue;
            };
            for &x in xs {
                let end = x + parent.width;
                let hold = (base.len() + mine.len() + outs) * part::ENTRY_WEIGHT;
                let children = self.children(files, series, child.id, (x, end), &mine, hold)?;
                let len = parent.width as u64;
                let e = if self.damaged.iter().any(|r| period_overlaps(r, x, len)) {
                    Entry {
                        start: x,
                        stale: true,
                        as_of: children.values().map(|c| c.as_of).max().unwrap_or_default(),
                        node: None,
                    }
                } else if children.is_empty() {
                    Entry {
                        start: x,
                        stale: false,
                        as_of: Position::default(),
                        node: None,
                    }
                } else {
                    let cs: Vec<&Entry> = children.values().collect();
                    rolled(p, series, x, end, &cs)?
                };
                mine.insert((parent.id, x), shown(&e));
                if let Some(d) = day_of(x) {
                    out.entry((d, parent.id)).or_default().push(e);
                }
                outs += 1;
            }
        }
        drop(mine);
        let mut last = None;
        for ((day, level), es) in out {
            if last.is_some_and(|d| d != day) {
                self.end_series()?;
            }
            last = Some(day);
            for e in es {
                self.push(files, series, level, &e)?;
            }
        }
        self.end_series()
    }

    /// Opens the live parts the span `[x, end)` of `series` needs, marking those that will not open damaged, then
    /// closes the least recently used others past [`OPEN_PARTS`].
    fn open_for(&mut self, files: &TreeFiles, series: u64, x: i64, end: i64) {
        self.uses += 1;
        let len = (end - x) as u64;
        let need: Vec<PartRef> = self
            .view
            .parts
            .iter()
            .filter(|r| period_overlaps(r, x, len) || may_hold(r, series, x, end))
            .copied()
            .collect();
        for r in need {
            if let Some(f) = self
                .files
                .iter_mut()
                .find(|(_, f)| f.header().file_id == r.file_id)
            {
                f.0 = self.uses;
            } else if let Some(f) = files.open_part(&r) {
                self.files.push((self.uses, f));
            } else {
                self.damaged.push(r);
                self.view.parts.retain(|p| p.file_id != r.file_id);
            }
        }
        while self.files.len() > OPEN_PARTS {
            let Some(i) = (0..self.files.len())
                .filter(|&i| self.files[i].0 < self.uses)
                .min_by_key(|&i| self.files[i].0)
            else {
                break;
            };
            self.files.swap_remove(i);
        }
    }

    /// The visible children of `(series, level)` in `[x, end)` overlaid by `mine`; a part whose block fails is
    /// damaged from here on, so the span over it is stale. `hold` is what the caller holds beside.
    fn children(
        &mut self,
        files: &TreeFiles,
        series: u64,
        level: u8,
        (x, end): (i64, i64),
        mine: &BTreeMap<(u8, i64), Option<Entry>>,
        hold: usize,
    ) -> Result<BTreeMap<i64, Entry>, WriteError> {
        self.open_for(files, series, x, end);
        let mut out = BTreeMap::new();
        let mut peak = 0;
        let r: Result<(), OverlayError> = (|| {
            let refs: Vec<&PartFile> = self.files.iter().map(|(_, f)| f).collect();
            let mut o = Overlay::new(&self.view, &refs, series, level, x, end)?;
            while let Some(w) = o.next_visible()? {
                peak = peak.max(o.held());
                out.insert(w.start, w.entry);
            }
            Ok(())
        })();
        self.high = self
            .high
            .max(self.held() + peak + hold + out.len() * part::ENTRY_WEIGHT);
        let failed = match r {
            Ok(()) => None,
            Err(OverlayError::Part { file_id, .. }) => Some(file_id),
            Err(OverlayError::Set(e)) => return Err(set::MergeError::from(e).into()),
        };
        for (&(_, start), e) in mine.range((level, x)..(level, end)) {
            match e {
                Some(e) => out.insert(start, e.clone()),
                None => out.remove(&start),
            };
        }
        if let Some(r) = failed.and_then(|f| self.view.parts.iter().find(|r| r.file_id == f))
            && !self.damaged.contains(r)
        {
            self.damaged.push(*r);
        }
        Ok(out)
    }

    /// Heap the open parts hold now.
    pub fn held(&self) -> usize {
        self.idle
            + self
                .touched
                .iter()
                .filter_map(|d| self.days.get(d)?.1.as_ref())
                .map(NewPart::held)
                .sum::<usize>()
    }

    #[cfg(test)]
    pub(super) fn held_by_scan(&self) -> usize {
        self.days
            .values()
            .filter_map(|(_, p)| p.as_ref())
            .map(NewPart::held)
            .sum()
    }

    /// Records the high-water mark with `extra` bytes the caller holds beside the open parts.
    pub fn note(&mut self, extra: usize) {
        self.high = self.high.max(self.held() + extra);
    }

    /// The high-water mark of [`Checkpoint::held`] plus what was noted with it.
    pub fn high_water(&self) -> usize {
        self.high
    }
}

fn shown(e: &Entry) -> Option<Entry> {
    (e.node.is_some() || e.stale).then(|| e.clone())
}

#[cfg(test)]
mod at_tests {
    use super::*;

    fn entry() -> Entry {
        Entry {
            start: 0,
            stale: false,
            as_of: Default::default(),
            node: None,
        }
    }

    #[test]
    fn a_series_at_counts_the_entries_of_every_level_and_its_base() {
        let mut at = SeriesAt::default();
        assert_eq!(at.entries(), 0);
        at.piece.insert(1, vec![entry(), entry()]);
        assert_eq!(at.entries(), 2);
        at.piece.insert(2, vec![entry()]);
        at.base = vec![entry(), entry()];
        assert_eq!(at.entries(), 5);
        at.piece.clear();
        assert_eq!(at.entries(), 2);
    }
}
