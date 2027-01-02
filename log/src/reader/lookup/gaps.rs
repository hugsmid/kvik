//! What a lookup makes of segments that left since the summary took them, and of the gaps between those that stand.

use std::ops::Bound;

use super::plan::{Plan, meets};
use super::slots::{Seen, TRIED};
use super::*;
use crate::header::FileHeader;
use crate::mark::MarkSlot;
use crate::reader::continuity::{Judged, passed_over};
use crate::reader::hole::Between;
use crate::reader::spans::{Hole, SealedSpans};

/// What became of a slot whose segment is absent by name.
pub(super) enum Left {
    /// The manifest names it released, and every slot before it (L4).
    Released(ReaderError),
    /// Nothing says why, and nothing was taken from it: its slot is gone, and its neighbours' gap is a new one.
    Forgotten,
    /// Nothing says why, and every position below this slot is at or below those asked for: the call does not need it,
    /// and it stays for one that may (Q-12942).
    Below(u32),
    /// It may be needed: a fact was taken from it and its loss is not recorded (Q-1066, Q-13254), or what is around it
    /// cannot be told now.
    Stays,
    /// There is no summary any more, and the call walks.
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
    /// Judges a slot whose segment is absent under its name, for a call that asks for positions above `above` alone.
    pub(super) fn slot_left(
        &mut self,
        slot: u32,
        mark: &MarkSlot,
        above: Option<Position>,
    ) -> Left {
        let Some(n) = self.caches.spans().and_then(|s| s.name(slot)) else {
            return Left::Stays;
        };
        match self.missing_or_released(n.file_id, n.generation) {
            e @ ReaderError::Released { .. } => {
                self.release_slots(mark.segment());
                Left::Released(e)
            }
            ReaderError::SegmentMissing { .. } => {
                self.release_slots(mark.segment());
                match above.and_then(|a| self.next_below(slot, a)) {
                    Some(next) => Left::Below(next),
                    None => self.forget_run(slot, mark.generation, false, mark.segment()),
                }
            }
            _ => Left::Stays,
        }
    }

    /// The next slot after `slot` whose segment is there, when that begins at or below the position after `above`.
    fn next_below(&self, slot: u32, above: Position) -> Option<u32> {
        let spans = self.caches.spans()?;
        let mut next = spans.neighbours(slot).1?;
        while !self.slot_there(next, &Seen::none()) {
            next = spans.neighbours(next).1?;
        }
        let n = spans.name(next)?;
        let before = Position {
            generation: n.generation,
            sequence: self.base_by_name(n).ok()??.checked_sub(1)?,
        };
        (before <= above).then_some(next)
    }

    /// Lets every slot go whose segment is absent and that the manifest, as held, names released, and forgets that facts
    /// were taken from them (L4).
    pub(in crate::reader) fn release_slots(&mut self, mark: (u32, u64)) {
        self.release_front();
        let highest = |r: &LogReader| Some(r.manifest.released.as_ref()?.segments.last()?.1);
        // One below them that left with no record would hold the front back.
        let lowest = |r: &LogReader| {
            let spans = r.caches.spans()?;
            let low = spans.present().next()?;
            Some((low, spans.name(low)?))
        };
        while let Some((low, n)) = lowest(self)
            && highest(self).is_some_and(|id| n.file_id < id)
            && !self.slot_there(low, &Seen::none())
            && matches!(
                self.forget_run(low, n.generation, false, mark),
                Left::Forgotten
            )
        {
            self.release_front();
        }
        self.release_past(mark);
    }

    /// Those past the lowest slot: a release of a restored store's own segments leaves the ones it was restored with
    /// below them. All go at once, for a caller that looks up once more only (Q-12837).
    fn release_past(&mut self, mark: (u32, u64)) {
        let (Some(released), Some(spans)) = (&self.manifest.released, self.caches.spans()) else {
            return;
        };
        let low = spans.present().next().and_then(|k| spans.name(k));
        let Some(low) = low.map(|n| (n.generation, n.file_id)) else {
            return;
        };
        let past = released.segments.range(low..);
        let past: Vec<_> = past
            .filter_map(|&(generation, id)| Some((spans.slot_of(id)?, generation)))
            .collect();
        for (slot, generation) in past {
            let stays = self.caches.spans().is_some_and(|s| s.is_present(slot));
            if stays && !self.slot_there(slot, &Seen::none()) {
                self.forget_run(slot, generation, true, mark);
            }
        }
    }

    /// Forgets an absent slot and the absent ones beside it; with `released`, also those that the manifest, as held,
    /// names released, which are not counted as vanished and go alone where one beside them has to stay.
    fn forget_run(&mut self, slot: u32, generation: u32, released: bool, mark: (u32, u64)) -> Left {
        let served = self.served.contains_key(&generation);
        let named = |r: &LogReader, n: SegmentName| {
            let of = r.manifest.released.as_ref();
            of.is_some_and(|p| p.segments.contains(&(n.generation, n.file_id)))
        };
        let stays = |r: &LogReader, n: SegmentName| {
            if named(r, n) {
                !released
            } else {
                // Q-13151: with recorded losses over all of it, only its gap counts, which the caller judges.
                let lost = || matches!(r.wholly_lost(n.file_id, n.generation, mark), Ok(true));
                !served && r.caches.stood.contains_key(&n.file_id) && !lost()
            }
        };
        // Its absent neighbours go with it, so that the gap is between two that are there.
        let mut run = vec![slot];
        let mut beside = [None, None];
        let mut held = false;
        let mut bottom = false;
        'run: for (down, there) in [true, false].into_iter().zip(&mut beside) {
            let mut at = slot;
            loop {
                let Some(spans) = self.caches.spans() else {
                    return Left::GivenUp;
                };
                if spans.name(at).is_none_or(|n| stays(self, n)) {
                    if bottom && at != slot {
                        // No gap is noted at the bottom, so it need not go too.
                        run.pop();
                        break;
                    }
                    if released && at != slot {
                        held = true;
                        break 'run;
                    }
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
            bottom |= down && there.is_none();
        }
        let names = run
            .iter()
            .filter_map(|&k| self.caches.spans().and_then(|s| s.name(k)));
        let (gone, mut vanished): (Vec<_>, Vec<_>) = names.partition(|&n| named(self, n));
        let floored = self
            .caches
            .slots
            .as_ref()
            .is_some_and(|s| s.floor.is_some());
        if floored && !held && beside[0].is_none() && !vanished.is_empty() {
            // The segments below the floor are not known: the gap before `above` would go unnoted (Q-13723).
            self.caches.drop_slots();
            return Left::GivenUp;
        }
        // Read before any slot is forgotten: without them the gap could not be noted. One that records alone made
        // needs none: a caller that does not serve it is told ([`LogReader::released_past`]).
        let [below, above] = beside;
        let generation = |k: Option<u32>| Some(self.caches.spans()?.name(k?)?.generation);
        // No gap is noted between generations, whatever follows: the ends beside it are then not needed.
        let next = above.or(run.iter().max().copied());
        let gap = below.is_some() && generation(below) == generation(next);
        let ends = (!held)
            .then(|| self.ends_beside((below, above), (gap, gap)))
            .flatten();
        let alone = ends.is_none();
        let ends = match ends {
            Some(ends) => ends,
            None if released || vanished.is_empty() => {
                vanished.clear();
                run.retain(|&k| {
                    let n = self.caches.spans().and_then(|s| s.name(k));
                    n.is_some_and(|n| named(self, n))
                });
                (None, None)
            }
            None if vanished
                .iter()
                .all(|n| matches!(self.wholly_lost(n.file_id, n.generation, mark), Ok(true))) =>
            {
                // Nothing is missing that the summary would have to note: it is built again without them (Q-13994).
                self.caches.drop_slots();
                return Left::GivenUp;
            }
            None => return Left::Stays,
        };
        for (i, &k) in run.iter().enumerate() {
            // The gap that stays is noted with the last of them.
            let ends = if i + 1 == run.len() {
                ends
            } else {
                (None, None)
            };
            if alone && !self.end_as_released(k) {
                return Left::GivenUp;
            }
            let forget = |spans: &mut SealedSpans, room: &mut dyn FnMut(usize) -> bool| {
                if alone {
                    spans.let_go(k, room)
                } else {
                    spans.forget(k, ends, room)
                }
            };
            if !self.caches.change(0, forget) {
                return Left::GivenUp;
            }
        }
        self.caches.vanished += u64::from(!vanished.is_empty());
        for n in gone.into_iter().chain(vanished.iter().copied()) {
            self.caches.stood.remove(&n.file_id);
            self.caches.drop_segment(n.file_id);
        }
        self.caches.note_away(vanished);
        Left::Forgotten
    }

    /// Notes the gap after a slot whose last sequence never read, from past the end of the released prefix it is part of;
    /// `false` if there is no summary any more.
    fn end_as_released(&mut self, slot: u32) -> bool {
        let Some(spans) = self.caches.spans() else {
            return false;
        };
        let through = self.manifest.released.as_ref().and_then(|r| r.through);
        let of = spans.name(slot).map(|n| n.generation);
        let Some(last) = through.filter(|t| Some(t.generation) == of && !spans.knows(slot).1)
        else {
            return true;
        };
        let next = spans.neighbours(slot).1.and_then(|k| spans.name(k));
        let above = next.and_then(|n| self.base_by_name(n).ok().flatten());
        self.caches.change(0, |spans, room| {
            spans.reend(slot, Some(last.sequence), above, room)
        })
    }

    /// Whether the segment of `slot` is there: by name, unless this call has read it.
    pub(super) fn slot_there(&self, slot: u32, seen: &Seen) -> bool {
        let name = self.caches.spans().and_then(|s| s.name(slot));
        seen.read(slot) || name.is_none_or(|n| !matches!(self.open_sealed(n), Ok(None)))
    }

    /// Judges the gaps between neighbouring slots, and the one from the last slot to the first segment of the tail, as
    /// [`LogReader::range_hole`] does with `above`, but for those below segment `from`. One that recorded losses cover is
    /// dropped for good. `noted` takes the first that stands, else the first that the caller holds lost.
    pub(super) fn judge_slots(
        &mut self,
        mark: &MarkSlot,
        lost: &dyn Fn(u64, u64, u64) -> bool,
        from: u64,
        above: Option<Position>,
        seen: &Seen,
        noted: &mut Option<LookupHole>,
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
            if past || hole.prev < from || passed_over(hole.generation, hole.last, above) {
                k += 1;
                continue;
            }
            let n = SegmentName {
                generation: hole.generation,
                file_id: hole.file_id,
                sealed: held.is_some(),
            };
            let gap = (hole.first, hole.last);
            let stands = match self.judge_between(Some(hole.prev), n, gap, lost)? {
                Between::Explained(Judged::Covered) if held.is_some() => {
                    if let Some(slots) = &mut self.caches.slots {
                        slots.spans.explain(&hole);
                    }
                    continue;
                }
                Between::Served | Between::Explained(_) => {
                    k += 1;
                    continue;
                }
                Between::Stands(s) => s,
            };
            if let Some(file_id) = stands.missing {
                // With the slot below it gone too, that one is judged first: told alone, this would be the answer to
                // every lookup.
                let below = self.caches.spans().and_then(|s| s.slot_of(hole.prev));
                if below.is_none_or(|k| self.slot_there(k, seen))
                    && let Err(e) = self.unless_released(file_id, hole.generation)
                {
                    self.release_slots(mark.segment());
                    return Err(e);
                }
            }
            if stands.held_lost {
                noted.get_or_insert(stands.hole);
                k += 1;
                continue;
            }
            // A segment beside it may have left since: the gap is then another, or none.
            let mut left = false;
            for id in [hole.prev, hole.file_id] {
                let Some(slot) = self.caches.spans().and_then(|s| s.slot_of(id)) else {
                    continue;
                };
                if !self.slot_there(slot, seen) {
                    match self.slot_left(slot, mark, None) {
                        Left::Released(e) => return Err(e),
                        Left::GivenUp => return Ok(Gaps::GivenUp),
                        Left::Forgotten => left = true,
                        Left::Below(_) | Left::Stays => {}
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
            *noted = Some(stands.hole);
            return Ok(Gaps::Stand);
        }
    }

    /// Forgets where the sealed segment `n` ended, as it was replaced under its name by one that ends elsewhere, and
    /// notes the gap after it again from the files as they are.
    pub(super) fn end_moved(&mut self, n: SegmentName) {
        self.verified.forget((n.generation, n.file_id));
        self.caches.drop_index(n.file_id);
        let Some(spans) = self.caches.spans() else {
            return;
        };
        let Some(slot) = spans.slot_of(n.file_id) else {
            return;
        };
        let beside = (Some(slot), spans.neighbours(slot).1);
        let Some((last, above)) = self.ends_beside(beside, (true, true)) else {
            // The gap cannot be noted, and the summary may not go on without it.
            self.caches.drop_slots();
            return;
        };
        self.caches
            .change(0, |spans, room| spans.reend(slot, last, above, room));
    }

    /// Whether nothing is missing between the sealed segment `n`, once [`LogReader::end_moved`], and the next one
    /// present up to `mark`, the mark's generation and segment, but what recorded losses hold or a hole at or
    /// below `above` (RC-8). An end that does not
    /// read is not judged, as in a new reader (Q-7517); where a read fails it cannot be told. `noted` takes one that is
    /// missing, or that the caller holds lost.
    pub(super) fn end_explained(
        &mut self,
        n: SegmentName,
        mark: (u32, u64),
        above: Option<Position>,
        lost: &dyn Fn(u64, u64, u64) -> bool,
        noted: &mut Option<LookupHole>,
    ) -> Result<bool, ReaderError> {
        let (generation, mark_file) = mark;
        let mut next = None;
        // A restored store has no segment of its own before its first commit.
        let end = if mark_file == 0 {
            n.file_id.saturating_add(TRIED as u64)
        } else {
            mark_file
        };
        let look = |id| match self.probe(id, n.generation)? {
            None if n.generation < generation => self.probe(id, generation),
            found => Ok(found),
        };
        let both = [n.generation, generation];
        let generations = &both[usize::from(n.generation == generation)..];
        let mut at = n.file_id;
        while let Some((found, f)) = self.next_by(at, (generation, end), generations, look)? {
            if found.generation != n.generation {
                break;
            }
            let base = match self.segment_base(found, &*f) {
                Err(ReaderError::Io { .. }) => return Ok(false),
                base => base?,
            };
            if base.is_some() || self.verified.copy_of(found).is_none() {
                next = Some(found);
                break;
            }
            at = found.file_id;
        }
        let Some(next) = next else {
            // The last of an older generation has no gap after it.
            return Ok(n.generation < generation);
        };
        let s = match self.range_hole(&[n, next], false, above, lost) {
            Ok(None) => return Ok(true),
            Ok(Some(s)) => s,
            Err(ReaderError::Io { .. }) => return Ok(false),
            Err(e) => return Err(e),
        };
        if let Some(file_id) = s.missing
            && let Err(e) = self.unless_released(file_id, n.generation)
        {
            self.release_slots(mark);
            return Err(e);
        }
        noted.get_or_insert(s.hole);
        Ok(s.held_lost)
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

    /// Has the manifest's record of what was released, for [`LogReader::released_of`] with `first`, the lowest segment,
    /// under a mark of `generation`: only a restored store releases above its lowest.
    pub(in crate::reader) fn learn_released(
        &mut self,
        first: Option<SegmentName>,
        generation: u32,
    ) -> Result<(), ReaderError> {
        let whole = match first {
            Some(n) => generation == 0 && self.base_by_name(n)? == Some(1),
            None => false,
        };
        if whole { Ok(()) } else { self.take_manifest() }
    }

    /// [`LogReader::learn_released`] for a summary. It has met the releases of the segments it held; one it lacks may have
    /// come back and been released since, with nothing in this call to ask for it (Q-13864). So the manifest is taken
    /// where that may be, and otherwise not.
    pub(super) fn learn_released_since(&mut self, mark: &MarkSlot) -> Result<(), ReaderError> {
        let slots = self.caches.slots.as_ref();
        let passed = self.away_may_be_released()
            || slots.is_some_and(|s| !s.unexplained.is_empty())
            // Nothing says where the older generations ended.
            || (mark.generation > 0 && self.cfg.set_aside.ends().is_empty());
        if passed {
            self.follow_manifest(self.local().is_some() && self.cfg.published.is_some())?;
        }
        Ok(())
    }

    /// Whether a forgotten segment may have been released since. A release takes the lowest segments of a generation, so
    /// not while one below it is there.
    fn away_may_be_released(&self) -> bool {
        let Some(slots) = &self.caches.slots else {
            return false;
        };
        let (spans, away) = (&slots.spans, &self.caches.away);
        // What lies below the floor is not asked for.
        let floor = slots.floor.map(|f| (f.last.generation, f.file_id));
        let mut next = away.range(floor.unwrap_or_default()..).next();
        while let Some(&(generation, id)) = next {
            let low = spans.first_of(generation);
            let below = low.and_then(|k| spans.name(k)).filter(|n| n.file_id < id);
            if below.is_none_or(|n| !self.header_reads(n)) {
                return true;
            }
            let after = Bound::Excluded((generation, u64::MAX));
            next = away.range((after, Bound::Unbounded)).next();
        }
        false
    }

    /// Whether the sealed segment `n` opens and its header reads: a release passes over an empty file.
    fn header_reads(&self, n: SegmentName) -> bool {
        let mut head = [0u8; HEADER_LEN];
        let file = self.open_sealed(n).ok().flatten();
        let got = file.and_then(|f| read_at_full(&*f, &mut head, 0).ok());
        got == Some(HEADER_LEN) && FileHeader::decode(&head).is_some()
    }

    /// The epoch of the record that the manifest, as held, gives for released positions above `above`, unless the
    /// caller serves them: those below the lowest segment, `first`, and those of the segments above it that are not
    /// `held`, by file id.
    pub(in crate::reader) fn released_of(
        &mut self,
        first: Option<SegmentName>,
        above: Option<Position>,
        held: &dyn Fn(&LogReader, u64) -> bool,
    ) -> Option<u64> {
        let below = self.released_below(first, above);
        below.or_else(|| self.released_past(first?, above, held))
    }

    /// [`LogReader::released_of`] for the segments above `from`.
    pub(in crate::reader) fn released_past(
        &self,
        from: SegmentName,
        above: Option<Position>,
        held: &dyn Fn(&LogReader, u64) -> bool,
    ) -> Option<u64> {
        let released = self.manifest.released.as_ref()?;
        let from = (from.generation, from.file_id);
        let mut past = (released.segments)
            .range((Bound::Excluded(from), Bound::Unbounded))
            .peekable();
        let &&(lowest, _) = past.peek()?;
        let through = released.through.filter(|_| !released.unranged);
        let answered = through.is_some_and(|t| {
            let served = self.served.get(&lowest).copied().unwrap_or(0);
            above.is_some_and(|a| a >= t) || (lowest == t.generation && t.sequence <= served)
        });
        (!answered && past.any(|&(_, id)| !held(self, id))).then_some(released.record)
    }

    fn released_below(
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
