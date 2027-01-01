//! Holes that only a lookup's reads show: after a segment without a trailer, whose end a scan finds, and below the
//! lowest segment (Q-7517, Q-7092).

use super::gaps::Gaps;
use super::plan::{Plan, past_mark};
use super::slots::Seen;
use super::*;
use crate::reader::commits::{AsOf, CommitFind};
use crate::reader::hole::Standing;
use crate::reader::missing_end::Held;

/// The position holes are asked for above, and the regions the caller takes as lost.
type Asked<'a> = (Option<Position>, &'a dyn Fn(u64, u64, u64) -> bool);

impl LogReader {
    /// Keeps where the good batches of `n`, which has no trailer that reads, end, once `map` holds a scan of all of it.
    /// `held_lost`: the caller holds what follows them lost.
    pub(super) fn note_end(
        &self,
        n: SegmentName,
        f: &dyn crate::fs::FsFile,
        map: &SegmentMap,
        held_lost: bool,
    ) {
        let key = (n.generation, n.file_id);
        let own = map.batches.iter().rfind(|b| b.generation == n.generation);
        // With no batch left and a header that no longer reads, the end noted while it did still holds.
        let last = own.map(|b| b.last).or_else(|| {
            let base = self.segment_base(n, f).ok().flatten();
            let before = || self.verified.scanned(key).map(|s| s.last);
            base.map(|b| b.saturating_sub(1)).or_else(before)
        });
        if let Some(last) = last {
            self.verified.set_scanned(key, Scanned { last, held_lost });
        }
    }

    /// RC-8, after the seal indexes are read (their trailers give each sealed segment's last sequence): a hole beside two
    /// segments that nothing explains leaves every range incomplete, and so does the end of an earlier generation in no
    /// segment (Q-13639). `all`: the segments listed, or those past the summary.
    pub(super) fn judge_range(
        &mut self,
        all: &[SegmentName],
        p: &mut Plan<'_>,
    ) -> Result<Gaps, ReaderError> {
        let (above, mark) = (p.within.above, p.mark);
        if let Some(s) = self.range_hole(all, p.walked, above, p.lost)? {
            if s.missing.is_some_and(|id| self.lacks(id, all, p)) {
                return Ok(Gaps::Again);
            }
            let told = (&mut p.out.hole, &mut p.out.complete[..]);
            self.take_standing(s, mark.segment(), told)?;
            if !s.held_lost {
                return Ok(Gaps::Stand);
            }
        }
        let held = Held {
            spans: self.caches.spans().filter(|_| !p.walked),
            all,
            from: p.from,
        };
        match self.ends_missing(&held, &mark, above, p.lost) {
            Ok(false) => Ok(Gaps::Explained),
            Ok(true) => Ok(Gaps::Stand),
            Err(ReaderError::SegmentMissing { file_id }) => {
                if self.lacks(file_id, all, p) {
                    return Ok(Gaps::Again);
                }
                self.unless_released(file_id, mark.generation)?;
                Ok(Gaps::Stand)
            }
            Err(e) => Err(e),
        }
    }

    /// Whether the summary and `all`, the segments past it, lack segment `file_id`, which is there.
    fn lacks(&self, file_id: u64, all: &[SegmentName], p: &Plan<'_>) -> bool {
        let there = |g| matches!(self.stands(file_id, g), Ok(true));
        !p.walked && !self.holds_slot(file_id, all) && (0..=p.mark.generation).any(there)
    }

    /// The holes between the segments `names`, for the position as of a time.
    pub(in crate::reader) fn judge_as_of(
        &mut self,
        names: &[SegmentName],
        asked: &AsOf<'_>,
        out: &mut CommitFind,
    ) -> Result<(), ReaderError> {
        match self.range_hole(names, false, None, asked.lost)? {
            None => Ok(()),
            Some(s) => {
                let complete = std::slice::from_mut(&mut out.complete);
                self.take_standing(s, asked.mark.segment(), (&mut out.hole, complete))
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
        mark: (u32, u64),
        (hole, complete): (&mut Option<LookupHole>, &mut [bool]),
    ) -> Result<(), ReaderError> {
        if let Some(file_id) = s.missing
            && let e @ ReaderError::Released { .. } = self.missing_or_released(file_id, mark.0)
        {
            self.release_slots(mark);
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

    /// The hole below the lowest segment of each generation among the slots and `tail`; `Again` where one that is there
    /// is missing from both.
    pub(super) fn judge_bottoms(
        &mut self,
        tail: &[SegmentName],
        p: &mut Plan<'_>,
    ) -> Result<Gaps, ReaderError> {
        let mut lows = self.lows(tail);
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
                let stands = self.range_hole(&[n], true, p.within.above, p.lost)?;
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
                                        self.release_slots(p.mark.segment());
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
                            self.take_standing(s, p.mark.segment(), told)?;
                            if !s.held_lost && !left && self.one_below(n)? {
                                return Ok(Gaps::Again);
                            }
                        }
                        break;
                    }
                }
            }
        }
        Ok(Gaps::Explained)
    }

    /// The lowest segment of each generation among the slots and `tail`.
    pub(super) fn lows(&self, tail: &[SegmentName]) -> Vec<SegmentName> {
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
        lows
    }

    /// Whether a segment of the generation of `n`, the lowest known, is there below it, for the reader to take.
    fn one_below(&self, n: SegmentName) -> Result<bool, ReaderError> {
        let from = match self.past {
            Some(p) if p.0 == n.generation => p.1 + 1,
            _ => 1,
        };
        self.there_below(n, from)
    }

    /// Whether a segment of the generation of `n` with an id from `from` up to its own is there, one the summary lacks.
    pub(super) fn there_below(&self, n: SegmentName, from: u64) -> Result<bool, ReaderError> {
        let released = self.manifest.released.as_ref();
        for id in (from..n.file_id).rev().take(TRIED) {
            if released.is_none_or(|r| !r.segments.contains(&(n.generation, id)))
                && let Some((found, _)) = self.probe(id, n.generation)?
                && self.verified.copy_of(found).is_none()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether a segment is there again between those of `pair`, which the summary holds side by side.
    pub(super) fn back_between(&self, pair: &[SegmentName; 2]) -> Result<bool, ReaderError> {
        let [p, n] = pair;
        Ok(p.generation == n.generation && self.there_below(*n, p.file_id + 1)?)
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

    /// The next segment of the summary below segment `file_id` that is there.
    pub(super) fn kept_below(&self, file_id: u64) -> Option<SegmentName> {
        let spans = self.caches.spans()?;
        let mut at = spans.slot_of(file_id)?;
        loop {
            at = spans.neighbours(at).0?;
            if self.slot_there(at, &Seen::none()) {
                return spans.name(at);
            }
        }
    }

    /// Names in `hole` the positions of slot `file_id`, whose segment is gone and is still missed.
    pub(super) fn name_gone(
        &self,
        file_id: u64,
        tail: &[SegmentName],
        asked: Option<Position>,
        lost: &dyn Fn(u64, u64, u64) -> bool,
        hole: &mut Option<LookupHole>,
    ) -> Result<(), ReaderError> {
        let below = self.kept_below(file_id);
        if let Some(above) = self.next_there(file_id, tail)
            && hole.is_none()
        {
            let beside: Vec<_> = below.into_iter().chain([above]).collect();
            *hole = self
                .range_hole(&beside, below.is_none(), asked, lost)?
                .map(|s| s.hole);
        }
        Ok(())
    }

    /// The holes after those of the segments `ends` whose end a scan found and that the summary holds; `tail`: the
    /// segments past it. `Again` where one is there between the two a hole stands between.
    pub(super) fn judge_ends(
        &mut self,
        ends: &[(u32, u64)],
        tail: &[SegmentName],
        p: &mut Plan<'_>,
    ) -> Result<Gaps, ReaderError> {
        let asked = (p.within.above, p.lost);
        for pair in self.end_pairs(ends, tail) {
            let some = p.out.complete.iter().any(|c| *c);
            self.judge_pair(&pair, asked, p.mark.segment(), &mut p.out)?;
            let stands = some && !p.out.complete.iter().any(|c| *c);
            if stands && self.back_between(&pair)? {
                return Ok(Gaps::Again);
            }
        }
        Ok(Gaps::Explained)
    }

    fn judge_pair(
        &mut self,
        pair: &[SegmentName; 2],
        (above, lost): Asked<'_>,
        mark: (u32, u64),
        out: &mut Lookup,
    ) -> Result<(), ReaderError> {
        match self.range_hole(pair, false, above, lost) {
            Ok(None) => Ok(()),
            Ok(Some(s)) => self.take_standing(s, mark, (&mut out.hole, &mut out.complete)),
            // Where the end lies cannot be told: no range is known whole.
            Err(ReaderError::Io { .. }) => {
                out.complete.fill(false);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// The holes after the segments `read`, whose reads through their series batches failed and which were then read
    /// whole.
    pub(super) fn judge_reread(
        &mut self,
        read: &[SegmentName],
        asked: Asked<'_>,
        mark: (u32, u64),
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
                self.judge_pair(&[n, next], asked, mark, out)?;
            }
        }
        Ok(())
    }
}
