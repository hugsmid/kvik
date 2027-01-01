//! Whether recorded losses account for a segment that is gone (`spec.md` §7 Readers; Q-13151).

use super::continuity::covered;
use super::lookup::TRIED;
use super::{LogReader, ReaderError};
use crate::manifest::{LostRange, ReleasedPrefix, released_prefix};

impl LogReader {
    /// Whether recorded losses hold every position the absent segment `file_id` of `generation` may have held: from
    /// past the segment present before it to below the base of the next one present (Q-13146, Q-13453). One manifest
    /// read. `false` whenever that cannot be told, for the mark's segment, and with it or one above it released
    /// (Q-13147). `mark` is the mark's generation and segment.
    pub(super) fn wholly_lost(
        &self,
        file_id: u64,
        generation: u32,
        (newest, mark_file): (u32, u64),
    ) -> Result<bool, ReaderError> {
        // A restored store has no segment of its own before its first commit.
        let end = if mark_file == 0 { u64::MAX } else { mark_file };
        if file_id >= end || self.probe(file_id, generation)?.is_some() {
            return Ok(false);
        }
        // After the segment was found absent: a release is recorded before it removes anything.
        let (bytes, m) = self.manifest_now()?;
        let lost: Vec<LostRange> = m.lost_ranges().cloned().collect();
        let released = released_prefix(&bytes, &m).unwrap_or_default();
        let mut from_here =
            (released.segments).range((generation, file_id)..=(generation, u64::MAX));
        if lost.is_empty() || from_here.next().is_some() {
            return Ok(false);
        }
        let Some(base) = self.base_after(file_id, generation, (newest, end))? else {
            return Ok(false);
        };
        let first = self.first_after_below(file_id, generation, &released)?;
        // What the caller serves need not be recorded (Q-13994).
        let served = self.served.get(&generation).map(|s| s.saturating_add(1));
        let first = first.max(served);
        Ok(first.is_some_and(|first| base > first && covered(&lost, generation, first, base - 1)))
    }

    /// The base of the next segment present above `file_id` in its generation, up to `end`.
    fn base_after(
        &self,
        file_id: u64,
        generation: u32,
        (newest, end): (u32, u64),
    ) -> Result<Option<u64>, ReaderError> {
        for id in (file_id + 1..=end).take(TRIED) {
            if let Some((n, f)) = self.probe(id, generation)? {
                return self.segment_base(n, &*f);
            }
            // A generation's ids lie above those of the ones before it (Q-268).
            if generation < newest && self.probe(id, newest)?.is_some() {
                break;
            }
        }
        Ok(None)
    }

    /// The first position past the segment present before `file_id` in its generation, as it ends now, or past the
    /// released prefix below it or where the reader started; the generation's first where none is.
    fn first_after_below(
        &self,
        file_id: u64,
        generation: u32,
        released: &ReleasedPrefix,
    ) -> Result<Option<u64>, ReaderError> {
        let past = |last: u64| last.saturating_add(1);
        for id in (1..file_id).rev().take(TRIED) {
            if let Some((n, _)) = self.probe(id, generation)? {
                // An unsealed one has no last sequence.
                let seal = self.read_seal(n, false).ok().flatten();
                return Ok(seal.and_then(|s| s.last).map(past));
            }
            if self.past == Some((generation, id)) {
                return Ok(Some(past(self.past_through)));
            }
            if released.segments.contains(&(generation, id)) {
                let through = released.through.filter(|_| !released.unranged);
                let through = through.filter(|t| t.generation == generation);
                return Ok(through.map(|t| past(t.sequence)));
            }
        }
        Ok((file_id <= TRIED as u64 + 1).then_some(1))
    }

    /// Forgets each of the segments `gone`, which a lookup took a fact from, that is wholly lost; the others. One that
    /// cannot be judged now stays.
    pub(super) fn unlost(&mut self, mut gone: Vec<u64>, mark: (u32, u64)) -> Vec<u64> {
        gone.retain(|&file_id| {
            let generation = self.caches.stood.get(&file_id).copied();
            let lost =
                generation.is_some_and(|g| self.wholly_lost(file_id, g, mark).unwrap_or(false));
            if lost {
                self.caches.stood.remove(&file_id);
                self.caches.drop_segment(file_id);
            }
            !lost
        });
        gone
    }
}
