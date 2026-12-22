//! `Released` from the manifest's record, and the restart after it (reader cuts 3.5, RC-18).

use super::*;

impl LogReader {
    /// `SegmentMissing` for `file_id`, or `Released` when the manifest, read once more, names it released; then the
    /// cuts below the record end, so the lease moves up (reader cuts 3.5, RC-18).
    pub(super) fn missing_or_released(&mut self, file_id: u64, generation: u32) -> ReaderError {
        if let Err(e) = self.take_manifest() {
            return e;
        }
        match &self.manifest.released {
            Some(p) if p.segments.contains(&(generation, file_id)) => {
                let (through, record) = (p.through, p.record);
                self.cuts.lose_below(record);
                ReaderError::Released {
                    file_id,
                    through,
                    record,
                }
            }
            _ => ReaderError::SegmentMissing { file_id },
        }
    }

    /// Forgets each segment a lookup took a fact from that is unlisted because the manifest names it released: its
    /// facts are the compacted files' now (RC-18). Whether one is gone with no such record (Q-1066).
    pub(super) fn unreleased_gone(
        &mut self,
        listed: &std::collections::HashSet<u64>,
        generation: u32,
    ) -> bool {
        let gone: Vec<u64> = self
            .caches
            .stood
            .iter()
            .copied()
            .filter(|id| !listed.contains(id))
            .collect();
        let mut unreleased = false;
        for file_id in gone {
            match self.missing_or_released(file_id, generation) {
                ReaderError::Released { .. } => {
                    self.caches.stood.remove(&file_id);
                }
                // Q-11921: the caller serves part of this generation; the range hole check judges the gap.
                _ if self.served.contains_key(&generation) => {
                    self.caches.stood.remove(&file_id);
                }
                _ => unreleased = true,
            }
        }
        unreleased
    }

    /// `Released` when segment `n`, which a read could not read, is absent by name, or a copy lies there, and the
    /// manifest names it released (RC-18, Q-7837); otherwise the read stays incomplete.
    pub(super) fn released_under(&mut self, n: SegmentName) -> Result<(), ReaderError> {
        if self.stands(n.file_id, n.generation)? {
            return Ok(());
        }
        match self.missing_or_released(n.file_id, n.generation) {
            e @ ReaderError::Released { .. } => Err(e),
            _ => Ok(()),
        }
    }

    /// `Released` for the first of `ats` in a released prefix whose recorded segments of its generation are all
    /// absent by name, a copy under one counting as absent; then the cuts below the record end (reader cuts 3.5,
    /// RC-18). One manifest read. `None` when none is, or the manifest cannot be read; a recorded segment still held
    /// keeps its reads incomplete (RC-14).
    pub(super) fn released_at(
        &mut self,
        ats: impl IntoIterator<Item = Position>,
    ) -> Option<ReaderError> {
        let mut ats = ats.into_iter().peekable();
        ats.peek()?;
        self.take_manifest().ok()?;
        let p = self.manifest.released.clone()?;
        // An unranged description gives no bound here: the read stays incomplete (Q-7094).
        let through = p.through?;
        for at in ats {
            if at > through {
                continue;
            }
            let ids: Vec<u64> = p
                .segments
                .iter()
                .filter(|&&(g, _)| g == at.generation)
                .map(|&(_, id)| id)
                .collect();
            let Some(&file_id) = ids.iter().max() else {
                continue;
            };
            if ids
                .iter()
                .any(|&id| !matches!(self.stands(id, at.generation), Ok(false)))
            {
                continue;
            }
            self.cuts.lose_below(p.record);
            return Some(ReaderError::Released {
                file_id,
                through: Some(through),
                record: p.record,
            });
        }
        None
    }
}
