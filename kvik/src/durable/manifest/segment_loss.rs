//! The records of a damaged sealed segment's lost positions, written under one drive (self-repair A1.3, A2.3), and
//! which damaged segments health names.

use kvik_files::catalogue::{Catalogue, FileEntry, Tier};
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileRef, kind};
use kvik_files::record::Body;
use kvik_files::release::covering;
use kvik_log::manifest::{LostRange, extend_recorded};
use kvik_log::writer::Position as LogPos;

use super::super::compact::gap::Gaps;
use super::super::loss::Latch;
use super::super::repair::copy::{CopyAnswer, CopyOracle};
use super::super::repair::segment::loss::{LossOutcome, LostSpan, Marked, Recorder, SegmentLoss};
use super::{DriveError, StoreManifest};
use crate::health::Reason;

/// The entry of log segment `file_id` while it is listed, live and on hot.
pub(super) fn listed(c: &Catalogue, file_id: u64) -> Option<&FileEntry> {
    let f = FileRef {
        kind: kind::LOG_SEGMENT,
        file_id,
    };
    c.file(f)
        .filter(|e| e.is_live() && e.tier == Tier::Hot && e.description.hash != [0; 32])
}

impl StoreManifest {
    /// Appends one log-scoped `0x23` per span of `l` not recorded yet, each built from the catalogue as it stands at
    /// the append (A2.3 items 6 and 7). `copy` is asked where the file is not the one described (I-9); `marked` are
    /// the files this run found damaged or unsupported.
    pub(crate) fn record_segment_loss(
        &mut self,
        l: &SegmentLoss<'_>,
        copy: Option<&dyn CopyOracle>,
        marked: Marked,
        by: Recorder,
        written_at: i64,
    ) -> Result<LossOutcome, DriveError> {
        let c = self.appender.catalogue();
        let examined = (l.generation, l.range, l.hash);
        let Some(range) = listed(c, l.file_id)
            .map(|e| &e.description)
            .filter(|d| (d.generation, d.range, d.hash) == examined)
            .and_then(|d| d.range)
        else {
            return Ok(LossOutcome::Conflict);
        };
        let recorded = Gaps::of(c, l.generation, l.file_id);
        let owed: Vec<_> = l
            .spans
            .iter()
            .filter(|s| !recorded.holds(l.file_id, s.start, s.end, s.first, s.last))
            .collect();
        if owed.is_empty() {
            return Ok(LossOutcome::Nothing);
        }
        if copy.is_some_and(|o| o.answer(l.file_id, written_at) == CopyAnswer::MayCome) {
            return Ok(LossOutcome::MayCome);
        }
        if covering(c, range, &Damaged::of(marked, c)).is_some() {
            return Ok(LossOutcome::Covered);
        }
        for s in &owed {
            self.append_lost(l.generation, l.file_id, s, by, written_at)?;
        }
        Ok(LossOutcome::Recorded(owed.len()))
    }

    pub(super) fn append_lost(
        &mut self,
        generation: u32,
        file_id: u64,
        s: &LostSpan,
        by: Recorder,
        written_at: i64,
    ) -> Result<u64, DriveError> {
        let first = (generation, s.first);
        let loss = LostRange {
            identity: first,
            first,
            last: (generation, s.last),
            file_id,
            offset: s.start,
            length: s.end - s.start,
            cause: s.cause,
            boot_id: by.boot_id,
            id_floor: 0,
            time_before: s.time_before,
            time_after: s.time_after,
            extends: false,
            stamp: by.stamp,
            positions: None,
        };
        let old = self.appender.catalogue().losses().flat_map(|l| {
            let files = l.files.iter().map(|f| &f.record);
            l.log.iter().chain(files)
        });
        // Held by position alone is not enough: the bytes may be another record's (A2.3 item 7).
        let (rec, _) = extend_recorded(old, &loss);
        self.append(Body::LostRange(rec), written_at)
    }
}

/// The live hot segments with an uncleared finding of damage, for health (A2.3), refreshed as the slot is given back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DamagedSegments {
    /// Each with the compacted files that cover it by the records alone.
    segments: Vec<(u64, Option<Vec<FileRef>>)>,
    has_backup: bool,
}

impl DamagedSegments {
    pub(crate) fn of(c: &Catalogue) -> Self {
        let recorded = Damaged::of([], c);
        Self {
            segments: findings(c)
                .map(|e| {
                    let d = &e.description;
                    let by = d.range.and_then(|r| covering(c, r, &recorded));
                    (d.file_id, by)
                })
                .collect(),
            has_backup: c.has_backup(),
        }
    }

    /// `SegmentDamaged` for each segment but one that files not `marked` cover on a store with no backup, which leaves
    /// by the release (A1.3 step 2).
    pub(crate) fn reasons(&self, attached: bool, latch: &Latch) -> Vec<Reason> {
        if self.segments.is_empty() {
            return Vec::new();
        }
        let marked = super::super::compact::job::release_holds(latch);
        self.segments
            .iter()
            .filter(|(_, by)| {
                let covered = by
                    .as_ref()
                    .is_some_and(|h| h.iter().all(|f| !marked.contains(f)));
                !covered || attached || self.has_backup
            })
            .map(|&(file_id, _)| Reason::SegmentDamaged { file_id })
            .collect()
    }
}

/// The live hot log segments an uncleared record says are damaged there.
pub(crate) fn findings(c: &Catalogue) -> impl Iterator<Item = &FileEntry> {
    c.quarantined()
        .keys()
        .filter(|f| f.kind == kind::LOG_SEGMENT && c.damaged_on_hot(**f))
        .filter_map(|f| listed(c, f.file_id))
}

/// The position ranges of [`findings`], each with the wall time of its latest record.
pub(crate) fn segment_findings(c: &Catalogue) -> Vec<((LogPos, LogPos), i64)> {
    let pos = |(generation, sequence)| LogPos {
        generation,
        sequence,
    };
    findings(c)
        .filter_map(|e| {
            let d = &e.description;
            let at = c.found_at(*c.quarantined().get(&d.file_ref())?)?;
            d.range.map(|(a, z)| ((pos(a), pos(z)), at))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_covered_damaged_segment_is_named_only_on_a_store_with_a_backup() {
        let named = |has_backup, attached| {
            let d = DamagedSegments {
                segments: vec![(5, Some(Vec::new()))],
                has_backup,
            };
            d.reasons(attached, &Latch::default())
        };
        assert!(named(false, false).is_empty());
        let reason = [Reason::SegmentDamaged { file_id: 5 }];
        assert_eq!(named(true, false), reason, "a backup, none attached");
        assert_eq!(named(false, true), reason, "attached");
    }
}
