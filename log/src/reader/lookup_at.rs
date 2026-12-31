//! A lookup of facts at known positions: each read from the one segment that holds its position, found by the
//! segments' header base sequences, without any sealed segment's index.

use std::collections::{BTreeMap, HashMap};

use super::lookup::{BySeries, Query};
use super::{LogReader, ReaderError};
use crate::name::SegmentName;
use crate::scan::ScanLimit;
use crate::writer::Position;

use super::lookup::Lookup;

/// One fact wanted at a known position.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WantedAt {
    /// The series.
    pub series_id: u32,
    /// Its event time.
    pub t: i64,
    /// Its position.
    pub position: Position,
}

/// What one call has found of the segments: base sequences by file id, the id its searches start at, and the ids of a
/// listing if it took one.
#[derive(Default)]
pub(super) struct Probed {
    pub(super) bases: HashMap<u64, Option<u64>>,
    low: Option<u64>,
    listed: Option<Vec<u64>>,
}

impl LogReader {
    /// The facts at the positions `wanted` names, in the local log up to the durable mark, as [`LogReader::lookup`]
    /// reads them but from one segment each: the one of the mark's generation with the highest file id whose base
    /// sequence is at or below the position. `complete[i]` says whether that segment was found and read with only
    /// lost regions met; a complete result without the fact means the segment does not hold it.
    pub fn lookup_at(
        &mut self,
        wanted: &[WantedAt],
        lost: &dyn Fn(u64, u64, u64) -> bool,
    ) -> Result<Lookup, ReaderError> {
        let mark = self.read_mark()?;
        self.caches.keep_maps_under(&mark);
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
            #[cfg(test)]
            listed: Vec::new(),
            released: None,
            vanished: 0,
            hole: None,
        };
        let unbounded = super::lookup::Budget::new(u64::MAX);
        let mut probed = Probed::default();
        let mut by_segment: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
        for (i, w) in wanted.iter().enumerate() {
            let at = w.position;
            let held = if at.generation == mark.generation
                && at.sequence <= mark.last_sequence
                && mark.file_id > 0
            {
                self.segment_holding(at.sequence, mark.generation, mark.file_id, &mut probed)?
            } else {
                None
            };
            match held {
                Some(file_id) => by_segment.entry(file_id).or_default().push(i),
                None => out.complete[i] = false,
            }
        }
        for (file_id, at) in by_segment {
            let name = SegmentName {
                generation: mark.generation,
                file_id,
                sealed: file_id < mark.file_id,
            };
            let limit = if file_id == mark.file_id {
                ScanLimit::Mark(mark.offset)
            } else {
                ScanLimit::End
            };
            let mut by_series: BTreeMap<u32, Vec<(i64, i64)>> = BTreeMap::new();
            for &i in &at {
                by_series
                    .entry(wanted[i].series_id)
                    .or_default()
                    .push((wanted[i].t, wanted[i].t));
            }
            let aside = self.cfg.set_aside.clone();
            let query = Query {
                by_series: BySeries::new(by_series),
                ranges: at.iter().map(|&i| (wanted[i].t, wanted[i].t)).collect(),
                generation: mark.generation,
                last_sequence: mark.last_sequence,
                mark_file: mark.file_id,
                planned_end: None,
                lost,
                budget: &unbounded,
                above: None,
                upto: None,
                aside: &aside,
            };
            let read = self.lookup_segment(name, limit, &query, &mut out.facts);
            out.segments_read += 1;
            if !read.whole {
                for i in at {
                    out.complete[i] = false;
                }
            }
            self.caches.trim();
        }
        // A position in a released prefix is not an incomplete read (RC-18).
        let incomplete = wanted
            .iter()
            .zip(&out.complete)
            .filter(|(_, c)| !**c)
            .map(|(w, _)| w.position);
        if let Some(e) = self.released_at(incomplete.collect::<Vec<_>>()) {
            return Err(e);
        }
        Ok(out)
    }

    /// The file id, at most `last`, of the segment of `generation` that holds `sequence` ([`search_holding`]): among the
    /// ids above the released prefix, or those of a listing, taken once a call, where more names fail to open than a
    /// search tries or nothing above the prefix holds it (Q-13159).
    pub(super) fn segment_holding(
        &self,
        sequence: u64,
        generation: u32,
        last: u64,
        probed: &mut Probed,
    ) -> Result<Option<u64>, ReaderError> {
        if probed.listed.is_none() {
            let low = *probed
                .low
                .get_or_insert_with(|| self.above_released(generation, last));
            let base = |k| self.base_of(generation, k, last, &mut probed.bases);
            match search_within(sequence, (low, last), self.search_limit(), base)? {
                // A released segment below the highest one may still be on the disk.
                Some(None) if low > 1 => {}
                Some(found) => return Ok(found),
                None => {}
            }
            let ids = self.listed_ids(generation, last)?;
            probed.listed = Some(ids.into_iter().collect());
        }
        let ids = probed.listed.as_deref().unwrap_or_default();
        let id = |k: u64| ids[usize::try_from(k - 1).expect("an index of `ids`")];
        let found = search_holding(sequence, ids.len() as u64, |k| {
            self.base_of(generation, id(k), last, &mut probed.bases)
        })?;
        Ok(found.map(id))
    }

    /// The id after the highest one below `last` that the held manifest names released in `generation`; 1 if there is
    /// none, or its segment is not known to be absent.
    fn above_released(&self, generation: u32, last: u64) -> u64 {
        let of = |r: &crate::manifest::ReleasedPrefix| {
            let mut ids = r.segments.range((generation, 0)..(generation, last));
            ids.next_back().map(|s| s.1)
        };
        match self.manifest.released.as_ref().and_then(of) {
            Some(id) if matches!(self.probe(id, generation), Ok(None)) => id + 1,
            _ => 1,
        }
    }

    /// The base sequence of segment `file_id` ([`LogReader::segment_base_or_unreadable`]), remembered for the call;
    /// `None` when it is absent, not yet in use or a copy of another; `last` is the mark's.
    pub(super) fn base_of(
        &self,
        generation: u32,
        file_id: u64,
        last: u64,
        bases: &mut HashMap<u64, Option<u64>>,
    ) -> Result<Option<u64>, ReaderError> {
        if let Some(b) = bases.get(&file_id) {
            return Ok(*b);
        }
        let name = SegmentName {
            generation,
            file_id,
            sealed: file_id < last,
        };
        let base = match self.open_segment(name)? {
            Some((found, f)) => self.segment_base_or_unreadable(found, &*f, last)?,
            None => None,
        };
        bases.insert(file_id, base);
        Ok(base)
    }
}

/// The id in `1..=last` of the newest file whose base (`base(id)`, `None` for no file) is at most `sequence`: a binary
/// search that probes only ids above its candidate (Q-9880). An unreadable file fails it only where it might hold
/// `sequence`: above the answer and below the lowest readable base above `sequence` (Q-10840).
pub(super) fn search_holding<E>(
    sequence: u64,
    last: u64,
    base: impl FnMut(u64) -> Result<Option<u64>, E>,
) -> Result<Option<u64>, E> {
    Ok(search_within(sequence, (1, last), u64::MAX, base)?.flatten())
}

/// [`search_holding`] among the ids `low..=last`, given up with `None` once more than `limit` ids it tried had no file
/// or an unreadable one.
pub(super) fn search_within<E>(
    sequence: u64,
    (low, last): (u64, u64),
    limit: u64,
    mut base: impl FnMut(u64) -> Result<Option<u64>, E>,
) -> Result<Option<Option<u64>>, E> {
    let mut failed = 0u64;
    let (mut lo, mut hi) = (low, last);
    let mut best = None;
    let mut pending = None;
    while lo <= hi {
        // The upper middle, so that a candidate is tried before any id below it.
        let mid = hi - (hi - lo) / 2;
        let mut found = None;
        let mut unreadable = None;
        for k in mid..=hi {
            match base(k) {
                Ok(Some(b)) => {
                    found = Some((k, b));
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    unreadable.get_or_insert(e);
                }
            }
            failed += 1;
            if failed > limit {
                return Ok(None);
            }
        }
        match found {
            Some((k, b)) if b <= sequence => {
                best = Some(k);
                lo = k + 1;
            }
            _ => {
                // A readable base above `sequence` rules out every id above it, a kept error included.
                if found.is_some() {
                    pending = None;
                }
                if unreadable.is_some() {
                    pending = unreadable;
                }
                hi = mid - 1;
            }
        }
    }
    pending.map_or(Ok(Some(best)), Err)
}
