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
    /// facts are the compacted files' now (RC-18). Whether one is gone with no such record (Q-1066), nor one of its loss
    /// (Q-13254).
    pub(super) fn unreleased_gone(
        &mut self,
        listed: &std::collections::HashSet<u64>,
        generation: u32,
    ) -> bool {
        let gone = self.caches.stood_beside(listed);
        self.unreleased(gone, generation)
    }

    /// [`LogReader::unreleased_gone`] of the segments `gone`.
    pub(super) fn unreleased(&mut self, gone: Vec<u64>, generation: u32) -> bool {
        let gone = self.unrecorded(gone, generation);
        // Q-11921: the caller serves part of this generation; the range hole check judges the gap.
        let served = self.served.contains_key(&generation);
        if served {
            for file_id in &gone {
                self.caches.stood.remove(file_id);
            }
        }
        !served && !gone.is_empty()
    }

    /// Those of the segments `gone` that the manifest neither names released nor holds lost (Q-13254); the others no
    /// longer count as segments a fact was taken from.
    pub(super) fn unrecorded(&mut self, gone: Vec<u64>, generation: u32) -> Vec<u64> {
        let mut gone = self.not_released(gone, generation);
        gone.retain(|&file_id| !self.let_go_lost(file_id));
        gone
    }

    /// Lets go of segment `file_id`, which a lookup took a fact from, once it is gone and recorded losses hold its
    /// positions; whether it did.
    pub(super) fn let_go_lost(&mut self, file_id: u64) -> bool {
        let Some(&generation) = self.caches.stood.get(&file_id) else {
            return false;
        };
        let lost = self.recorded_lost(file_id, generation).unwrap_or(false);
        if lost {
            self.caches.stood.remove(&file_id);
            self.caches.drop_segment(file_id);
        }
        lost
    }

    /// [`LogReader::unrecorded`] by the record of what was released alone.
    pub(super) fn not_released(&mut self, mut gone: Vec<u64>, generation: u32) -> Vec<u64> {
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

    /// `Released` when segment `n`, which a read could not read, is absent by name and the manifest names it
    /// released (RC-18, Q-7837); otherwise the read stays incomplete.
    pub(super) fn released_under(&mut self, n: SegmentName) -> Result<(), ReaderError> {
        if self.probe(n.file_id, n.generation)?.is_some() {
            return Ok(());
        }
        match self.missing_or_released(n.file_id, n.generation) {
            e @ ReaderError::Released { .. } => {
                self.release_slots();
                Err(e)
            }
            _ => Ok(()),
        }
    }

    /// `Released` for the first of `ats` in a released prefix whose recorded segments of its generation are all
    /// absent by name; then the cuts below the record end (reader cuts 3.5, RC-18). One manifest read. `None` when
    /// none is, or the manifest cannot be read; a recorded segment still held keeps its reads incomplete (RC-14).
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
                .any(|&id| !matches!(self.probe(id, at.generation), Ok(None)))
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
