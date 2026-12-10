//! Continuity by `base_sequence` (3.4 of the reader-cuts design; RC-8, Q-7004, Q-7092).

use std::collections::BTreeMap;
use std::sync::Mutex;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};

use super::files::read_at_full;
use super::{LogReader, ReaderError, View, io_err};
use crate::fs::{FsFile, OpenMode};
use crate::header::{FileHeader, HEADER_LEN};
use crate::manifest::{LostRange, listed_segments, read_manifest, released_segments};
use crate::name::SegmentName;
use crate::store::MANIFEST;
use crate::writer::Position;

/// What the reader learnt of segments by `(generation, file_id)`: `base_sequence` from a header, and a sealed
/// segment's last sequence from its trailer. A header with `base_sequence` 0 is not kept: the segment may yet be taken
/// into use.
#[derive(Debug, Default)]
pub(super) struct Verified {
    bases: Mutex<BTreeMap<(u32, u64), u64>>,
    lasts: Mutex<BTreeMap<(u32, u64), u64>>,
    #[cfg(test)]
    pub(super) header_reads: AtomicU64,
}

impl Verified {
    fn base(&self, key: (u32, u64)) -> Option<u64> {
        self.bases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .copied()
    }

    fn set_base(&self, key: (u32, u64), base: u64) {
        self.bases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, base);
    }

    fn last(&self, key: (u32, u64)) -> Option<u64> {
        self.lasts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .copied()
    }

    /// Keeps a sealed segment's last sequence, read from its trailer.
    pub(super) fn set_last(&self, key: (u32, u64), last: u64) {
        self.lasts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, last);
    }
}

/// What a difference between a segment's base and the position expected before it is, after one more manifest read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Judged {
    /// Lost ranges the manifest records cover it, or it lies below the lowest segment present where the manifest
    /// lists segments now absent: a released prefix, with or without its residence record (Q-7092).
    Explained,
    /// Nothing explains it: the positions `first..=last` may have been in a segment the reader missed.
    Hole {
        /// The first position missed.
        first: u64,
        /// The last position missed.
        last: u64,
    },
}

/// The first position a pass needs next in `generation`: after the last taken or the seed's floor, or 1 before anything
/// in generation 0; `None` where the reader cannot tell (a restored generation's first position, Q-7004).
pub(super) fn expected(view: &View, generation: u32) -> Option<u64> {
    let at = view.taken.max(view.floor);
    if at.generation == generation && at.sequence > 0 {
        Some(at.sequence + 1)
    } else {
        (at == Position::default() && generation == 0).then_some(1)
    }
}

/// Whether the ranges of generation `g` cover `first..=last` between them.
fn covered(lost: &[LostRange], g: u32, first: u64, last: u64) -> bool {
    let mut ranges: Vec<(u64, u64)> = lost
        .iter()
        .filter(|r| r.first.0 <= g && r.last.0 >= g)
        .map(|r| {
            let a = if r.first.0 < g { 0 } else { r.first.1 };
            let z = if r.last.0 > g { u64::MAX } else { r.last.1 };
            (a, z)
        })
        .collect();
    ranges.sort_unstable();
    let mut next = first;
    for (a, z) in ranges {
        if a > next {
            break;
        }
        if z >= next {
            if z >= last {
                return true;
            }
            next = z + 1;
        }
    }
    false
}

impl LogReader {
    /// The segment's `base_sequence`, from its header once and from [`Verified`] after; `None` for a header that cannot
    /// tell (invalid, or not yet in use).
    pub(super) fn segment_base(
        &self,
        n: SegmentName,
        f: &dyn FsFile,
    ) -> Result<Option<u64>, ReaderError> {
        if let Some(base) = self.verified.base((n.generation, n.file_id)) {
            return Ok(Some(base));
        }
        let path = self.log_dir.join(n.to_string());
        let mut b = [0u8; HEADER_LEN];
        let got = read_at_full(f, &mut b, 0).map_err(io_err(&path))?;
        Ok(self.note_base(n, &b[..got]))
    }

    /// [`LogReader::segment_base`] from `head`, the segment's first bytes as already read.
    fn note_base(&self, n: SegmentName, head: &[u8]) -> Option<u64> {
        let key = (n.generation, n.file_id);
        if let Some(base) = self.verified.base(key) {
            return Some(base);
        }
        #[cfg(test)]
        self.verified.header_reads.fetch_add(1, Ordering::Relaxed);
        let base = head
            .get(..HEADER_LEN)
            .and_then(FileHeader::decode)
            .map(|h| h.base_sequence)
            .filter(|&s| s >= 1);
        if let Some(s) = base {
            self.verified.set_base(key, s);
        }
        base
    }

    /// The positions a pass entering `n` afresh, whose first bytes are `head`, has not met: [`expected`] up to below
    /// its base (RC-8); not yet judged.
    pub(super) fn gap_before(
        &self,
        view: &View,
        n: SegmentName,
        head: &[u8],
    ) -> Option<(u64, u64)> {
        let expect = expected(view, n.generation)?;
        let base = self.note_base(n, head)?;
        (base > expect).then(|| (expect, base - 1))
    }

    /// [`LogReader::judge`] for a pass, `prev` the segment read before `n` in it; `Some` if a hole stands.
    pub(super) fn judge_gap(
        &self,
        (first, last): (u64, u64),
        n: SegmentName,
        prev: Option<(u32, u64)>,
    ) -> Result<Option<(u64, u64)>, ReaderError> {
        let prev = prev.filter(|p| p.0 == n.generation).map(|p| p.1);
        Ok(match self.judge(prev, n, first, last)? {
            Judged::Explained => None,
            Judged::Hole { first, last } => Some((first, last)),
        })
    }

    /// A sealed segment's last sequence, from its trailer once ([`LogReader::read_trailer`] keeps it).
    fn sealed_last(&self, n: SegmentName) -> Option<u64> {
        let key = (n.generation, n.file_id);
        self.verified
            .last(key)
            .or_else(|| self.read_trailer(n).map(|(_, t, _)| t.last_sequence))
    }

    /// Judges `first..=last`, missing before segment `n`, with `prev` the file id of the segment read before it in
    /// this generation (`None`: `n` is the lowest present). One manifest read. A segment the manifest lists, absent by
    /// name, between `prev` and `n` is `SegmentMissing`; below the lowest present it is released (Q-7092).
    pub(super) fn judge(
        &self,
        prev: Option<u64>,
        n: SegmentName,
        first: u64,
        last: u64,
    ) -> Result<Judged, ReaderError> {
        let path = self.cfg.dir.join(MANIFEST);
        let bytes = match self.cfg.fs.open(&path, OpenMode::Read) {
            Ok(f) => {
                let len = f.len().map_err(io_err(&path))?;
                let mut b = vec![0u8; usize::try_from(len).unwrap_or(0)];
                let got = read_at_full(&*f, &mut b, 0).map_err(io_err(&path))?;
                b.truncate(got);
                b
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(io_err(&path)(e)),
        };
        let m = read_manifest(&bytes, &self.store_id).map_err(ReaderError::Manifest)?;
        let lost: Vec<LostRange> = m.lost_ranges().cloned().collect();
        if covered(&lost, n.generation, first, last) {
            return Ok(Judged::Explained);
        }
        let mut named = listed_segments(&bytes, &m);
        named.extend(released_segments(&bytes, &m));
        let low = prev.map_or(1, |p| p + 1);
        for (g, id) in named {
            if g != n.generation || id < low || id >= n.file_id {
                continue;
            }
            if self.probe(id, g)?.is_none() {
                return match prev {
                    Some(_) => Err(ReaderError::SegmentMissing { file_id: id }),
                    None => Ok(Judged::Explained),
                };
            }
        }
        Ok(Judged::Hole { first, last })
    }

    /// The first hole between consecutive segments of `names` (sorted by file id) that the manifest does not explain;
    /// a range read over one is incomplete (RC-8). Only sealed segments with a trailer give a last sequence, so a pair
    /// without one is not judged (Q-7517).
    pub(super) fn range_hole(
        &self,
        names: &[SegmentName],
        lost: &dyn Fn(u64, u64, u64) -> bool,
    ) -> Result<Option<Judged>, ReaderError> {
        for w in names.windows(2) {
            let (p, n) = (w[0], w[1]);
            if p.generation != n.generation || !p.sealed {
                continue;
            }
            let cached = self.verified.base((n.generation, n.file_id));
            let base = match cached {
                Some(b) => Some(b),
                None => match self.probe(n.file_id, n.generation)? {
                    Some((found, f)) => self.segment_base(found, &*f)?,
                    None => None,
                },
            };
            let (Some(base), Some(last)) = (base, self.sealed_last(p)) else {
                continue;
            };
            // A region at the next segment's head that the caller takes as lost starts at the missing positions
            // (Q-951): the caller already holds them lost.
            let head = HEADER_LEN as u64;
            if base > last + 1 && !lost(n.file_id, head, head + 1) {
                let j = self.judge(Some(p.file_id), n, last + 1, base - 1)?;
                if j != Judged::Explained {
                    return Ok(Some(j));
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::covered;
    use crate::manifest::{LossCause, LostRange};

    fn range(first: (u32, u64), last: (u32, u64)) -> LostRange {
        LostRange {
            identity: first,
            first,
            last,
            file_id: 1,
            offset: 0,
            length: 0,
            cause: LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
        }
    }

    #[test]
    fn lost_ranges_cover_a_hole_only_when_joined_end_to_end() {
        let joined = [range((0, 5), (0, 7)), range((0, 8), (0, 9))];
        assert!(covered(&joined, 0, 5, 9));
        assert!(covered(&joined, 0, 6, 8));
        assert!(!covered(&joined, 0, 4, 9));
        assert!(!covered(&joined, 0, 5, 10));
        let apart = [range((0, 5), (0, 6)), range((0, 8), (0, 9))];
        assert!(!covered(&apart, 0, 5, 9));
        assert!(!covered(&apart, 1, 5, 6));
    }

    #[test]
    fn a_lost_range_across_a_generation_covers_its_whole_part_in_it() {
        let across = [range((0, 5), (2, 3))];
        assert!(covered(&across, 1, 1, 1_000));
        assert!(covered(&across, 2, 1, 3));
        assert!(!covered(&across, 2, 1, 4));
        assert!(covered(&across, 0, 5, u64::MAX));
    }
}
