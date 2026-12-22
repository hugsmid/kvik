//! A compact summary of the sealed segments of the log: which of them may hold a series' facts in a range of event
//! times, taken from their segment indexes (`format.md` A.8). It may choose a segment too many, never one too few: an
//! index that does not read leaves its segment chosen for every range. It reads no files.

use std::collections::BTreeSet;
use std::mem::size_of;

use super::Position;
use super::lookup::Wanted;
use crate::body::IndexRecord;
use crate::name::SegmentName;

#[cfg(test)]
mod tests;

/// The most bytes a reader's summary takes, of its [`super::LOOKUP_CACHE_BYTES`].
pub(super) const SPANS_BYTES: usize = 4 << 20;

/// The slots of a block at first; doubled to fit.
const BLOCK_LEN: u32 = 256;
/// What an entry of a `BTreeSet<u32>` is counted as: above its share of a node filled in ascending order.
const OPAQUE_BYTES: usize = 24;
/// Above this many wanted ranges, a block's series are merged with them rather than searched for each.
const SEARCHED: usize = 16;
const NANOS: i64 = 1_000_000_000;

/// The sealed segments summarised, in file id order; a segment's place in that order is its slot.
#[derive(Debug)]
pub(super) struct SealedSpans {
    extents: Vec<Extent>,
    /// Per run of `run_len` slots, the commit time its slots' offsets are measured from. Not sorted: commit times rise
    /// within a generation only.
    bases: Vec<i64>,
    run_len: u32,
    blocks: Vec<Block>,
    /// A multiple of `run_len`.
    block_len: u32,
    /// Live slots whose index does not read.
    opaque: BTreeSet<u32>,
    /// Slots below were released.
    live_from: u32,
    end: Option<End>,
    /// Whether a slot with a known commit time was taken; until then `bases` are placeholders (Q-12827).
    dated: bool,
    /// The series spans of all blocks.
    spans: usize,
    cap: usize,
}

/// Consecutive file ids of one generation.
#[derive(Clone, Copy, Debug)]
struct Extent {
    slot: u32,
    generation: u32,
    file_id: u64,
    count: u32,
}

/// The last slot's segment; its last sequence is unknown if its index does not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct End {
    generation: u32,
    file_id: u64,
    last_sequence: Option<u64>,
}

#[derive(Debug)]
struct Block {
    /// The least first and greatest last position of its readable slots.
    first: Position,
    last: Position,
    /// Ascending by series id.
    series: Box<[SeriesSpan]>,
}

impl Block {
    fn empty() -> Self {
        Block {
            first: Position {
                generation: u32::MAX,
                sequence: u64::MAX,
            },
            last: Position::default(),
            series: Box::default(),
        }
    }
}

/// One series in one block: the union of its index records. For every record there, `early` is at most `min_t` less
/// the base of the record's run, in seconds, and `late` at least `max_t` less it; `early` at `i32::MIN` and `late` at
/// `i32::MAX` are unbounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SeriesSpan {
    series_id: u32,
    facts: u32,
    min_t: i64,
    max_t: i64,
    early: i32,
    late: i32,
}

impl SeriesSpan {
    fn of(r: &IndexRecord, base: i64) -> Self {
        SeriesSpan {
            series_id: r.series_id,
            facts: r.fact_count,
            min_t: r.min_t,
            max_t: r.max_t,
            early: clamp(floor_secs(r.min_t, base)),
            late: clamp(ceil_secs(r.max_t, base)),
        }
    }

    fn join(&mut self, o: &SeriesSpan) {
        self.facts = self.facts.saturating_add(o.facts);
        self.min_t = self.min_t.min(o.min_t);
        self.max_t = self.max_t.max(o.max_t);
        self.early = self.early.min(o.early);
        self.late = self.late.max(o.late);
    }

    fn record(&self) -> IndexRecord {
        IndexRecord {
            series_id: self.series_id,
            fact_count: self.facts,
            min_t: self.min_t,
            max_t: self.max_t,
        }
    }

    /// The least and greatest base of a run that may hold a fact of the series wanted by `w`.
    fn bases(&self, w: &Wanted) -> Option<(i64, i64)> {
        let (a, b) = (w.from.max(self.min_t), w.to.min(self.max_t));
        if a > b {
            return None;
        }
        let least = match self.late {
            i32::MAX => i64::MIN,
            late => a.saturating_sub(i64::from(late) * NANOS),
        };
        let greatest = match self.early {
            i32::MIN => i64::MAX,
            early => b.saturating_sub(i64::from(early) * NANOS),
        };
        Some((least, greatest))
    }
}

/// `t - base` in seconds, rounded down. A difference saturated here is still outside `i32` seconds.
fn floor_secs(t: i64, base: i64) -> i64 {
    t.saturating_sub(base).div_euclid(NANOS)
}

/// `t - base` in seconds, rounded up; as [`floor_secs`].
fn ceil_secs(t: i64, base: i64) -> i64 {
    let d = t.saturating_sub(base);
    d.div_euclid(NANOS) + i64::from(d.rem_euclid(NANOS) != 0)
}

fn clamp(secs: i64) -> i32 {
    secs.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// A sealed segment to summarise.
#[derive(Clone, Copy, Debug)]
pub(super) struct Sealed<'a> {
    pub(super) generation: u32,
    pub(super) file_id: u64,
    pub(super) base_sequence: u64,
    /// `None` if its index does not read.
    pub(super) read: Option<Read<'a>>,
}

/// What a sealed segment's trailer and index say.
#[derive(Clone, Copy, Debug)]
pub(super) struct Read<'a> {
    pub(super) last_sequence: u64,
    pub(super) first_commit_time: i64,
    /// Ascending by series id.
    pub(super) records: &'a [IndexRecord],
}

/// What became of a segment given to [`SealedSpans::push`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub(super) enum Pushed {
    Taken,
    /// Its file id is not above the last slot's; nothing changed.
    Refused,
    /// The summary cannot take the segment within its bytes, and the caller is to drop it (Q-12829). Over its bytes, it
    /// is still whole, the segment with it; with no slot number left, it is without the segment.
    Full,
}

/// Where the last facts of a series at or before a time can be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reach {
    /// No summarised segment holds one.
    Nothing,
    /// None is later than this.
    AtMost(i64),
    /// A segment's index does not read.
    Unknown,
}

impl SealedSpans {
    pub(super) fn new() -> Self {
        Self::sized(SPANS_BYTES, 1, BLOCK_LEN)
    }

    fn sized(cap: usize, run_len: u32, block_len: u32) -> Self {
        debug_assert!(run_len > 0 && block_len > 0 && block_len.is_multiple_of(run_len));
        SealedSpans {
            extents: Vec::new(),
            bases: Vec::new(),
            run_len,
            blocks: Vec::new(),
            block_len,
            opaque: BTreeSet::new(),
            live_from: 0,
            end: None,
            dated: false,
            spans: 0,
            cap,
        }
    }

    fn slots(&self) -> u32 {
        self.extents.last().map_or(0, |e| e.slot + e.count)
    }

    /// The bytes held, by capacity.
    pub(super) fn bytes(&self) -> usize {
        self.extents.capacity() * size_of::<Extent>()
            + self.bases.capacity() * size_of::<i64>()
            + self.block_bytes()
            + self.opaque.len() * OPAQUE_BYTES
    }

    fn block_bytes(&self) -> usize {
        self.blocks.capacity() * size_of::<Block>() + self.spans * size_of::<SeriesSpan>()
    }

    /// Appends a segment. [`SealedSpans::bytes`] is within the cap after `Taken`; during the call it may pass it by
    /// the segment's records and one block's copy.
    pub(super) fn push(&mut self, s: &Sealed<'_>) -> Pushed {
        if self.end.is_some_and(|e| s.file_id <= e.file_id) {
            return Pushed::Refused;
        }
        let slot = self.slots();
        if slot == u32::MAX {
            return Pushed::Full;
        }
        self.extend(slot, s);
        // A record that ends before it begins may still meet a range in the walk's test, and records out of order would
        // be merged wrongly: neither index is trusted to rule its segment out (Q-12826).
        let read = s.read.filter(|r| {
            r.records.iter().all(|r| r.min_t <= r.max_t)
                && r.records.is_sorted_by_key(|r| r.series_id)
        });
        let run = (slot / self.run_len) as usize;
        if run == self.bases.len() {
            let base = match read {
                Some(r) => r.first_commit_time,
                None => self.bases.last().copied().unwrap_or(0),
            };
            grow(&mut self.bases);
            self.bases.push(base);
        }
        if (slot / self.block_len) as usize == self.blocks.len() {
            grow(&mut self.blocks);
            self.blocks.push(Block::empty());
        }
        match read {
            Some(r) => {
                if !self.dated {
                    self.dated = true;
                    self.bases.fill(r.first_commit_time);
                }
                let base = self.bases[run];
                let at = |sequence| Position {
                    generation: s.generation,
                    sequence,
                };
                let block = &mut self.blocks[(slot / self.block_len) as usize];
                block.first = block.first.min(at(s.base_sequence));
                block.last = block.last.max(at(r.last_sequence));
                self.spans += absorb(
                    &mut block.series,
                    r.records.iter().map(|r| SeriesSpan::of(r, base)),
                );
            }
            None => {
                self.opaque.insert(slot);
            }
        }
        self.end = Some(End {
            generation: s.generation,
            file_id: s.file_id,
            last_sequence: s.read.map(|r| r.last_sequence),
        });
        while self.bytes() > self.cap {
            if !self.coarsen() {
                return Pushed::Full;
            }
        }
        Pushed::Taken
    }

    fn extend(&mut self, slot: u32, s: &Sealed<'_>) {
        if let Some(e) = self.extents.last_mut()
            && e.generation == s.generation
            && s.file_id - e.file_id == u64::from(e.count)
        {
            e.count += 1;
            return;
        }
        grow(&mut self.extents);
        self.extents.push(Extent {
            slot,
            generation: s.generation,
            file_id: s.file_id,
            count: 1,
        });
    }

    /// The segment of a slot.
    pub(super) fn name(&self, slot: u32) -> Option<SegmentName> {
        let k = self.extents.partition_point(|e| e.slot <= slot);
        let e = self.extents[..k].last()?;
        (slot - e.slot < e.count).then(|| SegmentName {
            generation: e.generation,
            file_id: e.file_id + u64::from(slot - e.slot),
            sealed: true,
        })
    }

    /// The live slots that may hold a fact wanted at a position above `above` and at or below `upto`, ascending, and
    /// every live slot whose index does not read.
    pub(super) fn candidates(
        &self,
        wanted: &[Wanted],
        above: Option<Position>,
        upto: Option<Position>,
    ) -> Vec<u32> {
        let mut by_id = Vec::new();
        if wanted.len() > SEARCHED {
            by_id.extend_from_slice(wanted);
            by_id.sort_unstable_by_key(|w| w.series_id);
        }
        let mut chosen = Vec::new();
        let mut ranges = Vec::new();
        for (k, block) in self.blocks.iter().enumerate() {
            if above.is_some_and(|p| block.last <= p) || upto.is_some_and(|p| block.first > p) {
                continue;
            }
            ranges.clear();
            if wanted.len() > SEARCHED {
                let mut series = block.series.iter().peekable();
                for w in &by_id {
                    while series.next_if(|s| s.series_id < w.series_id).is_some() {}
                    if let Some(s) = series.peek().filter(|s| s.series_id == w.series_id) {
                        ranges.extend(s.bases(w));
                    }
                }
            } else {
                for w in wanted {
                    ranges.extend(block.span(w.series_id).and_then(|s| s.bases(w)));
                }
            }
            self.choose(k, &mut ranges, &mut chosen);
        }
        if !self.opaque.is_empty() {
            chosen.extend(&self.opaque);
            chosen.sort_unstable();
            chosen.dedup();
        }
        chosen
    }

    /// Adds the live slots of block `k`'s runs whose base lies in one of `ranges`.
    fn choose(&self, k: usize, ranges: &mut Vec<(i64, i64)>, chosen: &mut Vec<u32>) {
        ranges.sort_unstable();
        ranges.dedup_by(|next, kept| {
            let meets = next.0 <= kept.1;
            if meets {
                kept.1 = kept.1.max(next.1);
            }
            meets
        });
        if ranges.is_empty() {
            return;
        }
        let runs = (self.block_len / self.run_len) as usize;
        let bases = self.bases.iter().enumerate().skip(k * runs).take(runs);
        for (run, base) in bases {
            if ranges.iter().any(|(a, z)| (a..=z).contains(&base)) {
                let slot = run as u32 * self.run_len;
                let end = slot.saturating_add(self.run_len).min(self.slots());
                chosen.extend(slot.max(self.live_from)..end);
            }
        }
    }

    /// Where the last facts of `series_id` at or before `to`, at positions at or below `upto`, can be.
    pub(super) fn reach_before(&self, series_id: u32, to: i64, upto: Option<Position>) -> Reach {
        if !self.opaque.is_empty() {
            return Reach::Unknown;
        }
        self.blocks
            .iter()
            .filter(|b| upto.is_none_or(|p| b.first <= p))
            .filter_map(|b| b.span(series_id))
            .filter(|s| s.min_t <= to)
            .map(|s| s.max_t.min(to))
            .max()
            .map_or(Reach::Nothing, Reach::AtMost)
    }

    /// About how many facts `w` wants of the segments whose index reads.
    pub(super) fn share(&self, w: &Wanted) -> f64 {
        self.blocks
            .iter()
            .filter_map(|b| b.span(w.series_id))
            .map(|s| share(&s.record(), w.from, w.to))
            .sum()
    }

    /// Forgets the segments below `file_id`. A block released in part keeps its spans whole, which only widens them.
    pub(super) fn release_below(&mut self, file_id: u64) {
        let k = self.extents.partition_point(|e| e.file_id < file_id);
        let Some(e) = self.extents[..k].last() else {
            return;
        };
        let below = (file_id - e.file_id).min(u64::from(e.count)) as u32;
        let live = e.slot + below;
        if live <= self.live_from {
            return;
        }
        let from = self.live_from / self.block_len;
        let gone = if live == self.slots() {
            self.blocks.len()
        } else {
            (live / self.block_len) as usize
        };
        for b in &mut self.blocks[from as usize..gone] {
            self.spans -= b.series.len();
            *b = Block::empty();
        }
        self.live_from = live;
        self.opaque = self.opaque.split_off(&live);
    }

    /// Halves the larger of the runs and the blocks, or else the other; `false` if neither can be.
    fn coarsen(&mut self) -> bool {
        let runs = self.bases.capacity() * size_of::<i64>() > self.block_bytes();
        (runs && self.halve_runs()) || self.halve_blocks() || self.halve_runs()
    }

    fn halve_blocks(&mut self) -> bool {
        let Some(len) = self.block_len.checked_mul(2) else {
            return false;
        };
        if self.blocks.len() < 2 {
            return false;
        }
        let mut halved = Vec::with_capacity(self.blocks.len().div_ceil(2));
        let mut blocks = std::mem::take(&mut self.blocks).into_iter();
        while let Some(mut a) = blocks.next() {
            if let Some(b) = blocks.next() {
                a.first = a.first.min(b.first);
                a.last = a.last.max(b.last);
                let added = absorb(&mut a.series, b.series.iter().copied());
                self.spans -= b.series.len() - added;
            }
            halved.push(a);
        }
        self.blocks = halved;
        self.block_len = len;
        true
    }

    /// Joins neighbouring runs under the first one's base, moving every offset by what that may add to it.
    fn halve_runs(&mut self) -> bool {
        let Some(len) = self.run_len.checked_mul(2) else {
            return false;
        };
        if self.bases.len() < 2 || !self.block_len.is_multiple_of(len) {
            return false;
        }
        let runs = (self.block_len / self.run_len) as usize;
        for (block, bases) in self.blocks.iter_mut().zip(self.bases.chunks(runs)) {
            let (mut down, mut up) = (0, 0);
            for &[first, second] in bases.as_chunks().0 {
                down = floor_secs(second, first).min(down);
                up = ceil_secs(second, first).max(up);
            }
            for s in &mut block.series {
                s.early = clamp(i64::from(s.early) + down);
                s.late = clamp(i64::from(s.late) + up);
            }
        }
        let mut halved = Vec::with_capacity(self.bases.len().div_ceil(2));
        halved.extend(self.bases.iter().step_by(2));
        self.bases = halved;
        self.run_len = len;
        true
    }
}

impl Block {
    fn span(&self, series_id: u32) -> Option<&SeriesSpan> {
        let k = self
            .series
            .binary_search_by_key(&series_id, |s| s.series_id);
        k.ok().map(|k| &self.series[k])
    }
}

/// Room for one more, a sixty-fourth at a time: doubling would pass the cap long before the data does.
fn grow<T>(v: &mut Vec<T>) {
    if v.len() == v.capacity() {
        v.reserve_exact((v.len() / 64).max(4));
    }
}

/// Joins `more`, ascending by series id, to `into`, and returns how many series that added.
fn absorb(into: &mut Box<[SeriesSpan]>, more: impl Iterator<Item = SeriesSpan>) -> usize {
    let mut fresh: Vec<SeriesSpan> = Vec::new();
    let mut k = 0;
    for m in more {
        while into.get(k).is_some_and(|s| s.series_id < m.series_id) {
            k += 1;
        }
        if let Some(s) = into.get_mut(k).filter(|s| s.series_id == m.series_id) {
            s.join(&m);
        } else if let Some(s) = fresh.last_mut().filter(|s| s.series_id == m.series_id) {
            s.join(&m);
        } else {
            fresh.push(m);
        }
    }
    if fresh.is_empty() {
        return 0;
    }
    let mut all = Vec::with_capacity(into.len() + fresh.len());
    let mut old = into.iter().copied().peekable();
    for f in &fresh {
        while let Some(s) = old.next_if(|s| s.series_id < f.series_id) {
            all.push(s);
        }
        all.push(*f);
    }
    all.extend(old);
    *into = all.into_boxed_slice();
    fresh.len()
}

/// The facts of `r` between `from` and `to`, both inclusive, taking them as spread evenly over its span.
pub(super) fn share(r: &IndexRecord, from: i64, to: i64) -> f64 {
    let (a, z) = (from.max(r.min_t), to.min(r.max_t));
    if a > z {
        return 0.0;
    }
    let width = i128::from(r.max_t) - i128::from(r.min_t) + 1;
    let part = i128::from(z) - i128::from(a) + 1;
    f64::from(r.fact_count) * (part as f64 / width as f64)
}
