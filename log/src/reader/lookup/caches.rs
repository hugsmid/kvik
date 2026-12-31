//! What lookups keep of the segments they have read: the summary of the sealed ones, and, least recently used first to
//! go, sealed segments' indexes and the maps of segments' batches.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::plan::meets;
use super::slots::{Slots, TRIED};
use super::*;
use crate::reader::spans::{Pushed, SPANS_BYTES, Sealed as Summarised, SealedSpans};

/// What lookups have read of one segment: each complete batch's place, positions and range of event times, the
/// invalid regions met, and where a scan of what was appended since resumes. One record per batch.
#[derive(Clone, Debug, Default)]
pub(super) struct SegmentMap {
    pub(super) batches: Vec<Span>,
    /// Invalid regions met, by start and end offset.
    pub(super) regions: Vec<(u64, u64)>,
    pub(super) resume: Option<Resume>,
    /// The recovery entries met, by the index of their batch in `batches`, with their `after`: a lookup that reads
    /// the batches again voids at each what it took above its `after` from the batches before it, as a scan does
    /// (Q-831).
    pub(super) recoveries: Vec<(usize, Position)>,
    /// Per series, by id, its facts in `batches` and their least and greatest `t`: an A.8 index of what is mapped,
    /// for [`LogReader::estimate`].
    pub(super) tally: Vec<IndexRecord>,
    /// Where a scan to the end of this segment, one before the mark's, reached it: a lookup that finds it unchanged has
    /// nothing new to scan.
    pub(super) ended: Option<Ended>,
    /// What follows its last batch where no seal reads. Whether positions are lost there is asked at every lookup:
    /// damage to the next segment may add some, and a start of another process may record them.
    pub(super) end: Option<Unsealed>,
    /// The last region that ran to a mark.
    pub(super) to_mark: Option<ToMark>,
}

/// The end of a segment before the mark's. The writer writes no such segment while the mark stays in its generation
/// and segment, but a sealed file may be replaced under its name by one without its last batches, which is shorter
/// (Q-13152), and an unsealed one be sealed at the length it had.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ended {
    pub(super) len: u64,
    /// Whether it was read under its sealed name.
    pub(super) sealed: bool,
    /// The mark's generation and segment.
    pub(super) generation: u32,
    pub(super) mark_file: u64,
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
pub(super) struct Span {
    pub(super) offset: u64,
    pub(super) end: u64,
    pub(super) generation: u32,
    pub(super) first: u64,
    pub(super) last: u64,
    /// The least and greatest event time of its facts; `(i64::MAX, i64::MIN)` without one.
    pub(super) min_t: i64,
    pub(super) max_t: i64,
    pub(super) commit_time: i64,
    pub(super) series: crate::content::Sole,
}

#[derive(Debug)]
pub(super) struct Cached<T> {
    pub(super) value: T,
    pub(super) used: u64,
    pub(super) bytes: usize,
}

/// The lookup's caches, by segment, least recently used first to go, and its part size.
#[derive(Debug)]
pub(in crate::reader) struct Caches {
    pub(super) index: HashMap<u64, Cached<SealIndex>>,
    pub(super) maps: HashMap<u64, Cached<SegmentMap>>,
    /// Segments, by generation and file id, whose slot was forgotten with no record of why, until the summary holds them
    /// again: one that is back is a segment it lacks (Q-13864). The highest [`TRIED`], as far as they are too many.
    pub(in crate::reader) away: std::collections::BTreeSet<(u32, u64)>,
    /// The one of them tried last.
    pub(in crate::reader) away_after: (u32, u64),
    /// Those found there, for the next build: a listing that misses one would have it found, and all built, each time.
    pub(super) back: Vec<SegmentName>,
    /// Segments a lookup took a fact from: one gone with no record naming its removal, nor losses over all of it
    /// (Q-13151), makes every later lookup of this reader that may need it incomplete (Q-951, Q-1066). By file id, each
    /// with its generation.
    pub(in crate::reader) stood: BTreeMap<u64, u32>,
    /// The segments the last completed plan read past the summary, or all it listed without one; `None` since a plan
    /// that failed.
    pub(super) listed: Option<Vec<u64>>,
    /// Those of earlier plans' `listed` below the floor of every plan since: one gone is counted by a plan that goes as
    /// low (Q-13723).
    pub(super) passed: Vec<u64>,
    /// The summary, once built, and whether the last plan was made with it.
    pub(super) slots: Option<Slots>,
    pub(super) by_slots: bool,
    /// The segments of the summary dropped last, until another is built: those that one lacks are `away`.
    pub(super) before: Option<SealedSpans>,
    /// The summary did not fit in its bytes: lookups walk every index until the stamp or the generation changes
    /// (Q-12829).
    pub(in crate::reader) given_up: bool,
    /// How many segments vanished with no record of it, as far as this reader noticed (Q-12936).
    pub(super) vanished: u64,
    /// The mark's reset stamp and generation the maps and the summary were taken under.
    pub(super) under: Option<(crate::mark::ResetStamp, u32)>,
    /// How much of [`LogReader::scan_again`]'s list the maps have followed.
    pub(super) whole_seen: usize,
    pub(super) tick: u64,
    pub(super) bytes: usize,
    /// What [`SPANS_BYTES`] leaves of [`LOOKUP_CACHE_BYTES`], [`SPANS_BYTES`] and [`PIECE`]; other values in tests
    /// only.
    pub(super) cap: usize,
    pub(super) spans_cap: usize,
    pub(super) piece: u64,
    /// Sealed segments are read whole, their series batches unused, as before A.8a.
    #[cfg(test)]
    pub(super) lists_off: bool,
    /// Lookups walk every index, as before the summary.
    #[cfg(test)]
    pub(super) spans_off: bool,
    /// The slots of a block of the summary at first, if not as many as usual.
    #[cfg(test)]
    pub(super) block_len: Option<u32>,
    /// The most bytes held at any time, and the largest entry.
    #[cfg(test)]
    pub(super) peak: (usize, usize),
    /// The most bytes held at any time, the summary and the room its changes take included.
    #[cfg(test)]
    pub(super) held_peak: usize,
}

impl Default for Caches {
    fn default() -> Self {
        Caches {
            index: HashMap::new(),
            maps: HashMap::new(),
            away: std::collections::BTreeSet::new(),
            away_after: (0, 0),
            back: Vec::new(),
            stood: BTreeMap::new(),
            listed: None,
            passed: Vec::new(),
            slots: None,
            before: None,
            by_slots: false,
            given_up: false,
            vanished: 0,
            under: None,
            whole_seen: 0,
            tick: 0,
            bytes: 0,
            cap: LOOKUP_CACHE_BYTES - SPANS_BYTES,
            spans_cap: SPANS_BYTES,
            piece: PIECE,
            #[cfg(test)]
            lists_off: false,
            #[cfg(test)]
            spans_off: false,
            #[cfg(test)]
            block_len: None,
            #[cfg(test)]
            peak: (0, 0),
            #[cfg(test)]
            held_peak: 0,
        }
    }
}

impl Caches {
    /// The segments a lookup took a fact from that are not in `listed`.
    pub(in crate::reader) fn stood_beside(&self, listed: &HashSet<u64>) -> Vec<u64> {
        self.stood
            .keys()
            .copied()
            .filter(|id| !listed.contains(id))
            .collect()
    }

    /// Keeps the caches of listed segments only; returns whether a segment a lookup took a fact from is unlisted.
    pub(in crate::reader) fn keep_listed(&mut self, listed: &HashSet<u64>) -> bool {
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
        !self.stood.keys().copied().all(|id| listed.contains(&id))
    }

    /// Drops the segment maps and the summary when the mark's reset stamp or generation differs from the last lookup's:
    /// a map taken under a mark whose update was later lost may pass over batches that are now different (Q-250,
    /// Q-1320), and a summary, segments that are.
    pub(in crate::reader) fn keep_maps_under(
        &mut self,
        stamp: crate::mark::ResetStamp,
        generation: u32,
    ) {
        let now = Some((stamp, generation));
        if self.under != now {
            let freed: usize = self.maps.values().map(|c| c.bytes).sum();
            self.maps.clear();
            self.bytes -= freed;
            (self.slots, self.before) = (None, None);
            self.given_up = false;
            self.under = now;
        }
    }

    #[cfg(test)]
    pub(in crate::reader) fn maps_held(&self) -> usize {
        self.maps.len()
    }

    pub(super) fn put_index(&mut self, file_id: u64, value: SealIndex) {
        self.tick += 1;
        let bytes = 64
            + value
                .as_ref()
                .map_or(0, |s| s.records.len() * std::mem::size_of::<IndexRecord>());
        self.fit(bytes);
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
        self.note_held(0);
    }

    pub(super) fn drop_index(&mut self, file_id: u64) {
        self.take_index(file_id);
    }

    /// Takes out the index held of a sealed segment.
    pub(super) fn take_index(&mut self, file_id: u64) -> Option<SealIndex> {
        let c = self.index.remove(&file_id)?;
        self.bytes -= c.bytes;
        Some(c.value)
    }

    /// Which of `wanted` the segment may hold by the index held of it, by their place.
    pub(super) fn may_hold(&self, file_id: u64, wanted: &[Wanted]) -> Vec<usize> {
        let of = self.index.get(&file_id).and_then(|c| c.value.as_ref());
        (0..wanted.len())
            .filter(|&i| of.is_none_or(|s| meets(s, &wanted[i])))
            .collect()
    }

    /// Whether the index held of a sealed segment says that it holds nothing `wanted`; asking counts as a use of it.
    pub(super) fn rules_out(&mut self, file_id: u64, wanted: &[Wanted]) -> bool {
        let Some(c) = self.index.get_mut(&file_id) else {
            return false;
        };
        self.tick += 1;
        c.used = self.tick;
        let s = c.value.as_ref();
        s.is_some_and(|s| !wanted.iter().any(|w| meets(s, w)))
    }

    pub(super) fn take_map(&mut self, file_id: u64) -> SegmentMap {
        match self.maps.remove(&file_id) {
            Some(c) => {
                self.bytes -= c.bytes;
                c.value
            }
            None => SegmentMap::default(),
        }
    }

    pub(super) fn put_map(&mut self, file_id: u64, value: SegmentMap) {
        self.tick += 1;
        let bytes = value.bytes();
        self.fit(bytes);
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
        self.note_held(0);
    }

    /// The mapped batches of a segment up to the mark, in file order, each with the last of its positions that stands:
    /// positions a later recovery entry of the segment voids are passed over, as they are given again to batches
    /// committed after it (Q-1064).
    pub(super) fn standing<'a>(
        &'a self,
        file_id: u64,
        q: &Query<'_>,
    ) -> impl Iterator<Item = (&'a Span, u64)> + use<'a> {
        let (generation, last_sequence) = (q.generation, q.last_sequence);
        let map = self.maps.get(&file_id).map(|c| &c.value);
        let (batches, recoveries) =
            map.map_or((&[][..], &[][..]), |m| (&m.batches[..], &m.recoveries[..]));
        let above = |s: &Span| s.generation == generation && s.last > last_sequence;
        let end = batches.iter().position(above).unwrap_or(batches.len());
        batches[..end].iter().enumerate().filter_map(|(j, s)| {
            let kept = recoveries
                .iter()
                .filter(|(k, after)| *k > j && after.generation == s.generation)
                .map(|(_, after)| after.sequence)
                .fold(s.last, u64::min);
            (kept >= s.first).then_some((s, kept))
        })
    }

    /// The last position of the mapped batches of a segment, up to the mark, whose commit time is at or before `at`.
    pub(in crate::reader) fn last_committed(
        &self,
        file_id: u64,
        at: i64,
        q: &Query<'_>,
    ) -> Option<Position> {
        self.standing(file_id, q)
            .filter(|(s, _)| s.commit_time <= at)
            .map(|(s, sequence)| Position {
                generation: s.generation,
                sequence,
            })
            .last()
    }

    /// Drops the least recently used entries once they hold more than their bytes.
    pub(in crate::reader) fn trim(&mut self) {
        self.keep_within(self.cap);
    }

    /// Makes room for an entry of `bytes`; one longer than all the room goes at the next [`Caches::trim`].
    fn fit(&mut self, bytes: usize) {
        self.keep_within(self.cap.saturating_sub(bytes));
    }

    /// Past `cap`, drops the least recently used entries down to seven eighths of it: they are sorted once for many.
    fn keep_within(&mut self, cap: usize) {
        if self.bytes <= cap {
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
            if self.bytes <= cap - cap / 8 {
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

    /// Drops what is kept of one segment.
    pub(in crate::reader) fn drop_segment(&mut self, file_id: u64) {
        self.drop_index(file_id);
        self.bytes -= self.maps.remove(&file_id).map_or(0, |c| c.bytes);
    }

    /// An empty summary.
    pub(super) fn no_spans(&self) -> SealedSpans {
        #[cfg(test)]
        if let Some(len) = self.block_len {
            return SealedSpans::sized(self.spans_cap, 1, len);
        }
        SealedSpans::within(self.spans_cap)
    }

    pub(in crate::reader) fn spans(&self) -> Option<&SealedSpans> {
        self.slots.as_ref().map(|s| &s.spans)
    }

    #[cfg(test)]
    pub(in crate::reader) fn floor(&self) -> Option<Floor> {
        self.slots.as_ref().and_then(|s| s.floor)
    }

    /// Makes a change to the summary, which gives it the room it asks for beside `more` bytes in hand: the entries make
    /// way first, and the summary is given up only when it does not fit alone (Q-12940, Q-12829). Whether it stands.
    pub(super) fn change(
        &mut self,
        more: usize,
        change: impl FnOnce(&mut SealedSpans, &mut dyn FnMut(usize) -> bool) -> Pushed,
    ) -> bool {
        let Some(mut slots) = self.slots.take() else {
            return false;
        };
        let before = self.before.as_ref().map_or(0, SealedSpans::bytes);
        let all = (self.cap + self.spans_cap).saturating_sub(before);
        let done = change(&mut slots.spans, &mut |room| {
            let Some(left) = all.checked_sub(room.saturating_add(more)) else {
                return false;
            };
            self.keep_within(left);
            self.note_held(room + more);
            true
        });
        if done == Pushed::Taken {
            self.slots = Some(slots);
            return true;
        }
        self.give_up();
        false
    }

    pub(super) fn push_slot(&mut self, s: &Summarised<'_>) -> bool {
        let records = s.read.map_or(0, |r| size_of_val(r.records));
        self.change(records, |spans, room| spans.push(s, room))
    }

    pub(super) fn give_up(&mut self) {
        self.slots = None;
        self.given_up = true;
        self.vanished += 1;
    }

    /// Drops the summary, if there is one. A segment it held may have gone unnoticed, or one may have been missing from
    /// it (Q-12936).
    pub(in crate::reader) fn drop_slots(&mut self) {
        if let Some(slots) = self.slots.take() {
            self.vanished += 1;
            self.before.get_or_insert_with(|| slots.spans.into_names());
        }
    }

    /// Notes segments that left with no record of why.
    pub(super) fn note_away(&mut self, names: impl IntoIterator<Item = SegmentName>) {
        for n in names {
            self.away.insert((n.generation, n.file_id));
            if self.away.len() > TRIED {
                self.away.pop_first();
            }
        }
    }

    /// Settles, for a summary just built, which segments known before it lacks.
    pub(super) fn settle_away(&mut self) {
        let Some(slots) = &self.slots else {
            return;
        };
        let held = |id| slots.spans.slot_of(id).is_some();
        self.away.retain(|&(_, id)| !held(id));
        if let Some(before) = self.before.take() {
            let names = before.present().filter_map(|k| before.name(k));
            let lacks: Vec<_> = names.filter(|n| !held(n.file_id)).collect();
            self.note_away(lacks);
        }
    }

    /// `room`: what the summary holds while it changes; it is out of [`Caches::slots`] then.
    fn note_held(&mut self, room: usize) {
        #[cfg(test)]
        {
            let spans = self.spans().map_or(0, SealedSpans::bytes);
            self.held_peak = self.held_peak.max(self.bytes + spans + room);
        }
        #[cfg(not(test))]
        let _ = room;
    }

    #[cfg(test)]
    pub(in crate::reader) fn vanished(&self) -> u64 {
        self.vanished
    }

    #[cfg(test)]
    pub(in crate::reader) fn bytes(&self) -> usize {
        self.bytes
    }

    #[cfg(test)]
    pub(in crate::reader) fn peak(&self) -> (usize, usize) {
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
    pub(in crate::reader) fn limit(&mut self, cap: usize, piece: u64) {
        self.cap = cap;
        self.piece = piece;
    }
    #[cfg(test)]
    pub(in crate::reader) fn spans_off(&mut self) {
        self.spans_off = true;
    }

    #[cfg(test)]
    pub(in crate::reader) fn limit_spans(&mut self, cap: usize) {
        self.spans_cap = cap;
    }

    #[cfg(test)]
    pub(in crate::reader) fn shorten_blocks(&mut self, block_len: Option<u32>) {
        self.block_len = block_len;
    }

    /// The bytes held, the summary's included, and the most held at any time.
    #[cfg(test)]
    pub(in crate::reader) fn held(&self) -> (usize, usize) {
        let spans = self.spans().map_or(0, SealedSpans::bytes);
        (self.bytes + spans, self.held_peak)
    }
}
