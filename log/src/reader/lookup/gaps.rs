//! What a lookup makes of segments that left since the summary took them, and of the gaps between those that stand.

use super::plan::{Plan, meets};
use super::slots::{Seen, TRIED};
use super::*;
use crate::mark::MarkSlot;
use crate::reader::continuity::Judged;
use crate::reader::spans::{Hole, SealedSpans};

/// What became of a slot whose segment is absent by name.
pub(super) enum Left {
    /// The manifest names it released, and every slot before it (L4).
    Released(ReaderError),
    /// Nothing says why, and nothing was taken from it: its slot is gone, and its neighbours' gap is a new one.
    Forgotten,
    /// It may be needed: a fact was taken from it (Q-1066), or what is around it cannot be told now.
    Stays,
    GivenUp,
}

/// How the gaps between neighbours stand.
pub(super) enum Gaps {
    Explained,
    /// Positions no recorded loss covers may be missing: every range is incomplete (RC-8).
    Stand,
    /// A segment missing from the summary is there by name.
    Again,
    GivenUp,
}

impl LogReader {
    /// Judges a slot whose segment is absent under its name.
    pub(super) fn slot_left(&mut self, slot: u32, mark: &MarkSlot) -> Left {
        let Some(n) = self.caches.spans().and_then(|s| s.name(slot)) else {
            return Left::Stays;
        };
        match self.missing_or_released(n.file_id, n.generation) {
            e @ ReaderError::Released { .. } => {
                self.release_slots();
                // One below it that left with no record would hold the prefix back.
                while let Some(low) = self.caches.spans().and_then(|s| s.present().next())
                    && low < slot
                    && !self.slot_there(low, &Seen::none())
                    && matches!(self.slot_unrecorded(low, mark), Left::Forgotten)
                {
                    self.release_slots();
                }
                Left::Released(e)
            }
            ReaderError::SegmentMissing { .. } => {
                self.release_slots();
                self.slot_unrecorded(slot, mark)
            }
            _ => Left::Stays,
        }
    }

    /// [`LogReader::slot_left`] for one that the manifest, as held, does not name released.
    fn slot_unrecorded(&mut self, slot: u32, mark: &MarkSlot) -> Left {
        let served = self.served.contains_key(&mark.generation);
        let stays = |r: &LogReader, n: SegmentName| {
            let released = r.manifest.released.as_ref();
            (!served && r.caches.stood.contains(&n.file_id))
                || released.is_some_and(|p| p.segments.contains(&(n.generation, n.file_id)))
        };
        // Its absent neighbours go with it, so that the gap is between two that are there.
        let mut run = vec![slot];
        let mut beside = [None, None];
        for (down, there) in [true, false].into_iter().zip(&mut beside) {
            let mut at = slot;
            loop {
                let Some(spans) = self.caches.spans() else {
                    return Left::GivenUp;
                };
                if spans.name(at).is_none_or(|n| stays(self, n)) {
                    return Left::Stays;
                }
                let (below, above) = spans.neighbours(at);
                let Some(next) = (if down { below } else { above }) else {
                    break;
                };
                if self.slot_there(next, &Seen::none()) {
                    *there = Some(next);
                    break;
                }
                run.push(next);
                at = next;
            }
            if there.is_none() {
                break;
            }
        }
        // Read before any slot is forgotten: without them the gap could not be noted.
        let [below, above] = beside;
        let Some(ends) = self.ends_beside((below, above), (below.is_some(), below.is_some()))
        else {
            return Left::Stays;
        };
        for (i, &k) in run.iter().enumerate() {
            // The gap that stays is noted with the last of them.
            let ends = if i + 1 == run.len() {
                ends
            } else {
                (None, None)
            };
            let forget = |spans: &mut SealedSpans, room: &mut dyn FnMut(usize) -> bool| {
                spans.forget(k, ends, room)
            };
            if !self.caches.change(0, forget) {
                return Left::GivenUp;
            }
        }
        self.caches.vanished += 1;
        Left::Forgotten
    }

    /// Whether the segment of `slot` is there: by name, unless this call has read it.
    pub(super) fn slot_there(&self, slot: u32, seen: &Seen) -> bool {
        let name = self.caches.spans().and_then(|s| s.name(slot));
        seen.read(slot) || name.is_none_or(|n| !matches!(self.open_sealed(n), Ok(None)))
    }

    /// Judges the gaps between neighbouring slots, and the one from the last slot to the first segment of the tail, as
    /// [`LogReader::range_hole`] does, but for those below segment `from`. One that recorded losses cover is dropped for
    /// good.
    pub(super) fn judge_slots(
        &mut self,
        mark: &MarkSlot,
        lost: &dyn Fn(u64, u64, u64) -> bool,
        from: u64,
        seen: &Seen,
    ) -> Result<Gaps, ReaderError> {
        let next = match seen.tail.first() {
            Some(&n) => self.base_by_name(n)?.map(|base| (n, base)),
            None => None,
        };
        let mut k = 0;
        loop {
            let Some(spans) = self.caches.spans() else {
                return Ok(Gaps::GivenUp);
            };
            let held = spans.holes().get(k).copied();
            let edge = || {
                let (n, base) = next.filter(|_| k == spans.holes().len())?;
                Hole::between(&spans.end()?, n.generation, n.file_id, base)
            };
            let Some(hole) = held.or_else(edge) else {
                return Ok(Gaps::Explained);
            };
            let past = hole.generation == mark.generation && hole.file_id > mark.file_id;
            if past || hole.prev < from {
                k += 1;
                continue;
            }
            let n = SegmentName {
                generation: hole.generation,
                file_id: hole.file_id,
                sealed: held.is_some(),
            };
            match self.judge_between(hole.prev, n, (hole.first, hole.last), lost) {
                Ok(Some(Judged::Covered)) if held.is_some() => {
                    if let Some(slots) = &mut self.caches.slots {
                        slots.spans.explain(&hole);
                    }
                    continue;
                }
                Ok(None | Some(Judged::Covered | Judged::Released)) => {
                    k += 1;
                    continue;
                }
                Ok(Some(Judged::Hole { .. })) => {}
                Err(ReaderError::SegmentMissing { file_id }) => {
                    if let e @ ReaderError::Released { .. } =
                        self.missing_or_released(file_id, hole.generation)
                    {
                        self.release_slots();
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
            // A segment beside it may have left since: the gap is then another, or none.
            let mut left = false;
            for id in [hole.prev, hole.file_id] {
                let Some(slot) = self.caches.spans().and_then(|s| s.slot_of(id)) else {
                    continue;
                };
                if !self.slot_there(slot, seen) {
                    match self.slot_left(slot, mark) {
                        Left::Released(e) => return Err(e),
                        Left::GivenUp => return Ok(Gaps::GivenUp),
                        Left::Forgotten => left = true,
                        Left::Stays => {}
                    }
                }
            }
            if left {
                k = 0;
                continue;
            }
            for file_id in (hole.prev + 1..hole.file_id).take(TRIED) {
                if let Some((n, _)) = self.probe(file_id, hole.generation)?
                    && self.verified.copy_of(n).is_none()
                {
                    return Ok(Gaps::Again);
                }
            }
            return Ok(Gaps::Stand);
        }
    }

    /// Marks incomplete each range that could need the segment of `slot`, which is gone (Q-12696).
    pub(super) fn needs_slot(&self, slot: u32, n: SegmentName, p: &mut Plan<'_>) {
        let index = self.caches.index.get(&n.file_id);
        let index = index.and_then(|c| c.value.as_ref());
        for (i, w) in p.wanted.iter().enumerate() {
            let needs = match (index, self.caches.spans()) {
                (Some(s), _) => meets(s, w),
                (None, Some(spans)) => spans
                    .candidates(&[*w], p.within.above, p.within.upto)
                    .binary_search(&slot)
                    .is_ok(),
                (None, None) => true,
            };
            p.out.complete[i] &= !needs;
        }
    }

    /// Has the manifest's record of what was released below segment `first`, the lowest, for
    /// [`LogReader::released_below`].
    pub(in crate::reader) fn learn_released(
        &mut self,
        first: Option<SegmentName>,
    ) -> Result<(), ReaderError> {
        let whole = match first {
            Some(n) => n.generation == 0 && self.base_by_name(n)? == Some(1),
            None => false,
        };
        if !whole {
            let _ = self.take_manifest();
        }
        Ok(())
    }

    /// The epoch of the record that the manifest, as held, gives for released positions above `above` and below the
    /// lowest segment, `first`, unless the caller serves them.
    pub(in crate::reader) fn released_below(
        &mut self,
        first: Option<SegmentName>,
        above: Option<Position>,
    ) -> Option<u64> {
        let released = self.manifest.released.as_ref()?;
        let &low = released.segments.first()?;
        let record = Some(released.record);
        let Some(n) = first else {
            return record;
        };
        if low >= (n.generation, n.file_id) {
            return None;
        }
        let base = match self.caches.slots.as_ref().and_then(|s| s.low) {
            Some((id, base)) if id == n.file_id => base,
            _ => self.base_by_name(n).ok().flatten(),
        };
        if let Some(slots) = &mut self.caches.slots {
            slots.low = Some((n.file_id, base));
        }
        let below = base.map(|b| Position {
            generation: n.generation,
            sequence: b.saturating_sub(1),
        });
        let alone = low.0 == n.generation;
        let answered = below.is_some_and(|b| {
            let served = self.served.get(&b.generation).copied().unwrap_or(0);
            above.is_some_and(|a| a >= b) || (alone && b.sequence <= served)
        });
        record.filter(|_| !answered)
    }
}
