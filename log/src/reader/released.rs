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

    /// Fails with `Released` if [`LogReader::missing_or_released`] finds segment `file_id` released.
    pub(super) fn unless_released(
        &mut self,
        file_id: u64,
        generation: u32,
    ) -> Result<(), ReaderError> {
        match self.missing_or_released(file_id, generation) {
            e @ ReaderError::Released { .. } => Err(e),
            _ => Ok(()),
        }
    }

    /// Forgets each segment from `from` on that a lookup took a fact from and that is unlisted because the manifest names
    /// it released: its facts are the compacted files' now (RC-18), and each that recorded losses hold (Q-13151). Whether
    /// one is gone with no such record (Q-1066).
    pub(super) fn unreleased_gone(
        &mut self,
        listed: &std::collections::HashSet<u64>,
        from: u64,
        mark: (u32, u64),
    ) -> bool {
        let mut gone = self.caches.stood_beside(listed);
        gone.retain(|&id| id >= from);
        self.unreleased(gone, mark)
    }

    /// [`LogReader::unreleased_gone`] of the segments `gone`.
    pub(super) fn unreleased(&mut self, gone: Vec<u64>, mark: (u32, u64)) -> bool {
        let gone = self.unrecorded(gone, mark.0);
        let gone = self.unlost(gone, mark);
        self.unserved(&gone, mark.0)
    }

    /// Whether the segments `gone`, which no record accounts for, hold lookups back; if not, they are forgotten.
    pub(super) fn unserved(&mut self, gone: &[u64], generation: u32) -> bool {
        // Q-11921: the caller serves part of this generation; the range hole check judges the gap.
        let served = self.served.contains_key(&generation);
        if served {
            for file_id in gone {
                self.caches.stood.remove(file_id);
            }
        }
        !served && !gone.is_empty()
    }

    /// Those of the segments `gone` that the manifest does not name released; the others no longer count as segments a
    /// fact was taken from.
    pub(super) fn unrecorded(&mut self, mut gone: Vec<u64>, generation: u32) -> Vec<u64> {
        gone.retain(|&file_id| {
            // A restored store's older segments keep their generation, and a file id names one segment (A.12).
            let released = (0..=generation).rev().any(|g| {
                matches!(
                    self.missing_or_released(file_id, g),
                    ReaderError::Released { .. }
                )
            });
            if released {
                self.caches.stood.remove(&file_id);
            }
            !released
        });
        gone
    }

    /// `Released` when segment `n`, which a read could not read, is absent by name, or a copy lies there, and the
    /// manifest names it released (RC-18, Q-7837); otherwise the read stays incomplete.
    pub(super) fn released_under(
        &mut self,
        n: SegmentName,
        mark: (u32, u64),
    ) -> Result<(), ReaderError> {
        if self.stands(n.file_id, n.generation)? {
            return Ok(());
        }
        match self.missing_or_released(n.file_id, n.generation) {
            e @ ReaderError::Released { .. } => {
                self.release_slots(mark);
                Err(e)
            }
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
