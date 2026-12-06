//! Release of compacted log segments on a store with no backup (§7 Release; chunk track design 6.1).

use std::collections::BTreeSet;

use super::{FileClass, FileId, Locality, ManifestOp, ManifestRecord, Model};
use crate::types::Nanos;

/// The precondition of §7 Release a segment fails, the first in the rule's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    /// Item 1: not a sealed, listed, local segment that a run names.
    NotCompacted,
    /// Items 1 to 4: a position of the segment has no live, readable holder.
    Uncovered,
    /// Item 5: the clock is not synchronised.
    Unsynchronised,
    /// Item 5: `release_after` has not passed since the later of the seal and each holder's publish.
    Hold,
    /// Item 5: the grace hour has not passed since the start.
    Grace,
    /// A live lease names an epoch older than a holder's publish (X-6, Q-4290).
    Lease,
    /// Item 6: a lower segment of the generation is still local, or this is the highest sealed one.
    Order,
    /// Item 7: a lost range names a position of the segment.
    Lost,
    /// The engine is down or read-only.
    Down,
}

impl Model {
    /// Segments released so far, from residence records.
    pub fn released_segments(&self) -> BTreeSet<FileId> {
        self.disk
            .manifest
            .iter()
            .flat_map(|r| match &r.op {
                ManifestOp::Residence { files } => files.clone(),
                _ => Vec::new(),
            })
            .collect()
    }

    /// Whether segment `f` may be released now; the seal time stands in for its last commit time (it is never
    /// earlier). Takes `&mut self` because looking at the leases expires stale ones.
    pub fn release_check(&mut self, f: FileId) -> Result<(), Held> {
        self.vol().map_err(|_| Held::Down)?;
        let leases = self.live_lease_epochs();
        let v = self.vol().map_err(|_| Held::Down)?;
        let started = v.started;
        if v.read_only {
            return Err(Held::Down);
        }
        let Some(file) = self.disk.files.get(&f) else {
            return Err(Held::NotCompacted);
        };
        let listed = self.disk.listed_at(self.disk.latest_epoch());
        let Some(sealed_at) = file.sealed_at.filter(|_| file.sealed) else {
            return Err(Held::NotCompacted);
        };
        if file.class != FileClass::Segment
            || !listed.contains(&f)
            || self.disk.locality(f) != Locality::Hot
            || !self.disk.compacted_segments().contains(&f)
        {
            return Err(Held::NotCompacted);
        }
        let positions: BTreeSet<_> = file.entries().map(|e| e.position).collect();
        let holders = self.holders(&positions, &listed).ok_or(Held::Uncovered)?;
        if !self.clock_synchronised {
            return Err(Held::Unsynchronised);
        }
        let origin = holders
            .iter()
            .map(|h| self.published_at(*h))
            .fold(sealed_at, Nanos::max);
        if self.wall < origin.saturating_add(self.config.release_after) {
            return Err(Held::Hold);
        }
        if self.mono - started < self.config.grace {
            return Err(Held::Grace);
        }
        let newest_holder = holders
            .iter()
            .map(|h| self.published_epoch(*h))
            .max()
            .unwrap_or(u64::MAX);
        if leases.iter().any(|e| *e < newest_holder) {
            return Err(Held::Lease);
        }
        let generation = file.entries().next().map(|e| e.position.generation);
        let same_gen = |g: &FileId| {
            let s = &self.disk.files[g];
            s.class == FileClass::Segment
                && s.sealed
                && s.entries().next().map(|e| e.position.generation) == generation
        };
        let segments: Vec<FileId> = listed.iter().copied().filter(same_gen).collect();
        let lower_local = segments.iter().any(|g| *g < f && self.disk.hot.contains(g));
        if lower_local || segments.last() == Some(&f) {
            return Err(Held::Order);
        }
        if positions.iter().any(|p| self.disk.is_lost(*p)) {
            return Err(Held::Lost);
        }
        Ok(())
    }

    /// The live compacted files holding every position in `positions`, each readable on the fast disk; `None` if a
    /// position has none.
    fn holders(
        &self,
        positions: &BTreeSet<crate::types::Position>,
        listed: &[FileId],
    ) -> Option<Vec<FileId>> {
        let mut covered = BTreeSet::new();
        let mut out = Vec::new();
        for h in listed {
            let file = &self.disk.files[h];
            if file.class == FileClass::Segment || self.disk.locality(*h) != Locality::Hot {
                continue;
            }
            let before = covered.len();
            covered.extend(
                file.entries()
                    .map(|e| e.position)
                    .filter(|p| positions.contains(p)),
            );
            if covered.len() > before {
                out.push(*h);
            }
        }
        (covered.len() == positions.len()).then_some(out)
    }

    /// The latest record publishing `f`: a republish restarts the hold.
    fn latest_publish(&self, f: FileId) -> Option<&ManifestRecord> {
        self.disk
            .manifest
            .iter()
            .rev()
            .find(|r| matches!(&r.op, ManifestOp::Publish { added, .. } if added.iter().any(|a| a.file == f)))
    }

    /// With no publish record (restored or rebuilt) the holder holds for ever (Q-4231).
    fn published_at(&self, f: FileId) -> Nanos {
        self.latest_publish(f).map_or(Nanos::MAX, |r| r.at)
    }

    fn published_epoch(&self, f: FileId) -> u64 {
        self.latest_publish(f).map_or(u64::MAX, |r| r.epoch)
    }

    /// Releases every segment that passes [`Model::release_check`], lowest first: one residence record, then the
    /// local copies go. Returns the segments released.
    pub fn release(&mut self) -> Vec<FileId> {
        let mut out = Vec::new();
        let candidates: Vec<FileId> = self.disk.hot.iter().copied().collect();
        for f in candidates {
            // Item 6 counts a segment released earlier in this pass.
            if self.release_check(f).is_ok() {
                self.disk.hot.remove(&f);
                out.push(f);
            }
        }
        if !out.is_empty() {
            let epoch = self.disk.epoch();
            self.disk.manifest.push(ManifestRecord {
                epoch,
                at: self.wall,
                op: ManifestOp::Residence { files: out.clone() },
            });
        }
        out
    }
}
