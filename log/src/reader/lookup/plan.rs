//! Which segments a lookup reads, and its reads of those that are not left to [`Planned::run`].

use std::collections::HashSet;

use super::*;
use crate::mark::MarkSlot;
use crate::reader::named::Met;

/// A lookup while it is planned.
pub(super) struct Plan<'a> {
    pub(super) wanted: &'a [Wanted],
    pub(super) lost: &'a dyn Fn(u64, u64, u64) -> bool,
    pub(super) within: Within,
    pub(super) mark: MarkSlot,
    pub(super) budget: Budget,
    pub(super) out: Lookup,
    pub(super) jobs: Vec<Listed>,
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
        let budget = Budget::new(within.budget);
        let mark = self.read_mark()?;
        self.caches.keep_maps_under(mark.stamp, mark.generation);
        // The lease's renewal is apart from the read: a failure to write it makes no range incomplete.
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
            listed: Vec::new(),
        };
        if wanted.is_empty() {
            return Ok((out, self.planned_empty(budget)));
        }
        if within.expect > 0 {
            let record = std::mem::size_of::<FoundFact>() as u64;
            let n = within.expect.min(within.budget / record);
            if budget.charge(n * record) {
                out.facts.reserve_exact(usize::try_from(n).unwrap_or(0));
            }
        }
        let mut p = Plan {
            wanted,
            lost,
            within,
            mark,
            budget,
            out,
            jobs: Vec::new(),
        };
        self.plan_by_walk(&mut p)?;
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

    /// Lists the segments and walks every index: the plan without a summary, and the oracle of the one with it.
    fn plan_by_walk(&mut self, p: &mut Plan<'_>) -> Result<(), ReaderError> {
        let mark = p.mark;
        let mut names = self.listing_to(&mark)?;
        match self.fill_to_mark(&mut names, &mark) {
            Ok(()) => {}
            Err(ReaderError::SegmentMissing { file_id }) => {
                if let e @ ReaderError::Released { .. } =
                    self.missing_or_released(file_id, mark.generation)
                {
                    return Err(e);
                }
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
        p.out.listed = names.iter().map(|n| n.file_id).collect();
        self.caches.listed = Some(p.out.listed.clone());
        if self.caches.keep_listed(&listed) && self.unreleased_gone(&listed, mark.generation) {
            p.out.complete.fill(false);
            return Ok(());
        }
        let mut all = names.clone();
        let mut copies = HashSet::new();
        for (k, mut name) in names.into_iter().enumerate() {
            if !self.index_held(&mut name, &mark)? {
                copies.insert(name.file_id);
                continue;
            }
            all[k] = name;
            if !self.plan_segment(name, p)? {
                break;
            }
        }
        if !copies.is_empty() {
            all.retain(|n| !copies.contains(&n.file_id));
            p.out.listed.retain(|id| !copies.contains(id));
            self.caches.listed = Some(p.out.listed.clone());
        }
        // RC-8, after the seal indexes are read (their trailers give each sealed segment's last sequence): a hole
        // between two segments no recorded loss covers leaves every range incomplete.
        match self.range_hole(&all, p.lost) {
            Ok(None) => {}
            Ok(Some(_)) => p.out.complete.fill(false),
            Err(ReaderError::SegmentMissing { file_id }) => {
                if let e @ ReaderError::Released { .. } =
                    self.missing_or_released(file_id, mark.generation)
                {
                    return Err(e);
                }
                p.out.complete.fill(false);
            }
            Err(e) => return Err(e),
        }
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
    /// budget is passed.
    fn plan_segment(&mut self, name: SegmentName, p: &mut Plan<'_>) -> Result<bool, ReaderError> {
        let (wanted, mark) = (p.wanted, p.mark);
        let candidates: Vec<usize> = match self.caches.index.get_mut(&name.file_id) {
            Some(c) if name.sealed => {
                self.caches.tick += 1;
                c.used = self.caches.tick;
                (0..wanted.len())
                    .filter(|&i| {
                        let w = &wanted[i];
                        c.value.as_ref().map(|s| &s.records).is_none_or(|recs| {
                            recs.binary_search_by_key(&w.series_id, |r| r.series_id)
                                .is_ok_and(|k| recs[k].min_t <= w.to && w.from <= recs[k].max_t)
                        })
                    })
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
            lost: p.lost,
            budget: &p.budget,
            above: p.within.above,
            upto: p.within.upto,
            aside: &aside,
        };
        let before = p.out.facts.len();
        let read = self.lookup_segment(name, limit, &query, &mut p.out.facts);
        if p.out.facts.len() > before {
            self.caches.stood.insert(name.file_id);
        }
        if !read {
            self.released_under(name)?;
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
