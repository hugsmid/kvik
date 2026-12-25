//! A point lookup in the local log: the facts of given series at given event times, read up to the durable mark
//! through the segment indexes of sealed segments (`format.md` A.8) and a scan of every other segment.
//!
//! A lookup reads what a refresh would accept (the reader rules of the module documentation): the mark read again
//! first, the mark's segment only below its offset, no batch above the mark's last position, and a recovery entry
//! voiding what precedes it in its segment above its `after`. It never moves what [`LogReader::refresh`] has taken.
//! Damage is never read as absence: a range is reported complete only if every segment that may hold it was read
//! and every invalid region met in such a segment is one the caller knows to be lost.
//!
//! Memory: sealed segments' indexes and the maps of segments' batches are kept least recently used within
//! [`LOOKUP_CACHE_BYTES`], also during one lookup; a segment is read a part of [`PIECE`] bytes at a time (more only
//! for a batch longer than that), and each batch read again, or appended since, is read into a buffer of its own
//! length.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::files::read_at_full;
use super::lost_tail::{ToMark, Unsealed, Until};
use super::named::Met;
use super::{LogReader, ReaderError};
use crate::batch::{BatchRead, Refusal, SegmentIdentity, read_batch_in, read_batch_in_unjudged};
use crate::block::{BLOCK_HEADER_LEN, block_type, read_block};
use crate::body::{
    END_MARKER_LEN, IndexRecord, SegmentIndex, TRAILER_LEN, Trailer, decode_end_marker,
};
use crate::content::{BatchContent, Taken};
use crate::facts::FactRow;
use crate::header::HEADER_LEN;
use crate::name::SegmentName;
use crate::scan::{Found, HeaderState, InvalidRegion, Resume, ScanLimit, Scanner, read_header};
use crate::series_batches::{BatchRef, SeriesBatches};
use crate::writer::Position;

/// One series' facts wanted with event time from `from` to `to`, both inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Wanted {
    /// The series.
    pub series_id: u32,
    /// The least event time wanted.
    pub from: i64,
    /// The greatest event time wanted.
    pub to: i64,
}

/// What [`LogReader::lookup_within`] keeps: at most `budget` bytes of facts (the records their vector has room for and
/// their texts), at positions above `above` and at or below `upto` only.
#[derive(Clone, Copy, Debug)]
pub struct Within {
    /// The bytes the facts may take.
    pub budget: u64,
    /// The position facts are kept above.
    pub above: Option<Position>,
    /// The position facts are kept at or below.
    pub upto: Option<Position>,
    /// The facts expected ([`LogReader::estimate`]): room for them is taken from the budget at once, so that the
    /// facts' vector need not grow by doubling.
    pub expect: u64,
}

impl Default for Within {
    fn default() -> Self {
        Within {
            budget: u64::MAX,
            above: None,
            upto: None,
            expect: 0,
        }
    }
}

/// A fact a lookup found.
#[derive(Clone, Debug, PartialEq)]
pub struct FoundFact {
    /// Its position.
    pub position: Position,
    /// Its batch's receive time.
    pub received_at: i64,
    /// The row.
    pub row: FactRow,
}

/// What a lookup found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Lookup {
    /// The facts in the wanted ranges, in log order.
    pub facts: Vec<FoundFact>,
    /// Per wanted range, in the order given: whether every place that may hold it was read.
    pub complete: Vec<bool>,
    /// The mark's position read up to.
    pub durable: Position,
    /// The mark's reset stamp: facts at or below a cut taken under another stamp may differ from the cut's.
    pub stamp: crate::mark::ResetStamp,
    /// Segments read for the lookup.
    pub segments_read: u64,
    /// Of those, the sealed segments read through their series batches (`format.md` A.8a).
    pub segments_listed: u64,
    /// Whether the lease was renewed when due ([`LogReader::keep_alive`]).
    pub lease_kept: bool,
    /// The facts found would have passed the byte budget ([`LogReader::lookup_within`]): `facts` is partial.
    pub overflowed: bool,
    /// The file ids of the segments listed up to the mark, ascending ([`LogReader::lookup_within`] only).
    pub listed: Vec<u64>,
}

/// What the facts of one lookup may take: the records the facts' vector has room for and each kept text, so that
/// its growth is counted before it happens; once passed, no further fact is kept.
#[derive(Debug)]
pub(super) struct Budget {
    room: std::cell::Cell<u64>,
    over: std::cell::Cell<bool>,
}

impl Budget {
    pub(super) fn new(bytes: u64) -> Self {
        Budget {
            room: std::cell::Cell::new(bytes),
            over: std::cell::Cell::new(false),
        }
    }

    pub(super) fn over(&self) -> bool {
        self.over.get()
    }

    fn charge(&self, b: u64) -> bool {
        if self.over.get() || b > self.room.get() {
            self.over.set(true);
            return false;
        }
        self.room.set(self.room.get() - b);
        true
    }

    /// Pushes `f` if the budget has room for it, and for the vector's growth first when it is full: room for the old
    /// buffer again and the new one, as both are held while it moves.
    fn push(&self, facts: &mut Vec<FoundFact>, f: FoundFact) {
        if facts.len() == facts.capacity() {
            let record = std::mem::size_of::<FoundFact>() as u64;
            let (old, more) = (facts.capacity() as u64, facts.capacity().max(1));
            if (old + more as u64).saturating_mul(record) > self.room.get() {
                self.over.set(true);
            }
            if !self.charge(more as u64 * record) {
                return;
            }
            facts.reserve_exact(more);
        }
        let text = match &f.row.value {
            crate::facts::Value::Text(s) => s.len() as u64,
            _ => 0,
        };
        if self.charge(text) {
            facts.push(f);
        }
    }
}

/// The most bytes a reader keeps for sealed segments' indexes and the maps of segments' batches together.
pub const LOOKUP_CACHE_BYTES: usize = 8 << 20;
/// The bytes of a segment a lookup holds at a time, unless one batch is longer.
pub const PIECE: u64 = 4 << 20;

/// What lookups have read of one segment: each complete batch's place, positions and range of event times, the
/// invalid regions met, and where a scan of what was appended since resumes. One record per batch.
#[derive(Clone, Debug, Default)]
struct SegmentMap {
    batches: Vec<Span>,
    /// Invalid regions met, by start and end offset.
    regions: Vec<(u64, u64)>,
    resume: Option<Resume>,
    /// The recovery entries met, by the index of their batch in `batches`, with their `after`: a lookup that reads
    /// the batches again voids at each what it took above its `after` from the batches before it, as a scan does
    /// (Q-831).
    recoveries: Vec<(usize, Position)>,
    /// Per series, by id, its facts in `batches` and their least and greatest `t`: an A.8 index of what is mapped,
    /// for [`LogReader::estimate`].
    tally: Vec<IndexRecord>,
    /// The file length, mark generation and mark segment at which a scan to the end of this segment, one before the
    /// mark's, reached the end. The writer does not write such a segment while the mark stays in the same generation
    /// and segment, so a lookup that finds all three unchanged has nothing new to scan.
    ended: Option<(u64, u32, u64)>,
    /// What follows its last batch where no seal reads. Whether positions are lost there is asked at every lookup:
    /// damage to the next segment may add some, and a start of another process may record them.
    end: Option<Unsealed>,
    /// The last region that ran to a mark.
    to_mark: Option<ToMark>,
}

impl SegmentMap {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.batches.len() * std::mem::size_of::<Span>()
            + self.regions.len() * 16
            + self.recoveries.len() * std::mem::size_of::<(usize, Position)>()
            + self.tally.len() * std::mem::size_of::<IndexRecord>()
    }
}

#[derive(Clone, Copy, Debug)]
struct Span {
    offset: u64,
    end: u64,
    generation: u32,
    first: u64,
    last: u64,
    /// The least and greatest event time of its facts; `(i64::MAX, i64::MIN)` without one.
    min_t: i64,
    max_t: i64,
    commit_time: i64,
    series: crate::content::Sole,
}

#[derive(Debug)]
struct Cached<T> {
    value: T,
    used: u64,
    bytes: usize,
}

/// The lookup's caches, by segment, least recently used first to go, and its part size.
#[derive(Debug)]
pub(super) struct Caches {
    index: HashMap<u64, Cached<SealIndex>>,
    maps: HashMap<u64, Cached<SegmentMap>>,
    /// Segments a lookup took a fact from: one gone with no record naming its removal makes every later lookup of
    /// this reader incomplete (Q-951, Q-1066).
    pub(super) stood: std::collections::BTreeSet<u64>,
    /// The segments the last lookup listed.
    listed: Option<Vec<u64>>,
    /// The mark's reset stamp and generation the maps were taken under.
    under: Option<(crate::mark::ResetStamp, u32)>,
    tick: u64,
    bytes: usize,
    /// [`LOOKUP_CACHE_BYTES`] and [`PIECE`]; other values in tests only.
    cap: usize,
    piece: u64,
    /// Sealed segments are read whole, their series batches unused, as before A.8a.
    #[cfg(test)]
    lists_off: bool,
    /// The most bytes held at any time, and the largest entry.
    #[cfg(test)]
    peak: (usize, usize),
}

impl Default for Caches {
    fn default() -> Self {
        Caches {
            index: HashMap::new(),
            maps: HashMap::new(),
            stood: std::collections::BTreeSet::new(),
            listed: None,
            under: None,
            tick: 0,
            bytes: 0,
            cap: LOOKUP_CACHE_BYTES,
            piece: PIECE,
            #[cfg(test)]
            lists_off: false,
            #[cfg(test)]
            peak: (0, 0),
        }
    }
}

impl Caches {
    /// Keeps the caches of listed segments only; returns whether a segment a lookup took a fact from is unlisted.
    pub(super) fn keep_listed(&mut self, listed: &HashSet<u64>) -> bool {
        let mut freed = 0;
        self.index.retain(|id, c| {
            let keep = listed.contains(id);
            if !keep {
                freed += c.bytes;
            }
            keep
        });
        self.maps.retain(|id, c| {
            let keep = listed.contains(id);
            if !keep {
                freed += c.bytes;
            }
            keep
        });
        self.bytes -= freed;
        !self.stood.iter().all(|id| listed.contains(id))
    }

    /// Drops the segment maps when the mark's reset stamp or generation differs from the last lookup's: a map taken
    /// under a mark whose update was later lost may pass over batches that are now different (Q-250, Q-1320).
    pub(super) fn keep_maps_under(&mut self, stamp: crate::mark::ResetStamp, generation: u32) {
        let now = Some((stamp, generation));
        if self.under != now {
            let freed: usize = self.maps.values().map(|c| c.bytes).sum();
            self.maps.clear();
            self.bytes -= freed;
            self.under = now;
        }
    }

    #[cfg(test)]
    pub(in crate::reader) fn maps_held(&self) -> usize {
        self.maps.len()
    }

    fn put_index(&mut self, file_id: u64, value: SealIndex) {
        self.tick += 1;
        let bytes = 64
            + value
                .as_ref()
                .map_or(0, |s| s.records.len() * std::mem::size_of::<IndexRecord>());
        self.bytes += bytes;
        if let Some(old) = self.index.insert(
            file_id,
            Cached {
                value,
                used: self.tick,
                bytes,
            },
        ) {
            self.bytes -= old.bytes;
        }
    }

    fn take_map(&mut self, file_id: u64) -> SegmentMap {
        match self.maps.remove(&file_id) {
            Some(c) => {
                self.bytes -= c.bytes;
                c.value
            }
            None => SegmentMap::default(),
        }
    }

    fn put_map(&mut self, file_id: u64, value: SegmentMap) {
        self.tick += 1;
        let bytes = value.bytes();
        self.bytes += bytes;
        #[cfg(test)]
        {
            self.peak = (self.peak.0.max(self.bytes), self.peak.1.max(bytes));
        }
        self.maps.insert(
            file_id,
            Cached {
                value,
                used: self.tick,
                bytes,
            },
        );
    }

    /// The last position of the mapped batches of a segment, up to the mark, whose commit time is at or before `at`;
    /// positions a later recovery entry of the segment voids are passed over, as they are given again to batches
    /// committed after it (Q-1064).
    pub(super) fn last_committed(&self, file_id: u64, at: i64, q: &Query<'_>) -> Option<Position> {
        let m = &self.maps.get(&file_id)?.value;
        m.batches
            .iter()
            .enumerate()
            .take_while(|(_, s)| !(s.generation == q.generation && s.last > q.last_sequence))
            .filter(|(_, s)| s.commit_time <= at)
            .filter_map(|(j, s)| {
                let kept = m
                    .recoveries
                    .iter()
                    .filter(|(k, after)| *k > j && after.generation == s.generation)
                    .map(|(_, after)| after.sequence)
                    .fold(s.last, u64::min);
                (kept >= s.first).then_some(Position {
                    generation: s.generation,
                    sequence: kept,
                })
            })
            .last()
    }

    /// Drops the least recently used entries until the caches hold at most [`LOOKUP_CACHE_BYTES`].
    pub(super) fn trim(&mut self) {
        if self.bytes <= self.cap {
            return;
        }
        let mut all: Vec<(u64, bool, u64)> = self
            .index
            .iter()
            .map(|(id, c)| (c.used, true, *id))
            .chain(self.maps.iter().map(|(id, c)| (c.used, false, *id)))
            .collect();
        all.sort_unstable();
        for (_, is_index, id) in all {
            if self.bytes <= self.cap {
                break;
            }
            let freed = if is_index {
                self.index.remove(&id).map_or(0, |c| c.bytes)
            } else {
                self.maps.remove(&id).map_or(0, |c| c.bytes)
            };
            self.bytes -= freed;
        }
    }

    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    #[cfg(test)]
    pub(super) fn peak(&self) -> (usize, usize) {
        self.peak
    }

    #[cfg(test)]
    pub(in crate::reader) fn forget_maps(&mut self) {
        for (_, c) in self.maps.drain() {
            self.bytes -= c.bytes;
        }
    }

    #[cfg(test)]
    pub(in crate::reader) fn lists_off(&mut self) {
        self.lists_off = true;
    }

    #[cfg(test)]
    pub(super) fn limit(&mut self, cap: usize, piece: u64) {
        self.cap = cap;
        self.piece = piece;
    }
}

#[cfg(test)]
thread_local! {
    /// Bytes of the buffers lookups on this thread allocated to read segments.
    pub(super) static BUFFER_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn buffer(len: usize) -> Vec<u8> {
    #[cfg(test)]
    BUFFER_BYTES.with(|c| c.set(c.get() + len as u64));
    vec![0u8; len]
}

/// A buffer of `len` bytes, zeroed lazily by the allocator, holding the segment's header and the bytes from `from` to
/// `to` at their file offsets, as the scanner reads them, or up to the file's end; only those bytes are touched.
fn part(f: &dyn crate::fs::FsFile, len: u64, from: u64, to: u64) -> Option<Vec<u8>> {
    let mut buf = buffer(usize::try_from(len).ok()?);
    let head = buf.len().min(HEADER_LEN);
    read_at_full(f, &mut buf[..head], 0).ok()?;
    let (a, z) = (usize::try_from(from).ok()?, usize::try_from(to).ok()?);
    if a < z {
        let got = read_at_full(f, buf.get_mut(a..z)?, from).ok()?;
        buf.truncate(a + got);
    }
    Some(buf)
}

/// `take` of the batch at `s`, read into a buffer of its own length and checked again alone; `None` if it no longer
/// reads as the same complete batch.
fn read_batch_at<R>(
    f: &dyn crate::fs::FsFile,
    id: &SegmentIdentity,
    s: &Span,
    take: impl FnOnce(&crate::batch::Batch<'_>) -> Option<R>,
) -> Option<R> {
    let mut buf = buffer(usize::try_from(s.end - s.offset).ok()?);
    if read_at_full(f, &mut buf, s.offset).ok()? != buf.len() {
        return None;
    }
    match read_batch_in_unjudged(
        &buf,
        s.offset,
        id,
        s.offset,
        s.end,
        s.first,
        Refusal::AtOnce,
    ) {
        BatchRead::Complete(b, _) if b.end() == s.end && b.commit.first_sequence == s.first => {
            take(&b)
        }
        _ => None,
    }
}

/// The segment's header as a scan reads it: `None` if it refuses the segment.
fn header(f: &dyn crate::fs::FsFile, id: &SegmentIdentity) -> Option<HeaderState> {
    let mut h = vec![0u8; HEADER_LEN];
    let got = read_at_full(f, &mut h, 0).ok()?;
    h.truncate(got);
    read_header(&h, id).ok()
}

/// What one segment's read is for: the wanted ranges by series, the mark, and the regions taken as lost.
pub(super) struct Query<'a> {
    pub(super) by_series: BySeries,
    pub(super) ranges: Vec<(i64, i64)>,
    pub(super) generation: u32,
    pub(super) last_sequence: u64,
    /// The file id of the mark's segment.
    pub(super) mark_file: u64,
    pub(super) lost: &'a dyn Fn(u64, u64, u64) -> bool,
    pub(super) budget: &'a Budget,
    /// Facts are kept above this position and at or below `upto` only.
    pub(super) above: Option<Position>,
    pub(super) upto: Option<Position>,
    /// Facts this holds are never kept (`spec.md` §8 Restore step 1; Q-8981).
    pub(super) aside: &'a crate::setaside::SetAside,
}

impl Query<'_> {
    fn may_hold(&self, s: &Span) -> bool {
        let pos = |sequence| Position {
            generation: s.generation,
            sequence,
        };
        self.ranges
            .iter()
            .any(|(a, z)| *a <= s.max_t && s.min_t <= *z)
            && self.above.is_none_or(|a| pos(s.last) > a)
            && self.upto.is_none_or(|u| pos(s.first) <= u)
    }

    /// Whether a batch of facts of `series` may hold a wanted fact.
    fn may_hold_series(&self, series: crate::content::Sole) -> bool {
        match series {
            crate::content::Sole::None => false,
            crate::content::Sole::One(id) => self.by_series.has(id),
            crate::content::Sole::Several => true,
        }
    }

    /// Keeps the wanted facts of a complete batch whose bodies were checked, within the budget, counting every fact
    /// in `tally` if given; `None` if a body does not decode.
    fn take(
        &self,
        b: &crate::batch::Batch<'_>,
        facts: &mut Vec<FoundFact>,
        tally: Option<&mut Vec<IndexRecord>>,
    ) -> Option<Taken> {
        let g = b.commit.generation;
        let tally = tally.map(std::cell::RefCell::new);
        let wants = |series: u32, t: i64| {
            if let Some(c) = &tally {
                note(&mut c.borrow_mut(), series, t);
            }
            self.by_series.wants(series, t)
        };
        let mut keep = |sequence: u64, received_at: i64, row: FactRow| {
            let position = Position {
                generation: g,
                sequence,
            };
            if self.above.is_none_or(|a| position > a)
                && self.upto.is_none_or(|u| position <= u)
                && !self.aside.holds((g, sequence))
            {
                self.budget.push(
                    facts,
                    FoundFact {
                        position,
                        received_at,
                        row,
                    },
                );
            }
        };
        BatchContent::take_wanted(b, &wants, &mut keep).ok()
    }
}

/// The `end` of a region offered to `lost` again because no batch lies above it in its segment.
pub const TAIL: u64 = u64::MAX;

impl LogReader {
    /// The facts in the `wanted` ranges in the local log up to the durable mark. `lost(file_id, start, end)` names
    /// the invalid regions whose positions the caller takes as lost (`spec.md` §3 Recovery rule 2), and a region it
    /// refuses that runs to the segment's end is offered again with `end` [`TAIL`]; any other region
    /// in a segment that may hold a range, and any segment that cannot be read, leaves that range incomplete. Fails
    /// only when the mark or the segment listing cannot be read.
    pub fn lookup(
        &mut self,
        wanted: &[Wanted],
        lost: &dyn Fn(u64, u64, u64) -> bool,
    ) -> Result<Lookup, ReaderError> {
        self.lookup_within(wanted, lost, Within::default())
    }

    /// [`LogReader::lookup`] within `within`: a lookup that would keep more than its budget stops and says so in
    /// [`Lookup::overflowed`], its facts partial.
    pub fn lookup_within(
        &mut self,
        wanted: &[Wanted],
        lost: &dyn Fn(u64, u64, u64) -> bool,
        within: Within,
    ) -> Result<Lookup, ReaderError> {
        let (mut out, planned) = self.lookup_planned(wanted, lost, within)?;
        let ran = planned.run(&mut out);
        self.finish_planned(&mut out, &planned, ran, lost)?;
        Ok(out)
    }

    /// [`LogReader::lookup_within`] but for the sealed segments it reads through their series batches (A.8a), which
    /// are left to [`Planned::run`], which needs no access to the reader and may run without the lookups' lock;
    /// [`LogReader::finish_planned`] then ends the lookup.
    pub fn lookup_planned(
        &mut self,
        wanted: &[Wanted],
        lost: &dyn Fn(u64, u64, u64) -> bool,
        within: Within,
    ) -> Result<(Lookup, Planned), ReaderError> {
        let budget = Budget::new(within.budget);
        let mark = self.read_mark()?;
        self.caches.keep_maps_under(mark.stamp, mark.generation);
        // The lease's renewal is apart from the read: a failure to write it makes no range incomplete.
        let lease_kept = self.keep_alive().is_ok();
        let mut out = Lookup {
            facts: Vec::new(),
            complete: vec![true; wanted.len()],
            lease_kept,
            durable: Position {
                generation: mark.generation,
                sequence: mark.last_sequence,
            },
            stamp: mark.stamp,
            segments_read: 0,
            segments_listed: 0,
            overflowed: false,
            listed: Vec::new(),
        };
        if wanted.is_empty() {
            return Ok((out, self.planned_empty(budget)));
        }
        if within.expect > 0 {
            let record = std::mem::size_of::<FoundFact>() as u64;
            let n = within.expect.min(within.budget / record);
            if budget.charge(n * record) {
                out.facts.reserve_exact(usize::try_from(n).unwrap_or(0));
            }
        }
        let mut names = self.listing_to(&mark)?;
        match self.fill_to_mark(&mut names, &mark) {
            Ok(()) => {}
            Err(ReaderError::SegmentMissing { file_id }) => {
                if let e @ ReaderError::Released { .. } =
                    self.missing_or_released(file_id, mark.generation)
                {
                    return Err(e);
                }
                out.complete.fill(false);
                return Ok((out, self.planned_empty(budget)));
            }
            Err(e) => return Err(e),
        }
        if let Some(past) = self.past {
            names.retain(|n| (n.generation, n.file_id) > past);
        }
        self.without_copies(&mut names, mark.file_id);
        let listed: HashSet<u64> = names.iter().map(|n| n.file_id).collect();
        out.listed = names.iter().map(|n| n.file_id).collect();
        self.caches.listed = Some(out.listed.clone());
        if self.caches.keep_listed(&listed) && self.unreleased_gone(&listed, mark.generation) {
            out.complete.fill(false);
            return Ok((out, self.planned_empty(budget)));
        }
        let mut jobs = Vec::new();
        let mut all = names.clone();
        let mut copies = HashSet::new();
        for (k, mut name) in names.into_iter().enumerate() {
            if name.sealed && !self.caches.index.contains_key(&name.file_id) {
                let index = match self.meet(&mut name, mark.file_id, |n| self.read_seal_index(n))? {
                    Met::Read(s) => Some(s),
                    Met::Unreadable => None,
                    Met::Copy => {
                        copies.insert(name.file_id);
                        continue;
                    }
                };
                all[k] = name;
                self.caches.put_index(name.file_id, index);
            }
            let candidates: Vec<usize> = match self.caches.index.get_mut(&name.file_id) {
                Some(c) if name.sealed => {
                    self.caches.tick += 1;
                    c.used = self.caches.tick;
                    (0..wanted.len())
                        .filter(|&i| {
                            let w = &wanted[i];
                            c.value.as_ref().map(|s| &s.records).is_none_or(|recs| {
                                recs.binary_search_by_key(&w.series_id, |r| r.series_id)
                                    .is_ok_and(|k| recs[k].min_t <= w.to && w.from <= recs[k].max_t)
                            })
                        })
                        .collect()
                }
                _ => (0..wanted.len()).collect(),
            };
            if candidates.is_empty() {
                continue;
            }
            let limit = if name.file_id == mark.file_id {
                ScanLimit::Mark(mark.offset)
            } else {
                ScanLimit::End
            };
            let mut by_series: BTreeMap<u32, Vec<(i64, i64)>> = BTreeMap::new();
            for &i in &candidates {
                let w = &wanted[i];
                by_series
                    .entry(w.series_id)
                    .or_default()
                    .push((w.from, w.to));
            }
            let aside = self.cfg.set_aside.clone();
            let query = Query {
                by_series: BySeries::new(by_series),
                ranges: candidates
                    .iter()
                    .map(|&i| (wanted[i].from, wanted[i].to))
                    .collect(),
                generation: mark.generation,
                last_sequence: mark.last_sequence,
                mark_file: mark.file_id,
                lost,
                budget: &budget,
                above: within.above,
                upto: within.upto,
                aside: &aside,
            };
            let before = out.facts.len();
            if matches!(limit, ScanLimit::End)
                && let Some(job) = self.listed_job(name, &candidates, wanted)
            {
                jobs.push(job);
                out.segments_read += 1;
                self.caches.trim();
                continue;
            }
            let read = self.lookup_segment(name, limit, &query, &mut out.facts);

            out.segments_read += 1;
            if out.facts.len() > before {
                self.caches.stood.insert(name.file_id);
            }
            if !read {
                self.released_under(name)?;
                for i in candidates {
                    out.complete[i] = false;
                }
            }
            if budget.over() {
                out.overflowed = true;
                self.caches.trim();
                break;
            }
            // After each segment, so that a lookup over many segments holds at most the bound too.
            self.caches.trim();
        }
        if !copies.is_empty() {
            all.retain(|n| !copies.contains(&n.file_id));
            out.listed.retain(|id| !copies.contains(id));
            self.caches.listed = Some(out.listed.clone());
        }
        // RC-8, after the seal indexes are read (their trailers give each sealed segment's last sequence): a hole
        // between two segments no recorded loss covers leaves every range incomplete, and so does the end of an earlier
        // generation in no segment (Q-13639).
        let missed = match self.range_hole(&all, lost) {
            Ok(None) => self.ends_missing(&all, &mark, lost),
            hole => hole.map(|h| h.is_some()),
        };
        match missed {
            Ok(false) => {}
            Ok(true) => out.complete.fill(false),
            Err(ReaderError::SegmentMissing { file_id }) => {
                if let e @ ReaderError::Released { .. } =
                    self.missing_or_released(file_id, mark.generation)
                {
                    return Err(e);
                }
                out.complete.fill(false);
            }
            Err(e) => return Err(e),
        }
        let planned = Planned {
            jobs,
            fs: self.cfg.fs.clone(),
            log_dir: self.log_dir.clone(),
            piece: self.caches.piece,
            budget,
            generation: mark.generation,
            mark_file: mark.file_id,
            last_sequence: mark.last_sequence,
            above: within.above,
            upto: within.upto,
            aside: self.cfg.set_aside.clone(),
        };
        Ok((out, planned))
    }

    /// Reads one segment for `query`; returns whether every batch that may hold a wanted fact was read and only lost
    /// regions were met. Batches a lookup has read before are read again only when their event times may hold a
    /// wanted key ([`SegmentMap`]); batches appended since are scanned a part at a time and added to the map.
    pub(super) fn lookup_segment(
        &mut self,
        name: SegmentName,
        limit: ScanLimit,
        query: &Query<'_>,
        facts: &mut Vec<FoundFact>,
    ) -> bool {
        let file_id = name.file_id;
        let Ok(Some((n, f))) = self.open_segment(name) else {
            return false;
        };
        let len = match limit {
            ScanLimit::Mark(m) => m.max(HEADER_LEN as u64),
            ScanLimit::End => match f.len() {
                Ok(l) => l,
                Err(_) => return false,
            },
        };
        if len > super::MAX_SEGMENT_FILE {
            return false;
        }
        let id = SegmentIdentity {
            store_id: self.store_id,
            file_id,
            generation: n.generation,
        };
        let first = facts.len();
        let mut map = self.caches.take_map(file_id);
        if map.resume.is_some_and(|r| r.offset > len) {
            map = SegmentMap::default();
        }
        let mut stale = map.batches.iter().any(|s| query.may_hold(s)) && header(&*f, &id).is_none();
        let mut recoveries = map.recoveries.iter().peekable();
        // In file order, as a scan takes them: it stops at the first batch above the mark's last position.
        for (k, s) in map.batches.iter().enumerate() {
            if stale || (s.generation == query.generation && s.last > query.last_sequence) {
                break;
            }
            if let Some((_, after)) = recoveries.next_if(|(at, _)| *at == k) {
                void_above(facts, first, *after);
                continue;
            }
            if !query.may_hold(s) || !query.may_hold_series(s.series) {
                continue;
            }
            let at = facts.len();
            if read_batch_at(&*f, &id, s, |b| query.take(b, facts, None)).is_none() {
                facts.truncate(at);
                stale = true;
            }
        }
        if stale {
            facts.truncate(first);
            map = SegmentMap::default();
        }
        let key = (len, query.generation, query.mark_file);
        let settled = matches!(limit, ScanLimit::End) && file_id < query.mark_file;
        let mut read = if settled && map.ended == Some(key) {
            Some(map.end.take().map_or(Reached::Limit, Reached::Unsealed))
        } else {
            (map.ended, map.end) = (None, None);
            scan_new(
                &*f,
                &id,
                len,
                limit,
                self.caches.piece,
                query,
                &mut map,
                first,
                facts,
            )
        };
        let until = Until {
            generation: query.generation,
            file_id: query.mark_file,
            last_sequence: query.last_sequence,
        };
        let mut lost_ends = [None; 2];
        if let Some(Reached::Unsealed(tail)) = read
            && until.is_past(n)
        {
            // Kept whatever the answer: the next lookup asks again.
            map.end = Some(tail);
            match self.tail_lost(n, Some(tail), &until, map.to_mark) {
                Ok(lost) => lost_ends[0] = lost,
                Err(_) => read = None,
            }
        }
        // A pass may give a loss at the head of `n` at the end of an earlier segment, which this lookup may have taken
        // from what it kept of it.
        if map.regions.iter().any(|r| r.0 == HEADER_LEN as u64) {
            match self.tail_lost(n, None, &until, None) {
                Ok(lost) => lost_ends[1] = lost,
                Err(_) => read = None,
            }
        }
        if settled && matches!(read, Some(Reached::Limit | Reached::Unsealed(_))) {
            map.ended = Some(key);
        }
        let whole = read.is_some()
            && lost_ends
                .iter()
                .flatten()
                .all(|&(f, a, z)| (query.lost)(f, a, z) || (query.lost)(f, a, TAIL))
            && map.regions.iter().all(|&(a, z)| {
                (query.lost)(file_id, a, z) || (z >= len && (query.lost)(file_id, a, TAIL))
            });
        self.caches.put_map(file_id, map);
        whole
    }
}

mod append;
mod estimate;
mod listed;
mod seal;
mod wanted;
use append::{Reached, scan_new, void_above};
use estimate::note;
pub use listed::{Planned, Ran};
use seal::SealIndex;
pub(super) use seal::trailer_of;
pub(in crate::reader) use wanted::BySeries;
