//! Which segments a lookup reads, and its reads of those that are not left to [`Planned::run`].

use std::collections::HashSet;

use super::floor::Descent;
use super::gaps::{Gaps, Left};
use super::seal::Sealed;
use super::slots::{Seen, Step};
use super::*;
use crate::mark::MarkSlot;
use crate::reader::missing_end::Held;
use crate::reader::named::Met;

/// How often a lookup plans a segment again that was replaced since its index was read: no more for a file that never
/// stands still.
const PLANNED_AGAIN: u8 = 2;

/// A lookup while it is planned.
pub(super) struct Plan<'a> {
    pub(super) wanted: &'a [Wanted],
    pub(super) lost: &'a dyn Fn(u64, u64, u64) -> bool,
    pub(super) within: Within,
    pub(super) mark: MarkSlot,
    pub(super) budget: Budget,
    pub(super) out: Lookup,
    pub(super) jobs: Vec<Listed>,
    /// Made without the summary.
    pub(super) walked: bool,
    /// The segment its floor is, or 0: what is missing below it is not looked at.
    pub(super) from: u64,
}

/// What became of a plan by the summary.
enum Made {
    Whole,
    /// The summary, kept from an earlier call, lacks a segment that is there: it is dropped, and the lookup starts over
    /// from a new one.
    Lacks,
    /// There is no summary to have, and the call walks.
    NoSummary,
}

/// How far the segments the summary chose were read.
enum Chosen {
    /// To the last; whether slots left on the way.
    Read {
        left: bool,
    },
    OverBudget,
    GivenUp,
}

/// Whether a segment with the index `s` may hold a fact `w` wants.
pub(super) fn meets(s: &Sealed, w: &Wanted) -> bool {
    let of = of(&s.records, w.series_id).iter();
    of.into_iter().any(|r| r.min_t <= w.to && w.from <= r.max_t)
}

impl Plan<'_> {
    /// What `gaps` make of the plan by a summary, one made `anew` in this call or kept: `None` to go on.
    fn ends_at(&mut self, gaps: Gaps, anew: bool) -> Option<Made> {
        match gaps {
            Gaps::Explained => None,
            Gaps::Again if !anew => Some(Made::Lacks),
            Gaps::Stand | Gaps::Again => {
                self.out.complete.fill(false);
                None
            }
            Gaps::GivenUp => Some(Made::NoSummary),
        }
    }
}

impl LogReader {
    /// [`LogReader::lookup_within`] but for the sealed segments it reads through their series batches (A.8a), which
    /// are left to [`Planned::run`], which needs no access to the reader and may run without the lookups' lock;
    /// [`LogReader::finish_planned`] then ends the lookup.
    pub fn lookup_planned(
        &mut self,
        wanted: &[Wanted],
        lost: &dyn Fn(u64, u64, u64) -> bool,
        within: Within,
    ) -> Result<(Lookup, Planned), ReaderError> {
        let mark = self.read_mark()?;
        self.caches.keep_maps_under(mark.stamp, mark.generation);
        // The lease's renewal is apart from the read: a failure to write it makes no range incomplete.
        let lease_kept = self.keep_alive().is_ok();
        let start = || {
            let mut p = Plan {
                wanted,
                lost,
                within,
                mark,
                budget: Budget::new(within.budget),
                out: Lookup {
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
                },
                jobs: Vec::new(),
                walked: false,
                from: 0,
            };
            if within.expect > 0 && !wanted.is_empty() {
                let record = std::mem::size_of::<FoundFact>() as u64;
                let n = within.expect.min(within.budget / record);
                if p.budget.charge(n * record) {
                    let n = usize::try_from(n).unwrap_or(0);
                    p.out.facts.reserve_exact(n);
                }
            }
            p
        };
        let mut p = start();
        if wanted.is_empty() {
            p.out.vanished = self.caches.vanished;
            return Ok((p.out, self.planned_empty(p.budget)));
        }
        let before = self.caches.listed.take();
        let walks = self.caches.given_up;
        #[cfg(test)]
        let walks = walks || self.caches.spans_off;
        loop {
            let made = if walks {
                Made::NoSummary
            } else {
                self.plan_by_slots(&mut p)?
            };
            match made {
                Made::Whole => break,
                // Once at most: the next is made from a new one.
                Made::Lacks => {
                    self.caches.drop_slots();
                    p = start();
                }
                Made::NoSummary => {
                    p = start();
                    self.plan_by_walk(&mut p)?;
                    break;
                }
            }
        }
        self.count_vanished(before, p.from, mark.generation);
        p.out.vanished = self.caches.vanished;
        let planned = Planned {
            jobs: p.jobs,
            fs: self.cfg.fs.clone(),
            log_dir: self.log_dir.clone(),
            piece: self.caches.piece,
            budget: p.budget,
            generation: mark.generation,
            mark_file: mark.file_id,
            last_sequence: mark.last_sequence,
            above: within.above,
            upto: within.upto,
            aside: self.cfg.set_aside.clone(),
        };
        Ok((p.out, planned))
    }

    /// Counts the segments the last plan read, past the summary's, that are gone with no record of it (Q-12936). Those
    /// below segment `from` are left for a plan that goes as low (Q-13723).
    fn count_vanished(&mut self, before: Option<Vec<u64>>, from: u64, generation: u32) {
        let (Some(before), Some(listed)) = (before, self.caches.listed.as_ref()) else {
            return;
        };
        let passed = std::mem::take(&mut self.caches.passed).into_iter();
        let (below, mut gone): (Vec<_>, Vec<_>) = passed.chain(before).partition(|id| *id < from);
        self.caches.passed = below;
        gone.retain(|id| {
            let slot = self.caches.spans().and_then(|s| s.slot_of(*id));
            slot.is_none() && listed.binary_search(id).is_err()
        });
        if !gone.is_empty() && !self.unrecorded(gone, generation).is_empty() {
            self.caches.vanished += 1;
        }
    }

    /// Counts the segments `had` by a summary, now built again from a lower one, that are gone with no record of it.
    fn count_left(&mut self, had: Vec<SegmentName>, seen: &Seen) {
        let had = had.into_iter();
        let gone: Vec<_> = had
            .filter(|n| !self.holds_slot(n.file_id, &seen.tail))
            .collect();
        if gone.is_empty() {
            return;
        }
        let _ = self.take_manifest();
        let released = |n: &SegmentName| {
            let of = self.manifest.released.as_ref();
            of.is_some_and(|r| r.segments.contains(&(n.generation, n.file_id)))
        };
        self.caches.vanished += u64::from(!gone.iter().all(released));
    }

    /// Reads the segments the summary chooses and those past it, the summary first brought up to the mark.
    fn plan_by_slots(&mut self, p: &mut Plan<'_>) -> Result<Made, ReaderError> {
        let mark = p.mark;
        let mut seen = Seen::default();
        // Its floor only goes lower, by building it again (Q-13723).
        let above = p.within.above;
        let high = self
            .caches
            .slots
            .take_if(|s| s.floor.is_some_and(|f| f.hides_from(above)));
        let had = high.map(|s| {
            let present = s.spans.present();
            let had: Vec<_> = present.filter_map(|k| s.spans.name(k)).collect();
            self.caches
                .before
                .get_or_insert_with(|| s.spans.into_names());
            had
        });
        let anew = self.caches.slots.is_none();
        let step = if anew {
            let step = self.build_slots(&mark, &mut seen, above);
            match (had, &step) {
                (Some(had), Ok(Step::Stands | Step::Again)) => self.count_left(had, &seen),
                (Some(_), Err(_)) => self.caches.vanished += 1,
                // One given up counts by itself.
                (Some(_), Ok(Step::GivenUp)) | (None, _) => {}
            }
            step
        } else {
            self.extend_slots(&mark, &mut seen)
        };
        let gaps = match step {
            Ok(Step::Stands) => self.judge_slots(&mark, p.lost, 0, above, &seen)?,
            Ok(Step::Again) => Gaps::Again,
            Ok(Step::GivenUp) => Gaps::GivenUp,
            Err(ReaderError::SegmentMissing { file_id }) => {
                self.unless_released(file_id, mark.generation)?;
                p.out.complete.fill(false);
                return Ok(Made::Whole);
            }
            Err(e) => return Err(e),
        };
        if let Some(made) = p.ends_at(gaps, anew) {
            return Ok(made);
        }
        if self.adrift(&mark, above)? {
            p.out.complete.fill(false);
        }
        let within = match self.plan_chosen(p, &seen)? {
            Chosen::Read { left } => {
                if left
                    && let gaps = self.judge_slots(&mark, p.lost, 0, above, &seen)?
                    && let Some(made) = p.ends_at(gaps, anew)
                {
                    return Ok(made);
                }
                true
            }
            Chosen::OverBudget => false,
            Chosen::GivenUp => return Ok(Made::NoSummary),
        };
        let tail = self.plan_tail(std::mem::take(&mut seen.tail), within, p)?;
        let floor = self.caches.slots.as_ref().and_then(|s| s.floor);
        p.from = floor.map_or(0, |f| f.file_id);
        let gaps = self.judge_range(&tail, p)?;
        if let Some(made) = p.ends_at(gaps, anew) {
            return Ok(made);
        }
        let Some(spans) = self.caches.spans() else {
            return Ok(Made::NoSummary);
        };
        let empty = spans.slots() == 0;
        #[cfg(test)]
        {
            let slots = spans.present().filter_map(|k| spans.name(k));
            let slots = slots.filter(|n| !past_mark(n, &mark));
            p.out.listed = slots
                .chain(tail.iter().copied())
                .map(|n| n.file_id)
                .collect();
        }
        self.learn_released_since(&mark, &seen);
        let first = self.lowest(&mark, &tail);
        p.out.released = self.released_of(first, above, &|r, id| r.holds_slot(id, &tail));
        self.caches.listed = Some(tail.iter().map(|n| n.file_id).collect());
        self.caches.by_slots = !empty;
        if empty {
            // Nothing says where to go on from by name.
            self.caches.slots = None;
        }
        Ok(Made::Whole)
    }

    /// The lowest segment up to the mark that the summary or `tail`, the ones past it, holds.
    pub(super) fn lowest(&self, mark: &MarkSlot, tail: &[SegmentName]) -> Option<SegmentName> {
        let spans = self.caches.spans();
        let slot = spans.and_then(|s| {
            let mut slots = s.present().filter_map(|k| s.name(k));
            slots.find(|n| !past_mark(n, mark))
        });
        slot.or(tail.first().copied())
    }

    /// Whether the summary or `tail`, the segments past it, holds segment `file_id`.
    pub(super) fn holds_slot(&self, file_id: u64, tail: &[SegmentName]) -> bool {
        let slot = self.caches.spans().and_then(|s| s.slot_of(file_id));
        slot.is_some() || tail.iter().any(|n| n.file_id == file_id)
    }

    /// Whether a segment a fact was taken from is gone though the summary never held it, and no record says why; one
    /// below the newest slot that ends at or below `above` is passed over (Q-13724).
    pub(super) fn adrift(
        &mut self,
        mark: &MarkSlot,
        above: Option<Position>,
    ) -> Result<bool, ReaderError> {
        let Some(slots) = self.caches.slots.as_ref().filter(|s| !s.adrift.is_empty()) else {
            return Ok(false);
        };
        let spans = &slots.spans;
        let names: Vec<_> = above.map_or(Vec::new(), |_| {
            spans.present().filter_map(|k| spans.name(k)).collect()
        });
        let floor = self.floor_of(&names, above, mark, Descent::Names)?;
        let from = floor.map_or(0, |(_, f)| f.file_id);
        let Some(slots) = &mut self.caches.slots else {
            return Ok(false);
        };
        let adrift = std::mem::take(&mut slots.adrift).into_iter();
        let (mut kept, asked): (Vec<_>, Vec<_>) = adrift.partition(|id| *id < from);
        let still = self.unreleased(asked.clone(), mark.segment());
        if still {
            let stood = &self.caches.stood;
            kept.extend(asked.into_iter().filter(|id| stood.contains_key(id)));
        }
        if let Some(slots) = &mut self.caches.slots {
            slots.adrift = kept;
        }
        if still && self.end_across_moved(&names, above) {
            return self.adrift(mark, above);
        }
        Ok(still)
    }

    /// Reads each segment the summary chooses, if it is still there.
    fn plan_chosen(&mut self, p: &mut Plan<'_>, seen: &Seen) -> Result<Chosen, ReaderError> {
        let mark = p.mark;
        let (above, upto) = (p.within.above, p.within.upto);
        let spans = self.caches.spans();
        let chosen = spans.map_or(Vec::new(), |s| s.candidates(p.wanted, above, upto));
        let mut left = false;
        // The slots under it hold no position asked for.
        let mut below = 0;
        for slot in chosen {
            if slot < below {
                continue;
            }
            let Some(spans) = self.caches.spans() else {
                return Ok(Chosen::GivenUp);
            };
            let Some(mut n) = spans.name(slot).filter(|_| spans.is_present(slot)) else {
                continue;
            };
            // Before its name: a call that cannot need it does not ask whether it is there (Q-12696).
            if past_mark(&n, &mark) || self.caches.rules_out(n.file_id, p.wanted) {
                continue;
            }
            let there = if self.caches.index.contains_key(&n.file_id) {
                self.slot_there(slot, seen)
            } else {
                match self.meet(&mut n, mark.file_id, |n| self.read_seal(n, true))? {
                    Met::Read(None) => false,
                    Met::Read(Some(s)) => {
                        self.caches.put_index(n.file_id, s.index);
                        true
                    }
                    Met::Unreadable | Met::Copy => {
                        self.caches.put_index(n.file_id, None);
                        true
                    }
                }
            };
            if there {
                if !self.plan_segment(n, p, PLANNED_AGAIN)? {
                    return Ok(Chosen::OverBudget);
                }
                continue;
            }
            match self.slot_left(slot, &mark, above) {
                // What was read of a segment below it is the compacted files' too.
                Left::Released(e) => {
                    let live = self.caches.spans().is_none_or(|s| s.is_present(slot));
                    if live || p.out.segments_read > 0 {
                        return Err(e);
                    }
                    left = true;
                }
                Left::Forgotten => left = true,
                Left::Below(next) => below = next,
                Left::Stays => self.needs_slot(slot, n, p),
                Left::GivenUp => return Ok(Chosen::GivenUp),
            }
        }
        Ok(Chosen::Read { left })
    }

    /// Reads each of the segments `names` that may hold a range, up to the budget if `within` it; the ones that are not
    /// copies.
    fn plan_tail(
        &mut self,
        names: Vec<SegmentName>,
        mut within: bool,
        p: &mut Plan<'_>,
    ) -> Result<Vec<SegmentName>, ReaderError> {
        let mut all = Vec::with_capacity(names.len());
        for mut name in names {
            if within {
                if !self.index_held(&mut name, &p.mark)? {
                    continue;
                }
                within = self.plan_segment(name, p, PLANNED_AGAIN)?;
            }
            all.push(name);
        }
        Ok(all)
    }

    /// RC-8, after the seal indexes are read (their trailers give each sealed segment's last sequence): a hole between
    /// two segments no recorded loss covers leaves every range incomplete, and so does the end of an earlier generation
    /// in no segment (Q-13639). `all`: the segments listed, or those past the summary.
    fn judge_range(&mut self, all: &[SegmentName], p: &Plan<'_>) -> Result<Gaps, ReaderError> {
        let above = p.within.above;
        let held = Held {
            spans: self.caches.spans().filter(|_| !p.walked),
            all,
            from: p.from,
        };
        let missed = match self.range_hole(all, above, p.lost) {
            Ok(None) => self.ends_missing(&held, &p.mark, above, p.lost),
            hole => hole.map(|h| h.is_some()),
        };
        match missed {
            Ok(false) => Ok(Gaps::Explained),
            Ok(true) => Ok(Gaps::Stand),
            Err(ReaderError::SegmentMissing { file_id }) => {
                let there = |g| matches!(self.stands(file_id, g), Ok(true));
                let lacks = !p.walked && !self.holds_slot(file_id, all);
                if lacks && (0..=p.mark.generation).any(there) {
                    return Ok(Gaps::Again);
                }
                self.unless_released(file_id, p.mark.generation)?;
                Ok(Gaps::Stand)
            }
            Err(e) => Err(e),
        }
    }

    /// Lists the segments and walks every index: the plan without a summary, and the oracle of the one with it.
    fn plan_by_walk(&mut self, p: &mut Plan<'_>) -> Result<(), ReaderError> {
        p.walked = true;
        let mark = p.mark;
        let mut names = self.listing_to(&mark)?;
        match self.fill_to_mark(&mut names, &mark) {
            Ok(()) => {}
            Err(ReaderError::SegmentMissing { file_id }) => {
                self.unless_released(file_id, mark.generation)?;
                p.out.complete.fill(false);
                return Ok(());
            }
            Err(e) => return Err(e),
        }
        if let Some(past) = self.past {
            names.retain(|n| (n.generation, n.file_id) > past);
        }
        self.without_copies(&mut names, mark.file_id);
        let listed: HashSet<u64> = names.iter().map(|n| n.file_id).collect();
        let ids = |of: &[SegmentName]| of.iter().map(|n| n.file_id).collect::<Vec<_>>();
        self.caches.by_slots = false;
        let above = p.within.above;
        let stood_gone = self.caches.keep_listed(&listed);
        let mut held_back = false;
        for again in [false, true] {
            if again && !(held_back && self.end_across_moved(&names, above)) {
                break;
            }
            let floor = self.floor_of(&names, above, &mark, Descent::Walk)?;
            if let Some((at, floor)) = floor {
                names.drain(..at);
                p.from = floor.file_id;
            }
            held_back = stood_gone && self.unreleased_gone(&listed, p.from, mark.segment());
        }
        if held_back {
            self.caches.listed = Some(ids(&names));
            #[cfg(test)]
            {
                p.out.listed = ids(&names);
            }
            p.out.complete.fill(false);
            return Ok(());
        }
        let all = self.plan_tail(names, true, p)?;
        #[cfg(test)]
        {
            p.out.listed = ids(&all);
        }
        if !matches!(self.judge_range(&all, p)?, Gaps::Explained) {
            p.out.complete.fill(false);
        }
        let first = all.first().copied();
        self.learn_released(first, mark.generation)?;
        let held = |_: &LogReader, id| listed.contains(&id);
        p.out.released = self.released_of(first, p.within.above, &held);
        self.caches.listed = Some(ids(&all));
        Ok(())
    }

    /// Has the index of a sealed segment in the caches, `name` becoming its original's if a copy hides one; `false`
    /// for a copy to leave out.
    fn index_held(&mut self, name: &mut SegmentName, mark: &MarkSlot) -> Result<bool, ReaderError> {
        if name.sealed && !self.caches.index.contains_key(&name.file_id) {
            let index = match self.meet(name, mark.file_id, |n| self.read_seal_index(n))? {
                Met::Read(s) => Some(s),
                Met::Unreadable => None,
                Met::Copy => return Ok(false),
            };
            self.caches.put_index(name.file_id, index);
        }
        Ok(true)
    }

    /// Reads one segment for the ranges its index, if held, may hold, or adds the job that will; `false` once the
    /// budget is passed. Where it was replaced since its index was read, it is planned `again` times at most.
    fn plan_segment(
        &mut self,
        name: SegmentName,
        p: &mut Plan<'_>,
        again: u8,
    ) -> Result<bool, ReaderError> {
        let (wanted, mark) = (p.wanted, p.mark);
        let indexed = self.caches.index.contains_key(&name.file_id);
        let candidates: Vec<usize> = match self.caches.index.get_mut(&name.file_id) {
            Some(c) if name.sealed => {
                self.caches.tick += 1;
                c.used = self.caches.tick;
                (0..wanted.len())
                    .filter(|&i| c.value.as_ref().is_none_or(|s| meets(s, &wanted[i])))
                    .collect()
            }
            _ => (0..wanted.len()).collect(),
        };
        if candidates.is_empty() {
            return Ok(true);
        }
        let limit = if name.file_id == mark.file_id {
            ScanLimit::Mark(mark.offset)
        } else {
            ScanLimit::End
        };
        let mut by_series: BTreeMap<u32, Vec<(i64, i64)>> = BTreeMap::new();
        for &i in &candidates {
            let w = &wanted[i];
            by_series
                .entry(w.series_id)
                .or_default()
                .push((w.from, w.to));
        }
        p.out.segments_read += 1;
        if matches!(limit, ScanLimit::End)
            && let Some(job) = self.listed_job(name, &candidates, wanted)
        {
            p.jobs.push(job);
            self.caches.trim();
            return Ok(true);
        }
        let aside = self.cfg.set_aside.clone();
        let query = Query {
            by_series: BySeries::new(by_series),
            ranges: candidates
                .iter()
                .map(|&i| (wanted[i].from, wanted[i].to))
                .collect(),
            generation: mark.generation,
            last_sequence: mark.last_sequence,
            mark_file: mark.file_id,
            planned_end: None,
            lost: p.lost,
            budget: &p.budget,
            above: p.within.above,
            upto: p.within.upto,
            aside: &aside,
        };
        let before = p.out.facts.len();
        let read = self.lookup_segment(name, limit, &query, &mut p.out.facts);
        if p.out.facts.len() > before {
            self.caches.stood.insert(name.file_id, name.generation);
        }
        if !read.whole {
            self.released_under(name, mark.segment())?;
        }
        if let Some(n) = read.moved
            && !self.end_explained(n, mark.segment(), p.within.above, p.lost)?
        {
            p.out.complete.fill(false);
        }
        if !read.whole {
            // Replaced since its index was read: planned again by the new one, as a new reader does.
            if let Some(n) = read.moved.filter(|_| indexed && !p.budget.over())
                && let Some(again) = again.checked_sub(1)
                && self.index_anew(n)
            {
                p.out.facts.truncate(before);
                return self.plan_segment(n, p, again);
            }
            for i in candidates {
                p.out.complete[i] = false;
            }
        }
        // After each segment, so that a lookup over many segments holds at most the bound too.
        self.caches.trim();
        if p.budget.over() {
            p.out.overflowed = true;
            return Ok(false);
        }
        Ok(true)
    }
}

/// Whether a slot lies above the mark, as one does under a mark older than the last call's.
pub(super) fn past_mark(n: &SegmentName, mark: &MarkSlot) -> bool {
    n.generation == mark.generation && n.file_id > mark.file_id
}
