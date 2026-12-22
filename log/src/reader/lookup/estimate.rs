//! What lookups count of the segments they map, and the estimate of a lookup's facts from those counts and the sealed
//! segments' indexes (Q-1132).

use super::*;
use crate::reader::spans::share;

/// Counts a fact of `series` at `t` in `tally`.
pub(super) fn note(tally: &mut Vec<IndexRecord>, series_id: u32, t: i64) {
    let k = match tally.binary_search_by_key(&series_id, |r| r.series_id) {
        Ok(k) => k,
        Err(k) => {
            tally.insert(
                k,
                IndexRecord {
                    series_id,
                    fact_count: 0,
                    min_t: t,
                    max_t: t,
                },
            );
            k
        }
    };
    let r = &mut tally[k];
    r.fact_count = r.fact_count.saturating_add(1);
    r.min_t = r.min_t.min(t);
    r.max_t = r.max_t.max(t);
}

impl LogReader {
    /// About how many facts a lookup of `wanted` would find in the segments the last lookup knew of: from the indexes
    /// of the sealed segments it would read, if held, or else from their summary, and from the tallies of the segments
    /// lookups mapped. Segments sealed since, and facts appended since a map's last scan, are not counted; facts voided
    /// since, or after a batch that failed to decode, still are. `None` before a lookup has planned its reads, or when
    /// a segment it would read has none of these. A guide for sizing lookups, never a bound.
    pub fn estimate(&self, wanted: &[Wanted]) -> Option<u64> {
        let mut n = 0.0;
        for &id in self.caches.listed.as_ref()? {
            n += self.counted(id, wanted)?;
        }
        if self.caches.by_slots {
            n += self.counted_in_slots(wanted)?;
        }
        Some(n.ceil() as u64)
    }

    /// The facts of `wanted` in one segment, by its index or the tally of its map.
    fn counted(&self, file_id: u64, wanted: &[Wanted]) -> Option<f64> {
        let maps = &self.caches.maps;
        let records = match (self.caches.index.get(&file_id), maps.get(&file_id)) {
            (Some(Cached { value: Some(s), .. }), _) => &s.records,
            (_, Some(m)) if m.value.resume.is_some() => &m.value.tally,
            _ => return None,
        };
        let of = |w: &Wanted| -> f64 {
            let of = of(records, w.series_id).iter();
            of.map(|r| share(r, w.from, w.to)).sum()
        };
        Some(wanted.iter().map(of).sum())
    }

    fn counted_in_slots(&self, wanted: &[Wanted]) -> Option<f64> {
        let spans = self.caches.spans()?;
        let (mut exact, mut opaque) = (Some(0.0), 0.0);
        for slot in spans.candidates(wanted, None, None) {
            let counted = self.counted(spans.name(slot)?.file_id, wanted);
            // A slot whose index does not read is in no block's spans.
            if spans.is_opaque(slot) {
                opaque += counted?;
            } else {
                exact = exact.zip(counted).map(|(n, c)| n + c);
            }
        }
        let spread = || wanted.iter().map(|w| spans.share(w)).sum::<f64>();
        Some(opaque + exact.unwrap_or_else(spread))
    }

    /// The greatest `t` of `series_id` in the sealed segments whose indexes this reader holds.
    #[cfg(test)]
    pub(in crate::reader) fn sealed_max_t(&self, series_id: u32) -> Option<i64> {
        self.caches
            .index
            .values()
            .filter_map(|c| c.value.as_ref())
            .map(|s| &s.records)
            .filter_map(|records| records.iter().find(|r| r.series_id == series_id))
            .map(|r| r.max_t)
            .max()
    }
}
