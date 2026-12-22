//! What lookups keep of the segments they have read: sealed segments' indexes and the maps of segments' batches, least
//! recently used first to go.

use std::collections::{HashMap, HashSet};

use super::*;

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
    /// The file length, mark generation and mark segment at which a scan to the end of this segment, one before the
    /// mark's, reached the end. The writer does not write such a segment while the mark stays in the same generation
    /// and segment, so a lookup that finds all three unchanged has nothing new to scan.
    pub(super) ended: Option<(u64, u32, u64)>,
}

impl SegmentMap {
    fn bytes(&self) -> usize {
        64 + self.batches.len() * std::mem::size_of::<Span>()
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
    /// Segments a lookup took a fact from: one gone with no record naming its removal makes every later lookup of
    /// this reader incomplete (Q-951, Q-1066).
    pub(in crate::reader) stood: std::collections::BTreeSet<u64>,
    /// The segments the last lookup listed.
    pub(super) listed: Option<Vec<u64>>,
    /// The mark's reset stamp and generation the maps were taken under.
    pub(super) under: Option<(crate::mark::ResetStamp, u32)>,
    pub(super) tick: u64,
    pub(super) bytes: usize,
    /// [`LOOKUP_CACHE_BYTES`] and [`PIECE`]; other values in tests only.
    pub(super) cap: usize,
    pub(super) piece: u64,
    /// Sealed segments are read whole, their series batches unused, as before A.8a.
    #[cfg(test)]
    pub(super) lists_off: bool,
    /// The most bytes held at any time, and the largest entry.
    #[cfg(test)]
    pub(super) peak: (usize, usize),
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
        !self.stood.iter().all(|id| listed.contains(id))
    }

    /// Drops the segment maps when the mark's reset stamp or generation differs from the last lookup's: a map taken
    /// under a mark whose update was later lost may pass over batches that are now different (Q-250, Q-1320).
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
    pub(in crate::reader) fn last_committed(
        &self,
        file_id: u64,
        at: i64,
        q: &Query<'_>,
    ) -> Option<Position> {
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
    pub(in crate::reader) fn trim(&mut self) {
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
}
