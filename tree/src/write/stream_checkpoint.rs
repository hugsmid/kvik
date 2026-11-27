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
use crate::level::Level;
use crate::node::Params;
use crate::part::{self, Class, Entry, PartFile, PartHead};
use crate::root::{self, PartRef, Root};
use crate::set::{self, DAY, QUARTER, merge::rolled, period_overlaps, rollups};
use crate::set::{Overlay, OverlayError};

/// Heap one tree task may hold (design tree-memory section 2, Q-2352).
pub const WORK_MEMORY: usize = 32 << 20;

/// One dirty quarter-hour a checkpoint writes: series, quarter start, and whether the series writes the finest
/// cover level (so that its roll-up ancestors are recomputed).
pub type Planned = (u64, i64, bool);

/// A checkpoint in progress: one part per UTC day it writes, opened when its first entry arrives.
#[derive(Debug)]
pub struct Checkpoint {
    k: Position,
    seq: u64,
    wall: i64,
    levels: Vec<Level>,
    days: BTreeMap<i64, (u64, Option<NewPart>)>,
    /// The root at the start with only the parts some planned span meets that opened.
    view: Root,
    files: Vec<PartFile>,
    damaged: Vec<PartRef>,
    series: Option<u64>,
    touched: BTreeSet<i64>,
    high: usize,
}

fn day_of(t: i64) -> i64 {
    t - t.rem_euclid(DAY)
}

/// The roll-up spans over `q` that the root covers, each `(parent, start)`.
fn spans(root: &Root, q: i64) -> impl Iterator<Item = (Level, i64)> + '_ {
    rollups(&root.levels)
        .into_iter()
        .filter_map(move |(parent, _)| {
            let x = q - q.rem_euclid(parent.width);
            x.checked_add(parent.width)
                .is_some_and(|end| set::covered(root, parent.id, x, end))
                .then_some((parent, x))
        })
}

impl TreeFiles {
    /// Starts a checkpoint at `k` of the `planned` quarter-hours: reserves a part `file_id` per day written, in
    /// ascending day as [`TreeFiles::checkpoint`] does, and opens the live parts the roll-up spans meet. A part that
    /// will not open is damaged: the spans over it are written stale (Q-2111).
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
            days.insert(day_of(q));
            if base {
                for (parent, x) in spans(&self.root, q) {
                    days.insert(day_of(x));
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
        let mut files = Vec::new();
        let mut damaged = Vec::new();
        view.parts.retain(|r| match self.open_part(r) {
            Some(f) => {
                files.push(f);
                true
            }
            None => {
                damaged.push(*r);
                false
            }
        });
        Ok(Checkpoint {
            k,
            seq: self.next_seq,
            wall,
            levels: self.root.levels.clone(),
            days,
            view,
            files,
            damaged,
            series: None,
            touched: BTreeSet::new(),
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
        let mut next = self.root.clone();
        next.checkpoint = k;
        for &series in rebuilding {
            let floor = root::Floor {
                series,
                seq,
                rebuilding: true,
            };
            match next.floors.binary_search_by_key(&series, |f| f.series) {
                Err(i) => next.floors.insert(i, floor),
                Ok(i) if !next.floors[i].rebuilding => next.floors[i] = floor,
                Ok(_) => {}
            }
        }
        self.publish(next, written, wall, now)?;
        Ok(damaged.iter().map(|r| r.file_id).collect())
    }
}

impl Checkpoint {
    /// Adds `e` of `(series, level)`: series ascend, and within a series levels ascend and starts within a level.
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
        let day = day_of(e.start);
        let (file_id, slot) =
            self.days
                .get_mut(&day)
                .ok_or(WriteError::Encode(crate::frame::EncodeError::Shape(
                    "an entry on a day the checkpoint did not plan",
                )))?;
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

    /// Writes `series`' entries for its dirty `quarters` (ascending) at `levels`, then its roll-up ancestors. Facts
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
        let finest = set::cover_levels(&self.levels).last().map(|l| l.id);
        let mut base = Vec::new();
        let mut i = 0;
        while i < quarters.len() {
            let day = day_of(quarters[i]);
            let mut j = i;
            while j < quarters.len() && day_of(quarters[j]) == day {
                j += 1;
            }
            let mut piece: BTreeMap<u8, Vec<Entry>> = BTreeMap::new();
            let mut a = i;
            while a < j {
                let mut b = a + 1;
                while b < j && quarters[b] == quarters[b - 1] + QUARTER {
                    b += 1;
                }
                let fs = facts(quarters[a], quarters[b - 1] + QUARTER)?;
                for &q in &quarters[a..b] {
                    let lo = fs.partition_point(|f| f.t < q);
                    let hi = fs.partition_point(|f| f.t < q + QUARTER);
                    for (l, e) in quarter_entries(p, levels, q, &fs[lo..hi]) {
                        piece.entry(l).or_default().push(e);
                    }
                }
                let entries: usize = piece.values().map(Vec::len).sum();
                self.note(fs.capacity() * size_of::<Fact>() + entries * part::ENTRY_WEIGHT);
                a = b;
            }
            for (l, es) in piece {
                for e in &es {
                    self.push(files, series, l, e)?;
                }
                if Some(l) == finest {
                    base.extend(es);
                }
            }
            self.end_series()?;
            i = j;
        }
        self.ancestors(files, series, &base, p)?;
        Ok(())
    }

    /// Ends the open runs of the days touched since the last call, so that no idle day part holds a run or buffers.
    fn end_series(&mut self) -> Result<(), WriteError> {
        for d in std::mem::take(&mut self.touched) {
            if let Some((_, Some(p))) = self.days.get_mut(&d) {
                p.end_run()?;
            }
        }
        Ok(())
    }

    /// The roll-up entries over `series`' changed entries `base` of the finest cover level (section 5 step 3, T2),
    /// pushed after them: each covered span recomputed from the visible children overlaid by this checkpoint's own,
    /// an empty marker where no child is left, stale over a damaged part.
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
        let mut out: BTreeMap<u8, Vec<Entry>> = BTreeMap::new();
        for (parent, child) in &pairs {
            let Some(xs) = affected.get(&parent.id) else {
                continue;
            };
            for &x in xs {
                let end = x + parent.width;
                let (children, read) = self.children(series, child.id, x, end, &mine)?;
                let len = parent.width as u64;
                let e = if !read || self.damaged.iter().any(|r| period_overlaps(r, x, len)) {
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
                out.entry(parent.id).or_default().push(e);
            }
        }
        drop(mine);
        for (level, es) in out {
            for e in es {
                self.push(files, series, level, &e)?;
            }
        }
        self.end_series()
    }

    /// The visible children of `(series, level)` in `[x, end)` overlaid by `mine`, and whether every part read; a
    /// part whose block fails is damaged from here on.
    fn children(
        &mut self,
        series: u64,
        level: u8,
        x: i64,
        end: i64,
        mine: &BTreeMap<(u8, i64), Option<Entry>>,
    ) -> Result<(BTreeMap<i64, Entry>, bool), WriteError> {
        let mut out = BTreeMap::new();
        let mut peak = 0;
        let r: Result<(), OverlayError> = (|| {
            let refs: Vec<&PartFile> = self.files.iter().collect();
            let mut o = Overlay::new(&self.view, &refs, series, level, x, end)?;
            while let Some(w) = o.next_visible()? {
                peak = peak.max(o.held());
                if (x..end).contains(&w.start) {
                    out.insert(w.start, w.entry);
                }
            }
            Ok(())
        })();
        self.high = self.high.max(self.held() + peak);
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
        Ok((out, failed.is_none()))
    }

    /// Heap the open parts hold now.
    pub fn held(&self) -> usize {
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
