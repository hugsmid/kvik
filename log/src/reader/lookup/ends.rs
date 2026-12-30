//! Holes that only a lookup's reads show: after a segment without a trailer, whose end a scan finds, and below the
//! lowest segment (Q-7517, Q-7092).

use super::plan::{Plan, past_mark};
use super::slots::Seen;
use super::*;
use crate::reader::commits::CommitFind;
use crate::reader::hole::Standing;

impl LogReader {
    /// Keeps where the good batches of `n` end, once `map` holds a scan of all of it, if it has no trailer that reads.
    pub(super) fn note_end(&self, n: SegmentName, f: &dyn crate::fs::FsFile, map: &SegmentMap) {
        if n.sealed && trailer_of(f).is_some() {
            return;
        }
        let Ok(Some(base)) = self.segment_base(n, f) else {
            return;
        };
        let own = map.batches.iter().rfind(|b| b.generation == n.generation);
        let end = own.map_or(0, |b| b.end);
        self.verified.set_scanned(
            (n.generation, n.file_id),
            Scanned {
                last: own.map_or(base.saturating_sub(1), |b| b.last),
                region: map.regions.last().is_some_and(|r| r.0 >= end),
            },
        );
    }

    /// The holes of `names`, consecutive segments, after they are read: one leaves every range incomplete (RC-8).
    pub(super) fn judge_range(
        &mut self,
        names: &[SegmentName],
        bottom: bool,
        lost: &dyn Fn(u64, u64, u64) -> bool,
        generation: u32,
        out: &mut Lookup,
    ) -> Result<(), ReaderError> {
        match self.range_hole(names, bottom, lost)? {
            None => Ok(()),
            Some(s) => self.take_standing(s, generation, (&mut out.hole, &mut out.complete)),
        }
    }

    /// [`LogReader::judge_range`] for the position as of a time.
    pub(in crate::reader) fn judge_as_of(
        &mut self,
        names: &[SegmentName],
        lost: &dyn Fn(u64, u64, u64) -> bool,
        generation: u32,
        out: &mut CommitFind,
    ) -> Result<(), ReaderError> {
        match self.range_hole(names, false, lost)? {
            None => Ok(()),
            Some(s) => {
                let complete = std::slice::from_mut(&mut out.complete);
                self.take_standing(s, generation, (&mut out.hole, complete))
            }
        }
    }

    /// The pairs of slots, or a slot and the first of `tail`, that a segment among `ends` begins.
    pub(super) fn end_pairs(
        &self,
        ends: &[(u32, u64)],
        tail: &[SegmentName],
    ) -> Vec<[SegmentName; 2]> {
        let pair = |&(g, id): &(u32, u64)| {
            let s = self.caches.spans()?;
            let slot = s
                .slot_of(id)
                .filter(|&k| self.slot_there(k, &Seen::none()))?;
            let n = s.name(slot).filter(|n| n.generation == g)?;
            Some([n, self.next_there(id, tail)?])
        };
        ends.iter().filter_map(pair).collect()
    }

    fn take_standing(
        &mut self,
        s: Standing,
        generation: u32,
        (hole, complete): (&mut Option<LookupHole>, &mut [bool]),
    ) -> Result<(), ReaderError> {
        if let Some(file_id) = s.missing
            && let e @ ReaderError::Released { .. } = self.missing_or_released(file_id, generation)
        {
            self.release_slots();
            return Err(e);
        }
        if s.held_lost {
            hole.get_or_insert(s.hole);
            return Ok(());
        }
        // One still told as lost gives way to one that stands.
        if hole.is_none() || complete.iter().any(|c| *c) {
            *hole = Some(s.hole);
        }
        complete.fill(false);
        // The segments before it are read again: one put back since may be as long as the one it replaces.
        for (g, id) in self.verified.all_scanned() {
            if g == s.hole.first.generation && id < s.hole.file_id {
                self.caches.drop_segment(id);
            }
        }
        Ok(())
    }

    /// The hole below the lowest segment of each generation among the slots and `tail`.
    pub(super) fn judge_bottoms(
        &mut self,
        tail: &[SegmentName],
        p: &mut Plan<'_>,
    ) -> Result<(), ReaderError> {
        let mut lows: Vec<SegmentName> = Vec::new();
        if let Some(spans) = self.caches.spans() {
            let slots = spans.lowest_of_each().into_iter();
            lows.extend(slots.filter_map(|k| spans.name(k)));
        }
        for n in tail {
            if lows.iter().all(|l| l.generation != n.generation) {
                lows.push(*n);
            }
        }
        lows.retain(|n| !past_mark(n, &p.mark));
        for mut n in lows {
            loop {
                let slot = self.caches.spans().and_then(|s| s.slot_of(n.file_id));
                // Let go since `lows` was taken, by a release that another slot outlived.
                if slot.is_none() && !tail.contains(&n) {
                    if let e @ ReaderError::Released { .. } =
                        self.missing_or_released(n.file_id, n.generation)
                    {
                        return Err(e);
                    }
                    let Some(next) = self.lowest_now(n.generation, tail) else {
                        break;
                    };
                    n = next;
                    continue;
                }
                let stands = self.range_hole(&[n], true, p.lost)?;
                if stands.is_none() && self.verified.base((n.generation, n.file_id)).is_some() {
                    break;
                }
                // Of one that left since, the next one tells.
                let left = slot.is_some_and(|k| !self.slot_there(k, &Seen::none()));
                match self.next_there(n.file_id, tail).filter(|_| left) {
                    Some(next) if next.generation == n.generation => n = next,
                    _ => {
                        if let Some(s) = stands {
                            // None of its generation is there: as a new reader is told, unless this one knows more
                            // (Q-13248).
                            if left {
                                match self.missing_or_released(n.file_id, n.generation) {
                                    e @ ReaderError::Released { .. } => {
                                        self.release_slots();
                                        let spans = self.caches.spans();
                                        if spans.and_then(|s| s.slot_of(n.file_id)).is_none() {
                                            return Err(e);
                                        }
                                    }
                                    ReaderError::SegmentMissing { file_id }
                                        if !self.caches.stood.contains_key(&file_id) =>
                                    {
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                            let told = (&mut p.out.hole, &mut p.out.complete[..]);
                            self.take_standing(s, p.mark.generation, told)?;
                        }
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// The lowest segment of `generation` that the summary, else `tail`, holds; `None` once the summary was given up.
    fn lowest_now(&self, generation: u32, tail: &[SegmentName]) -> Option<SegmentName> {
        let spans = self.caches.spans()?;
        let slots = spans.lowest_of_each().into_iter();
        let mut held = slots.filter_map(|k| spans.name(k));
        let of = |n: &SegmentName| n.generation == generation;
        held.find(of).or_else(|| tail.iter().copied().find(of))
    }

    /// The first segment above slot `file_id` that is there: a slot's, else the first of `tail`.
    fn next_there(&self, file_id: u64, tail: &[SegmentName]) -> Option<SegmentName> {
        let spans = self.caches.spans()?;
        let mut at = spans.slot_of(file_id)?;
        while let Some(next) = spans.neighbours(at).1 {
            if self.slot_there(next, &Seen::none()) {
                return spans.name(next);
            }
            at = next;
        }
        tail.first().copied()
    }

    /// Names in `hole` the positions of slot `file_id`, whose segment is gone and is still missed.
    pub(super) fn name_gone(
        &self,
        file_id: u64,
        tail: &[SegmentName],
        lost: &dyn Fn(u64, u64, u64) -> bool,
        hole: &mut Option<LookupHole>,
    ) -> Result<(), ReaderError> {
        let below = self.caches.spans().and_then(|s| {
            let mut at = s.slot_of(file_id)?;
            loop {
                at = s.neighbours(at).0?;
                if self.slot_there(at, &Seen::none()) {
                    return s.name(at);
                }
            }
        });
        if let Some(above) = self.next_there(file_id, tail)
            && hole.is_none()
        {
            let beside: Vec<_> = below.into_iter().chain([above]).collect();
            *hole = self
                .range_hole(&beside, below.is_none(), lost)?
                .map(|s| s.hole);
        }
        Ok(())
    }

    /// The holes after those of the segments `ends` whose end a scan found and that the summary holds; `tail`: the
    /// segments past it.
    pub(super) fn judge_ends(
        &mut self,
        ends: &[(u32, u64)],
        tail: &[SegmentName],
        lost: &dyn Fn(u64, u64, u64) -> bool,
        generation: u32,
        out: &mut Lookup,
    ) -> Result<(), ReaderError> {
        for pair in self.end_pairs(ends, tail) {
            self.judge_range(&pair, false, lost, generation, out)?;
        }
        Ok(())
    }

    /// The holes after the segments `read`, whose reads through their series batches failed and which were then read
    /// whole.
    pub(super) fn judge_reread(
        &mut self,
        read: &[SegmentName],
        lost: &dyn Fn(u64, u64, u64) -> bool,
        generation: u32,
        out: &mut Lookup,
    ) -> Result<(), ReaderError> {
        for &n in read {
            let key = (n.generation, n.file_id);
            if self.verified.scanned(key).is_none() {
                continue;
            }
            let next = match self.next_there(n.file_id, &[]) {
                Some(next) => Some(next),
                None => {
                    let listed = self.caches.listed.iter().flatten();
                    let above: Vec<u64> = listed.copied().filter(|&id| id > n.file_id).collect();
                    let mut there = None;
                    for id in above {
                        there = self.probe(id, n.generation)?.map(|o| o.0);
                        if there.is_some() {
                            break;
                        }
                    }
                    there
                }
            };
            if let Some(next) = next {
                self.judge_range(&[n, next], false, lost, generation, out)?;
            }
        }
        Ok(())
    }
}
