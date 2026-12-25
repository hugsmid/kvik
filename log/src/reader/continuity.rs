//! Continuity by `base_sequence` (3.4 of the reader-cuts design; RC-8, Q-7004, Q-7092).

use std::collections::BTreeMap;
use std::sync::Mutex;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};

use super::files::read_at_full;
use super::lookup::trailer_of;
use super::named::Refused;
use super::{Fingerprint, LogReader, ReaderError, View, io_err};
use crate::fs::FsFile;
use crate::header::{FileHeader, HEADER_LEN};
use crate::manifest::{
    LostRange, ManifestRead, RecordPosition, listed_segments, read_manifest, released_ranges,
    released_segments, withdrawn_ranges,
};
use crate::mark::MarkSlot;
use crate::name::SegmentName;
use crate::sealed_check::Named;
use crate::setaside::SetAside;
use crate::store::MANIFEST;
use crate::writer::Position;

/// What the reader learnt of segments by `(generation, file_id)`: `base_sequence` from a header, and a sealed
/// segment's last sequence from its trailer. A header with `base_sequence` 0 is not kept: the segment may yet be taken
/// into use.
#[derive(Debug, Default)]
pub(super) struct Verified {
    bases: Mutex<BTreeMap<(u32, u64), u64>>,
    lasts: Mutex<BTreeMap<(u32, u64), u64>>,
    /// Segments whose gap before them lost ranges cover, with the segment it began after: the ranges are never withdrawn,
    /// but that segment may be replaced by a shorter one or taken away.
    covered: Mutex<BTreeMap<(u32, u64), u64>>,
    /// Identical copies met, with the segment each is a copy of, so that the bytes are compared once.
    copies: Mutex<BTreeMap<(u32, u64), SegmentName>>,
    #[cfg(test)]
    pub(super) header_reads: AtomicU64,
}

impl Verified {
    /// Forgets a segment's base and last sequence.
    pub(super) fn forget(&self, key: (u32, u64)) {
        for of in [&self.bases, &self.lasts] {
            of.lock().unwrap_or_else(|p| p.into_inner()).remove(&key);
        }
    }

    pub(super) fn base(&self, key: (u32, u64)) -> Option<u64> {
        self.bases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .copied()
    }

    pub(super) fn set_base(&self, key: (u32, u64), base: u64) {
        self.bases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, base);
    }

    pub(super) fn last(&self, key: (u32, u64)) -> Option<u64> {
        self.lasts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .copied()
    }

    fn is_covered(&self, prev: u64, key: (u32, u64)) -> bool {
        self.covered
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            == Some(&prev)
    }

    fn set_covered(&self, prev: u64, key: (u32, u64)) {
        self.covered
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, prev);
    }

    /// Has the gaps before the segments of its generation above `key` judged again.
    pub(super) fn uncover_above(&self, key: (u32, u64)) {
        self.covered
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|k, _| k.0 != key.0 || k.1 <= key.1);
    }

    /// The segment `n` was found to be an identical copy of.
    pub(super) fn copy_of(&self, n: SegmentName) -> Option<SegmentName> {
        self.copies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&(n.generation, n.file_id))
            .copied()
    }

    pub(super) fn any_copy(&self) -> bool {
        !self
            .copies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    }

    pub(super) fn set_copy(&self, n: SegmentName, original: SegmentName) {
        self.copies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert((n.generation, n.file_id), original);
    }

    /// The copies met, each with its original.
    pub(super) fn copies_met(&self) -> Vec<(SegmentName, SegmentName)> {
        let copies = self.copies.lock().unwrap_or_else(|p| p.into_inner());
        let name = |&(generation, file_id)| SegmentName {
            generation,
            file_id,
            sealed: true,
        };
        copies.iter().map(|(k, of)| (name(k), *of)).collect()
    }

    pub(super) fn forget_copy(&self, n: SegmentName) {
        self.copies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(n.generation, n.file_id));
    }

    /// Keeps a sealed segment's last sequence, read from its trailer; only once its header agrees with its name.
    pub(super) fn set_last(&self, key: (u32, u64), last: u64) {
        self.lasts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, last);
    }
}

/// What a segment's header gives a continuity check.
pub(super) enum Base {
    At(u64),
    /// Not yet taken into use.
    Unused,
    /// An identical copy of another segment ([`Named::Copy`]): as if absent.
    Copy,
    /// Invalid, or left to the segment's own checks ([`Named::Unreadable`]).
    Unreadable,
}

/// What a difference between a segment's base and the position expected before it is, after one more manifest read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Judged {
    /// Lost ranges the manifest records cover it.
    Covered,
    /// It lies below the lowest segment present where the manifest names segments now absent: a released prefix, with
    /// or without its residence record (Q-7092). Withdrawn segments may stand among them (Q-13088).
    Released {
        /// The highest segment released.
        file_id: u64,
    },
    /// Nothing explains it: the positions `first..=last` may have been in a segment the reader missed.
    Hole {
        /// The first position missed.
        first: u64,
        /// The last position missed.
        last: u64,
    },
}

/// The `base_sequence` in `head`, a segment's first bytes; `None` for a header that is invalid or not yet in use.
pub(super) fn base_in(head: &[u8]) -> Option<u64> {
    let header = head.get(..HEADER_LEN).and_then(FileHeader::decode)?;
    Some(header.base_sequence).filter(|&s| s >= 1)
}

/// The first position a pass needs next in `generation`: after the last taken or the seed's floor, or 1 before anything
/// in generation 0 or in a generation a restore record claimed (its reset stamp is always 1, `format.md` Restore);
/// `None` where the reader cannot tell (Q-7004).
pub(super) fn expected(view: &View, generation: u32, restored: &SetAside) -> Option<u64> {
    let at = view.taken.max(view.floor);
    if at.generation == generation && at.sequence > 0 {
        Some(at.sequence.saturating_add(1))
    } else if generation == 0 {
        (at == Position::default()).then_some(1)
    } else {
        (at.generation < generation && restored.ends().iter().any(|e| e.generation == generation))
            .then_some(1)
    }
}

/// The parts of `lost` in generation `g`: first and last sequence, and file id.
pub(super) fn clipped(lost: &[LostRange], g: u32) -> impl Iterator<Item = (u64, u64, u64)> + '_ {
    lost.iter()
        .filter(move |r| r.first.0 <= g && r.last.0 >= g)
        .map(move |r| {
            let a = if r.first.0 < g { 0 } else { r.first.1 };
            let z = if r.last.0 > g { u64::MAX } else { r.last.1 };
            (a, z, r.file_id)
        })
}

/// Whether the ranges of generation `g` cover `first..=last` between them.
pub(super) fn covered(lost: &[LostRange], g: u32, first: u64, last: u64) -> bool {
    joined(lost.iter().map(|r| (r.first, r.last)), g, first, last)
}

/// Whether the parts in generation `g` of `ranges`, each its first and last position, cover `first..=last`.
fn joined(
    ranges: impl Iterator<Item = (RecordPosition, RecordPosition)>,
    g: u32,
    first: u64,
    last: u64,
) -> bool {
    let mut ranges: Vec<(u64, u64)> = ranges
        .filter(|(a, z)| a.0 <= g && z.0 >= g)
        .map(|(a, z)| {
            let a = if a.0 < g { 0 } else { a.1 };
            let z = if z.0 > g { u64::MAX } else { z.1 };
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

/// Whether a hole of `generation` that ends at `last` holds no position above `above` (Q-13724).
pub(super) fn passed_over(generation: u32, last: u64, above: Option<Position>) -> bool {
    let sequence = last;
    above.is_some_and(|a| {
        Position {
            generation,
            sequence,
        } <= a
    })
}

impl LogReader {
    /// The segment's `base_sequence`, from its header once and from [`Verified`] after; `None` for a header that cannot
    /// tell (invalid, not yet in use, a copy's, or a listed segment's that disagrees with its name). Fails for a
    /// misnamed segment ([`LogReader::named`]).
    pub(super) fn segment_base(
        &self,
        n: SegmentName,
        f: &dyn FsFile,
    ) -> Result<Option<u64>, ReaderError> {
        Ok(match self.read_base(n, f)? {
            Base::At(base) => Some(base),
            _ => None,
        })
    }

    /// [`LogReader::segment_base`], failing for a present segment whose header does not decode, or disagrees with a
    /// name the manifest lists: unreadable, not absent (Q-10842). A valid header with no base yet is `None`, and so is
    /// a copy but under `mark_file`, the mark's segment.
    pub(super) fn segment_base_or_unreadable(
        &self,
        n: SegmentName,
        f: &dyn FsFile,
        mark_file: u64,
    ) -> Result<Option<u64>, ReaderError> {
        match self.read_base(n, f)? {
            Base::At(base) => Ok(Some(base)),
            Base::Unused => Ok(None),
            Base::Copy if n.file_id != mark_file => Ok(None),
            Base::Copy | Base::Unreadable => {
                let path = self.log_dir.join(n.to_string());
                Err(io_err(&path)(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid segment header",
                )))
            }
        }
    }

    fn read_base(&self, n: SegmentName, f: &dyn FsFile) -> Result<Base, ReaderError> {
        if let Some(base) = self.verified.base((n.generation, n.file_id)) {
            return Ok(Base::At(base));
        }
        let path = self.log_dir.join(n.to_string());
        let mut b = [0u8; HEADER_LEN];
        let got = read_at_full(f, &mut b, 0).map_err(io_err(&path))?;
        self.note_base(n, &b[..got])
    }

    /// [`LogReader::read_base`] from `head`, the segment's first bytes as already read; kept only once they agree with
    /// its name.
    fn note_base(&self, n: SegmentName, head: &[u8]) -> Result<Base, ReaderError> {
        let key = (n.generation, n.file_id);
        if let Some(base) = self.verified.base(key) {
            return Ok(Base::At(base));
        }
        #[cfg(test)]
        self.verified.header_reads.fetch_add(1, Ordering::Relaxed);
        match self.named(n, head)? {
            Named::Copy => return Ok(Base::Copy),
            Named::Own => {}
            Named::Unreadable | Named::Refused(_) => return Ok(Base::Unreadable),
        }
        Ok(self.keep_base(n, head))
    }

    /// The base in `head`, the header of `n`, kept: only for one [`LogReader::named`] found [`Named::Own`].
    pub(super) fn keep_base(&self, n: SegmentName, head: &[u8]) -> Base {
        match head.get(..HEADER_LEN).and_then(FileHeader::decode) {
            None => Base::Unreadable,
            Some(h) if h.base_sequence == 0 => Base::Unused,
            Some(h) => {
                self.verified
                    .set_base((n.generation, n.file_id), h.base_sequence);
                Base::At(h.base_sequence)
            }
        }
    }

    /// Whether a pass entering `n` afresh, whose first bytes are `head`, passes over it: an identical copy (A.12). One
    /// whose base is kept was found to be its own segment.
    pub(super) fn passes_over(&self, n: SegmentName, head: &[u8]) -> Result<bool, ReaderError> {
        Ok(self.verified.base((n.generation, n.file_id)).is_none()
            && matches!(self.named(n, head)?, Named::Copy))
    }

    /// The positions a pass entering `n` afresh, whose first bytes are `head`, has not met: [`expected`] up to below
    /// its base (RC-8); not yet judged. A copy, or a listed segment whose header disagrees with its name, gives none
    /// and is left to the scan's own refusal.
    pub(super) fn gap_before(
        &self,
        view: &View,
        n: SegmentName,
        head: &[u8],
    ) -> Result<Option<(u64, u64)>, ReaderError> {
        let Some(expect) = expected(view, n.generation, &self.cfg.set_aside) else {
            return Ok(None);
        };
        Ok(match self.note_base(n, head)? {
            Base::At(base) if base > expect => Some((expect, base - 1)),
            _ => None,
        })
    }

    /// [`LogReader::judge`] for a pass, `prev` the segment read before `n` in it; `Some` if a hole stands. `placed`:
    /// the pass follows a position of `n`'s generation already taken or seeded, so a released gap is positions it
    /// needed: the segment below `n` is missing, which the refresh answers as `Released` from the record (3.5, Q-7836).
    pub(super) fn judge_gap(
        &self,
        (first, last): (u64, u64),
        n: SegmentName,
        prev: Option<(u32, u64)>,
        placed: bool,
    ) -> Result<Option<(u64, u64)>, ReaderError> {
        let prev = prev.filter(|p| p.0 == n.generation).map(|p| p.1);
        Ok(match self.judge(prev, n, first, last)? {
            Judged::Released { file_id } if placed => {
                return Err(ReaderError::SegmentMissing { file_id });
            }
            Judged::Covered | Judged::Released { .. } => None,
            Judged::Hole { first, last } => Some((first, last)),
        })
    }

    /// A sealed segment's last sequence, from its trailer once ([`LogReader::read_trailer`] keeps it). A segment whose
    /// header does not decode still gives its trailer's, not kept, so that a hole after it is seen (Q-12818).
    pub(super) fn sealed_last(&self, n: SegmentName) -> Result<Option<u64>, ReaderError> {
        if let Some(last) = self.verified.last((n.generation, n.file_id)) {
            return Ok(Some(last));
        }
        self.trailer_last(n)
    }

    /// [`LogReader::sealed_last`] from the file as it is now.
    pub(super) fn trailer_last(&self, n: SegmentName) -> Result<Option<u64>, ReaderError> {
        match self.read_trailer(n) {
            Ok((_, t, _)) => Ok(Some(t.last_sequence)),
            Err(Refused::Error(e)) => Err(e),
            Err(Refused::Undecodable) => Ok(self
                .open_segment(n)?
                .and_then(|(_, f)| trailer_of(&*f))
                .map(|(t, _)| t.last_sequence)),
            Err(Refused::Copy | Refused::Unreadable) => Ok(None),
        }
    }

    /// The manifest read once, its bytes with it; empty where there is none.
    pub(super) fn manifest_now(&self) -> Result<(Vec<u8>, ManifestRead), ReaderError> {
        let path = self.cfg.dir.join(MANIFEST);
        let bytes = match crate::manifest::read_path(&*self.cfg.fs, &path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(io_err(&path)(e)),
        };
        let m = read_manifest(&bytes, &self.store_id).map_err(ReaderError::Manifest)?;
        Ok((bytes, m))
    }

    /// Whether a pass may go on past `gone`, the absent segment of the last of `unread`, the remembered batches after
    /// `above` that no longer read (Q-13146). Each run of absent segments among theirs is judged by itself: recorded
    /// losses must hold every position from its first segment's base, where known, up to the next segment present, whose
    /// own batches are read again. Never for the mark's segment, another generation's, one the manifest names released
    /// (Q-13147), or where the next one's base cannot be read.
    pub(super) fn lost_up_to_next<'a>(
        &self,
        unread: impl Iterator<Item = &'a Fingerprint>,
        gone: SegmentName,
        above: Position,
        mark: &MarkSlot,
    ) -> Result<bool, ReaderError> {
        let g = mark.generation;
        let (bytes, m) = self.manifest_now()?;
        if gone.generation != g || released_segments(&bytes, &m).contains(&(g, gone.file_id)) {
            return Ok(false);
        }
        let lost: Vec<LostRange> = m.lost_ranges().cloned().collect();
        let mut before = above;
        let mut present = None;
        // The segment found present after the last run judged: the batches of those below it are judged.
        let mut next = 0;
        for fp in unread {
            if fp.file_id < next {
                continue;
            }
            if present == Some(fp.segment) || self.open_segment(fp.segment)?.is_some() {
                present = Some(fp.segment);
                before = fp.last;
                continue;
            }
            if fp.segment.generation != g || before.generation != g {
                return Ok(false);
            }
            let from = match self.verified.base((g, fp.file_id)) {
                Some(base) => before.sequence.min(base - 1),
                None => before.sequence,
            }
            .saturating_add(1);
            let Some((n, f)) = self.next_present(fp.file_id, mark)? else {
                return Ok(false);
            };
            let held = self
                .segment_base(n, &*f)?
                .is_some_and(|base| base > from && covered(&lost, g, from, base - 1));
            if !held || n.file_id > gone.file_id {
                return Ok(held);
            }
            next = n.file_id;
        }
        Ok(false)
    }

    /// The last sequence in force that segment `n` of an earlier generation can hold: its own last or, if lower, the
    /// end restored of its generation; `None` where neither is known.
    pub(super) fn in_force_through(&self, n: SegmentName) -> Result<Option<u64>, ReaderError> {
        let restored = self.cfg.set_aside.through_of(n.generation);
        Ok(self.sealed_last(n)?.into_iter().chain(restored).min())
    }

    /// Judges `first..=last`, missing before segment `n`, with `prev` the file id of the segment read before it in
    /// this generation (`None`: `n` is the lowest present). One manifest read. A segment the manifest lists, absent by
    /// name, between `prev` and `n` is `SegmentMissing`; below the lowest present it is released (Q-7092). One the
    /// manifest withdrew is neither: its positions are lost.
    pub(super) fn judge(
        &self,
        prev: Option<u64>,
        n: SegmentName,
        first: u64,
        last: u64,
    ) -> Result<Judged, ReaderError> {
        let (bytes, m) = self.manifest_now()?;
        let lost: Vec<LostRange> = m.lost_ranges().cloned().collect();
        if covered(&lost, n.generation, first, last) {
            return Ok(Judged::Covered);
        }
        let mut named = listed_segments(&bytes, &m);
        named.extend(released_segments(&bytes, &m));
        let withdrawn = withdrawn_ranges(&bytes, &m);
        named.extend(withdrawn.keys());
        let low = prev.map_or(1, |p| p + 1);
        let ids: std::collections::BTreeSet<u64> = named
            .into_iter()
            .filter(|&(g, id)| g == n.generation && id >= low && id < n.file_id)
            .map(|(_, id)| id)
            .collect();
        // Released only below every named segment present on disk; `prev` is present by construction. The absent
        // named ids must also run unbroken up to `n`: an unnamed id between is a hole (Q-7555, form a), unless the
        // released segments' own ranges hold every position: a start skips the ids below a copy's (Q-13693).
        let mut present_below = prev.is_some();
        let mut run_to = None;
        let mut broken = false;
        let mut released = None;
        for &id in &ids {
            if let Some(&(a, z)) = withdrawn.get(&(n.generation, id)) {
                // Q-13088: with its loss lost to a rebuild, its positions are a hole, never released.
                broken |= !covered(&lost, n.generation, a, z);
            } else if self.stands(id, n.generation)? {
                present_below = true;
                continue;
            } else if present_below {
                return Err(ReaderError::SegmentMissing { file_id: id });
            } else {
                released = Some(id);
            }
            broken |= run_to.is_some_and(|r| r + 1 != id);
            run_to = Some(id);
        }
        let unbroken = !present_below && !broken && run_to.is_some_and(|r| r + 1 == n.file_id);
        let by_range = || {
            let ranges = released_ranges(&bytes, &m).into_iter();
            !present_below && joined(ranges, n.generation, first, last)
        };
        Ok(match released {
            Some(file_id) if unbroken || by_range() => Judged::Released { file_id },
            _ => Judged::Hole { first, last },
        })
    }

    /// The first hole between consecutive segments of `names` (sorted by file id) that the manifest does not explain;
    /// a range read over one is incomplete (RC-8). Only sealed segments with a trailer give a last sequence, so a pair
    /// without one is not judged (Q-7517), nor is a hole that ends at or below `above` (Q-13724).
    pub(super) fn range_hole(
        &self,
        names: &[SegmentName],
        above: Option<Position>,
        lost: &dyn Fn(u64, u64, u64) -> bool,
    ) -> Result<Option<Judged>, ReaderError> {
        for w in names.windows(2) {
            let (p, n) = (w[0], w[1]);
            let key = (n.generation, n.file_id);
            if p.generation != n.generation || !p.sealed || self.verified.is_covered(p.file_id, key)
            {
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
            let (Some(base), Some(last)) = (base, self.sealed_last(p)?) else {
                continue;
            };
            // First: `base` is read from a file.
            if base > last + 1 && !passed_over(n.generation, base - 1, above) {
                match self.judge_between(p.file_id, n, (last + 1, base - 1), lost)? {
                    Some(Judged::Covered) => self.verified.set_covered(p.file_id, key),
                    None | Some(Judged::Released { .. }) => {}
                    j => return Ok(j),
                }
            }
        }
        Ok(None)
    }

    /// Judges `first..=last`, missing between segment `prev` and segment `n`; `None` if the caller answers for them.
    pub(super) fn judge_between(
        &self,
        prev: u64,
        n: SegmentName,
        (first, last): (u64, u64),
        lost: &dyn Fn(u64, u64, u64) -> bool,
    ) -> Result<Option<Judged>, ReaderError> {
        // Q-11662: the caller serves every missing position.
        if self.served.get(&n.generation).is_some_and(|&s| last <= s) {
            return Ok(None);
        }
        // A region at the next segment's head that the caller takes as lost starts at the missing positions (Q-951):
        // the caller already holds them lost.
        let head = HEADER_LEN as u64;
        if lost(n.file_id, head, head + 1) {
            return Ok(None);
        }
        self.judge(Some(prev), n, first, last).map(Some)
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
            positions: None,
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
