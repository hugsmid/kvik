//! A point lookup in the local log: the facts of given series at given event times, read up to the durable mark
//! through the segment indexes of sealed segments (`format.md` A.8) and a scan of every other segment.
//!
//! A lookup reads what a refresh would accept (the reader rules of the module documentation): the mark read again
//! first, the mark's segment only below its offset, no batch above the mark's last position, and a recovery entry
//! voiding what precedes it in its segment above its `after`. It never moves what [`LogReader::refresh`] has taken.
//! Damage is never read as absence: a range is reported complete only if every segment that may hold it was read
//! and every invalid region met in such a segment is one the caller knows to be lost.
//!
//! A summary of the sealed segments chooses which of them a lookup reads, built at the first lookup and extended by the
//! segments sealed since, so that a later one lists and opens only those and the ones chosen. Below the positions a lookup
//! asks for it opens one sealed segment, whatever their number, and passes over what is missing there (Q-13723, Q-13724).
//!
//! Memory: the summary, sealed segments' indexes and the maps of segments' batches, the last two least recently used
//! first to go, are kept within [`LOOKUP_CACHE_BYTES`] together, also during one lookup; a segment is read a part of
//! [`PIECE`] bytes at a time (more only for a batch longer than that), and each batch read again, or appended since, is
//! read into a buffer of its own length.

use std::collections::BTreeMap;

use super::files::read_at_full;
use super::hole::{LookupHole, Scanned};
use super::lost_tail::{ToMark, Unsealed, Until};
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
    /// The position facts are kept above: the segments below the newest sealed one that ends at or below it are not
    /// read, and a hole that ends at or below it leaves no range incomplete.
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
    /// The file ids of the segments up to the mark this reader knows of, ascending ([`LogReader::lookup_within`] only).
    #[cfg(test)]
    pub(super) listed: Vec<u64>,
    /// The epoch of the record that released segments whose positions the lookup's bounds admit, though their facts are
    /// not here ([`LogReader::lookup_within`] only): a cut below it is to expire (Q-12937).
    pub released: Option<u64>,
    /// How many segments this reader has found gone with no record of it, or may have passed over
    /// ([`LogReader::lookup_within`] only): two lookups that answer one read must agree on it (Q-12936).
    pub vanished: u64,
    /// A hole met in the log, for the caller to have it examined; it is told also where `complete` holds, as the caller
    /// holds its positions lost.
    pub hole: Option<LookupHole>,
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

/// The most bytes a reader keeps for the summary of sealed segments, their indexes and the maps of segments' batches
/// together.
pub const LOOKUP_CACHE_BYTES: usize = 8 << 20;
/// The bytes of a segment a lookup holds at a time, unless one batch is longer.
pub const PIECE: u64 = 4 << 20;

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
    /// The file id of the mark's segment; 0 in a restored store before its first commit.
    pub(super) mark_file: u64,
    /// Where the segment's batches ended when its read was planned, if it was apart from the reader.
    pub(super) planned_end: Option<u64>,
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

/// What a lookup's read of one segment came to.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct SegmentRead {
    /// Every batch that may hold a wanted fact was read, and only lost regions were met.
    pub(super) whole: bool,
    /// The sealed segment, if it ends elsewhere than when the reader last knew it: the positions from its new end to
    /// the next segment are for the caller to judge ([`LogReader::end_explained`]).
    pub(super) moved: Option<SegmentName>,
}

/// The `end` of a region offered to `lost` again because no batch lies above it in its segment.
pub const TAIL: u64 = u64::MAX;

impl LogReader {
    /// Has the next lookup scan again the segments added to `whole` since the last call: a list that only grows, of
    /// those that a device read found whole. A lookup that passed a region over keeps it, and would not see that its
    /// bytes read whole since (Q-10420).
    pub fn scan_again(&mut self, whole: &[u64]) {
        for &file_id in whole.get(self.caches.whole_seen..).unwrap_or_default() {
            self.caches.take_map(file_id);
        }
        self.caches.whole_seen = whole.len();
    }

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

    /// Reads one segment for `query`. Batches a lookup has read before are read again only when their event times may
    /// hold a wanted key ([`SegmentMap`]); batches appended since are scanned a part at a time and added to the map. The
    /// map of a sealed segment that ends elsewhere now is dropped, and the segment mapped afresh (Q-13152).
    pub(super) fn lookup_segment(
        &mut self,
        name: SegmentName,
        limit: ScanLimit,
        query: &Query<'_>,
        facts: &mut Vec<FoundFact>,
    ) -> SegmentRead {
        let file_id = name.file_id;
        let Ok(Some((n, f))) = self.open_segment(name) else {
            return SegmentRead::default();
        };
        let len = match limit {
            ScanLimit::Mark(m) => m.max(HEADER_LEN as u64),
            ScanLimit::End => match f.len() {
                Ok(l) => l,
                Err(_) => return SegmentRead::default(),
            },
        };
        if len > super::MAX_SEGMENT_FILE {
            return SegmentRead::default();
        }
        let id = SegmentIdentity {
            store_id: self.store_id,
            file_id,
            generation: n.generation,
        };
        let first = facts.len();
        let mut map = self.caches.take_map(file_id);
        // No segment of an older generation is written, whatever its id (a restored store).
        let before_mark =
            query.mark_file == 0 || file_id < query.mark_file || n.generation < query.generation;
        let settled = matches!(limit, ScanLimit::End) && before_mark;
        let key = Ended {
            len,
            sealed: n.sealed,
            generation: query.generation,
            mark_file: query.mark_file,
        };
        let shorter = map.resume.is_some_and(|r| {
            r.offset > len
                || settled
                    && n.sealed
                    && match map.ended {
                        Some(e) if e.sealed => e.len != len,
                        // Taken before it was sealed: a seal that kept every batch starts at or past it (Q-13452).
                        _ => seal_start(&*f).is_none_or(|start| r.offset > start),
                    }
        });
        if shorter {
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
        let fresh = map.resume.is_none();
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
        // Whatever is told of the losses there: the next lookup scans no more of it.
        let ended = settled && matches!(read, Some(Reached::Limit | Reached::Unsealed(_)));
        map.ended = ended.then_some(key);
        let mut lost_ends = [None; 2];
        if let Some(Reached::Unsealed(tail)) = read
            && until.is_past(n)
        {
            // Kept whatever the answer: the next lookup asks again.
            map.end = Some(tail);
            match self.tail_lost_now(n, Some(tail), &until, map.to_mark) {
                Ok(lost) => lost_ends[0] = lost,
                Err(_) => read = None,
            }
        }
        // A pass may give a loss at the head of `n` at the end of an earlier segment, which this lookup may have taken
        // from what it kept of it.
        if map.regions.iter().any(|r| r.0 == HEADER_LEN as u64) {
            match self.tail_lost_now(n, None, &until, None) {
                Ok(lost) => lost_ends[1] = lost,
                Err(_) => read = None,
            }
        }
        let mut moved = shorter;
        // Where no seal reads, `tail_lost` judges what is missing up to the next segment.
        if settled && matches!(read, Some(Reached::Limit)) {
            let held = self.caches.index.get(&file_id);
            let end = held.and_then(|c| Some(c.value.as_ref()?.batch_bytes + HEADER_LEN as u64));
            let elsewhere = |end: u64| map.resume.is_none_or(|r| r.offset != end);
            moved |= fresh && end.is_some_and(elsewhere);
            // Another lookup may have mapped it afresh since, or its index be gone (Q-13455).
            moved |= query.planned_end.is_some_and(elsewhere);
        }
        let held = |(f, a, z)| (query.lost)(f, a, z) || (query.lost)(f, a, TAIL);
        let sealed_at_end = || {
            let index = self.caches.index.get(&file_id);
            !moved && index.is_some_and(|c| c.value.is_some())
                || n.sealed && trailer_of(&*f).is_some()
        };
        if ended && (map.end.is_some() || !sealed_at_end()) {
            let own = map.batches.iter().rfind(|b| b.generation == n.generation);
            let region = map.regions.last().copied();
            let region = region.filter(|r| own.is_none_or(|b| r.0 >= b.end));
            let tail = lost_ends[0].or(region.map(|(a, z)| (file_id, a, z)));
            // Where no segment above it reads, what follows its last batch is lost with the region in the mark's (§3
            // Recovery rule 2), though this reader may know from before where the next one began.
            let head = HEADER_LEN as u64;
            let with_marks = lost_ends[0].is_none()
                && map.end.is_some()
                && n.generation == query.generation
                && (query.lost)(query.mark_file, head, head + 1);
            self.note_end(n, &*f, &map, tail.is_some_and(held) || with_marks);
        }
        let moved = Some(n).filter(|n| moved && settled && n.sealed);
        let whole = read.is_some()
            && lost_ends.iter().flatten().all(|&l| held(l))
            && map.regions.iter().all(|&(a, z)| {
                (query.lost)(file_id, a, z) || (z >= len && (query.lost)(file_id, a, TAIL))
            });
        self.caches.put_map(file_id, map);
        if let Some(n) = moved {
            self.end_moved(n);
        }
        SegmentRead { whole, moved }
    }
}

mod append;
mod as_of;
mod caches;
mod ends;
mod estimate;
mod floor;
mod gaps;
mod listed;
mod plan;
mod seal;
mod slots;
mod wanted;
mod whole;
use append::{Reached, scan_new, void_above};
pub(super) use caches::Caches;
use caches::{Cached, Ended, SegmentMap, Span};
use estimate::note;
#[cfg(test)]
pub(in crate::reader) use floor::Floor;
use listed::Listed;
pub use listed::{Planned, Ran};
pub(super) use seal::trailer_of;
use seal::{SealIndex, of, seal_start};
pub(super) use slots::TRIED;
pub(in crate::reader) use wanted::BySeries;
pub use whole::WholeBatch;
