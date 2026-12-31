//! Absence by name, never by a listing (RC-7, RC-19).

use std::collections::BTreeSet;
use std::io;
use std::sync::Mutex;

use super::files::OpenSegment;
use super::{LogReader, ReaderError, io_err};
use crate::fs::OpenMode;
use crate::mark::MarkSlot;
use crate::name::SegmentName;

/// Names one pass looks for of segments no listing has; above it the listing is taken again instead (Q-13159).
pub(crate) const MAX_PROBES: u64 = 1 << 16;

/// Names that do not open one search tries before it goes to a listing: a search needs one segment, not every name
/// (Q-13159).
pub(super) const MAX_SEARCH: u64 = 1 << 10;

/// The first and last file id [`LogReader::fill`] would look for, up to the end of the gap at which it would have
/// looked for more than `limit` names; `None` within the limit. Counted from the names alone, so the answer does not
/// depend on what [`Gone`] holds.
fn over_limit(names: &[SegmentName], mark: &MarkSlot, limit: u64) -> Option<(u64, u64)> {
    let mut first = None;
    let mut probes = 0u64;
    for (k, n) in names.iter().enumerate() {
        let next = names.get(k + 1);
        let end = next.map_or(mark.file_id, |n| n.file_id.min(mark.file_id));
        let missing = end.saturating_sub(n.file_id).saturating_sub(1);
        if missing == 0 {
            continue;
        }
        let above = next.map_or(mark.generation, |n| n.generation);
        let tried = match above.checked_sub(n.generation) {
            Some(d) => u64::from(d) + 1,
            None => 2,
        };
        let from = *first.get_or_insert(n.file_id + 1);
        probes = probes.saturating_add(missing.saturating_mul(tried));
        if probes > limit {
            return Some((from, end - 1));
        }
    }
    None
}

/// Whether a segment counts under `mark`: those of earlier generations are sealed and read whole, whichever segment it
/// names (Q-268).
pub(super) fn up_to(n: &SegmentName, mark: &MarkSlot) -> bool {
    n.file_id > 0 && (n.file_id <= mark.file_id || n.generation < mark.generation)
}

/// `(generation, file_id)` of segments found absent under both names, each below the mark's file id when probed:
/// such an id is in recovery's maximum and is never issued again; one at the mark's may be after a crash.
#[derive(Debug, Default)]
pub(super) struct Gone(Mutex<BTreeSet<(u32, u64)>>);

impl Gone {
    fn set(&self) -> std::sync::MutexGuard<'_, BTreeSet<(u32, u64)>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn holds(&self, generation: u32, file_id: u64) -> bool {
        self.set().contains(&(generation, file_id))
    }

    /// Forgets that a segment put back was absent.
    pub(super) fn is_back(&self, of: (u32, u64)) {
        self.set().remove(&of);
    }

    /// Forgets the segments of `generation`, for each to be looked for again; whether there was one. Not those of a run
    /// of `limit` or more, the names a search tries: past as many a listing is taken each time, and shows one that is back.
    pub(super) fn forget(&self, generation: u32, limit: u64) -> bool {
        let mut set = self.set();
        let ids: Vec<u64> = set
            .range((generation, 0)..=(generation, u64::MAX))
            .map(|of| of.1)
            .collect();
        let before = set.len();
        for run in ids.chunk_by(|a, b| a + 1 == *b) {
            if (run.len() as u64) < limit {
                for &id in run {
                    set.remove(&(generation, id));
                }
            }
        }
        set.len() < before
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.set().len()
    }
}

impl LogReader {
    /// Opens `<id>.open`, then `<id>.kvl`, with no listing; `None` if absent under both. A seal renames only from
    /// `.open` to `.kvl`, so this order cannot miss a segment sealed between the two opens.
    pub(super) fn probe(
        &self,
        file_id: u64,
        generation: u32,
    ) -> Result<Option<OpenSegment>, ReaderError> {
        for sealed in [false, true] {
            let n = SegmentName {
                generation,
                file_id,
                sealed,
            };
            let path = self.log_dir.join(n.to_string());
            match self.cfg.fs.open(&path, OpenMode::Read) {
                Ok(f) => return Ok(Some((n, f))),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_err(&path)(e)),
            }
        }
        Ok(None)
    }

    /// [`LogReader::probe`], remembering an absent id below `mark_file_id` in [`Gone`]; one already there is `None`
    /// with no open.
    pub(super) fn probe_once(
        &self,
        file_id: u64,
        generation: u32,
        mark_file_id: u64,
    ) -> Result<Option<OpenSegment>, ReaderError> {
        if self.gone.holds(generation, file_id) {
            return Ok(None);
        }
        let found = self.probe(file_id, generation)?;
        if found.is_none() && file_id < mark_file_id {
            self.gone.set().insert((generation, file_id));
        }
        Ok(found)
    }

    /// Adds to the sorted, deduplicated `names` every id from the lowest listed to below `mark`'s that the listing lacks
    /// and a probe finds (RC-19). An id between two listed generations is probed under each from the lower to the upper,
    /// the two neighbours first. Past [`MAX_PROBES`] names it probes none: with the mark's segment among `names` the
    /// listing taken again settles the gaps, else it is `GapTooLong` (Q-13159).
    pub(super) fn fill(
        &self,
        names: &mut Vec<SegmentName>,
        mark: &MarkSlot,
    ) -> Result<(), ReaderError> {
        let Some(low) = names.first().map(|n| n.file_id) else {
            return Ok(());
        };
        if let Some((from, to)) = over_limit(names, mark, self.probe_limit) {
            if names.last().is_none_or(|n| n.file_id < mark.file_id) {
                return Err(ReaderError::GapTooLong { from, to });
            }
            return self.list_again(names, mark);
        }
        let mut found = Vec::new();
        let mut k = 0;
        for file_id in low..mark.file_id {
            while k < names.len() && names[k].file_id < file_id {
                k += 1;
            }
            if names.get(k).is_some_and(|n| n.file_id == file_id) {
                continue;
            }
            let below = names[k - 1].generation;
            let above = names.get(k).map_or(mark.generation, |n| n.generation);
            // The neighbours first, then any generation between them: a restore with no segment listed (Q-7462).
            let between = below.saturating_add(1)..above;
            let ends = if below == above { None } else { Some(above) };
            for g in std::iter::once(below).chain(ends).chain(between) {
                if let Some((n, _)) = self.probe_once(file_id, g, mark.file_id)? {
                    found.push(n);
                    break;
                }
            }
        }
        if !found.is_empty() {
            names.extend(found);
            names.sort_by_key(|n| n.file_id);
        }
        Ok(())
    }

    /// Adds to `names`, a listing taken since `mark` was read, those a second one has. Each segment up to the mark's
    /// existed before both and is renamed once, by its seal, so no two listings in a row miss it (Q-13159).
    fn list_again(&self, names: &mut Vec<SegmentName>, mark: &MarkSlot) -> Result<(), ReaderError> {
        let have: BTreeSet<u64> = names.iter().map(|n| n.file_id).collect();
        let mut again = self.listing_to(mark)?;
        again.retain(|n| n.file_id < mark.file_id && !have.contains(&n.file_id));
        if !again.is_empty() {
            names.append(&mut again);
            names.sort_by_key(|n| n.file_id);
        }
        Ok(())
    }

    /// The next segment of the mark's generation above `file_id`, up to the mark's: by name, and past the names a
    /// search tries by a listing taken twice (Q-13159).
    pub(super) fn next_present(
        &self,
        file_id: u64,
        mark: &MarkSlot,
    ) -> Result<Option<OpenSegment>, ReaderError> {
        let look = |id| self.probe(id, mark.generation);
        self.next_by(file_id, mark.segment(), &[mark.generation], look)
    }

    /// The next segment above `file_id` that `look` finds by its id, up to `last`, the generation and file id of the
    /// mark's: by name, and past the names a search tries by a listing of `generations` taken twice (Q-13159).
    pub(super) fn next_by(
        &self,
        file_id: u64,
        last: (u32, u64),
        generations: &[u32],
        look: impl Fn(u64) -> Result<Option<OpenSegment>, ReaderError>,
    ) -> Result<Option<OpenSegment>, ReaderError> {
        let tried = last.1.min(file_id.saturating_add(self.search_limit()));
        for id in file_id.saturating_add(1)..=tried {
            if let Some(s) = look(id)? {
                return Ok(Some(s));
            }
        }
        if tried == last.1 {
            return Ok(None);
        }
        let mut listed = BTreeSet::new();
        for &g in generations {
            listed.append(&mut self.listed_ids(g, last.1)?);
        }
        for &id in listed.range(file_id.saturating_add(1)..) {
            generations.iter().for_each(|&g| self.gone.is_back((g, id)));
            if let Some(s) = look(id)? {
                return Ok(Some(s));
            }
        }
        Ok(None)
    }

    /// The segment of `generation` before `file_id`, which is below the mark's: as [`LogReader::next_by`], with the
    /// absent ones remembered in [`Gone`].
    pub(super) fn previous_present(
        &self,
        file_id: u64,
        generation: u32,
    ) -> Result<Option<OpenSegment>, ReaderError> {
        let look = |id| self.probe_once(id, generation, file_id);
        let limit = self.search_limit();
        for id in (file_id.saturating_sub(limit).max(1)..file_id).rev() {
            if let Some(s) = look(id)? {
                return Ok(Some(s));
            }
        }
        if file_id.saturating_sub(1) <= limit {
            return Ok(None);
        }
        for id in self.listed_ids(generation, file_id - 1)?.into_iter().rev() {
            self.gone.is_back((generation, id));
            if let Some(s) = look(id)? {
                return Ok(Some(s));
            }
        }
        Ok(None)
    }

    /// [`MAX_SEARCH`], or the limit of a pass if a test has set that lower.
    pub(super) fn search_limit(&self) -> u64 {
        self.probe_limit.min(MAX_SEARCH)
    }

    /// The file ids of `generation` up to `last`, the mark's, by a listing taken twice ([`LogReader::list_again`]).
    pub(super) fn listed_ids(
        &self,
        generation: u32,
        last: u64,
    ) -> Result<BTreeSet<u64>, ReaderError> {
        let mut ids = BTreeSet::new();
        for _ in 0..2 {
            let names = self.segments()?.into_iter();
            ids.extend(
                names
                    .filter(|n| n.generation == generation && n.file_id > 0 && n.file_id <= last)
                    .map(|n| n.file_id),
            );
        }
        Ok(ids)
    }

    /// Whether more ids lie between `from` and the mark's segment (its generation and file id), which is there, than are
    /// looked for by name.
    pub(super) fn far(&self, from: u64, mark: (u32, u64)) -> Result<bool, ReaderError> {
        Ok(mark.1.saturating_sub(from) > self.probe_limit && self.probe(mark.1, mark.0)?.is_some())
    }

    /// The segments of a listing up to the mark's, filled by name and the mark's required; the listing is taken
    /// once per pass into `listing`.
    pub(super) fn listed<'a>(
        &self,
        listing: &'a mut Option<Vec<SegmentName>>,
        mark: &MarkSlot,
    ) -> Result<&'a [SegmentName], ReaderError> {
        if let Some(l) = listing {
            return Ok(l);
        }
        let mut names = self.listing_to(mark)?;
        self.fill_to_mark(&mut names, mark)?;
        Ok(listing.insert(names))
    }

    /// Takes the listing once more for names below `file_id`, the lowest a first pass met, whose base is above the
    /// position the pass needs: a directory read can miss a name (3.4, RC-8). Whether `listing` gained any.
    pub(super) fn relist_below(
        &self,
        listing: &mut Option<Vec<SegmentName>>,
        file_id: u64,
        mark: &MarkSlot,
    ) -> Result<bool, ReaderError> {
        let mut below: Vec<SegmentName> = self
            .listing_to(mark)?
            .into_iter()
            .filter(|n| n.file_id < file_id)
            .collect();
        if below.is_empty() {
            return Ok(false);
        }
        let names = listing.get_or_insert_with(Vec::new);
        below.append(names);
        below.sort_by_key(|n| n.file_id);
        self.fill_to_mark(&mut below, mark)?;
        *names = below;
        Ok(true)
    }

    pub(super) fn listing_to(&self, mark: &MarkSlot) -> Result<Vec<SegmentName>, ReaderError> {
        Ok(self
            .segments()?
            .into_iter()
            .filter(|n| up_to(n, mark))
            .collect())
    }

    /// The mark's segment by name, `SegmentMissing` if it is absent under both, then [`LogReader::fill`]; the mark's
    /// first, so a missing one costs no fill (Q-7461).
    pub(super) fn fill_to_mark(
        &self,
        names: &mut Vec<SegmentName>,
        mark: &MarkSlot,
    ) -> Result<(), ReaderError> {
        let older = names
            .iter()
            .position(|n| n.file_id > mark.file_id)
            .map_or(Vec::new(), |i| names.split_off(i));
        let at_mark = if mark.file_id > 0 && names.last().is_none_or(|n| n.file_id != mark.file_id)
        {
            match self.probe(mark.file_id, mark.generation)? {
                Some((n, _)) => Some(n),
                None => {
                    return Err(ReaderError::SegmentMissing {
                        file_id: mark.file_id,
                    });
                }
            }
        } else {
            None
        };
        names.extend(at_mark);
        self.fill(names, mark)?;
        names.extend(older);
        Ok(())
    }
}
