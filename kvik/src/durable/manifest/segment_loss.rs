//! The records of a damaged sealed segment's lost positions, written under one drive, and
//! which damaged segments health names.

use std::collections::BTreeSet;

use kvik_files::catalogue::{Catalogue, FileEntry, Tier};
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_files::record::Body;
use kvik_files::release::covering;
use kvik_log::manifest::{LostRange, extend_recorded};
use kvik_log::writer::Position as LogPos;

use super::super::compact::gap::Gaps;
use super::super::lock;
use super::super::loss::Latch;
use super::super::repair::copy::{CopyAnswer, CopyOracle};
use super::super::repair::segment::loss::{LossOutcome, LostSpan, Marked, Recorder, SegmentLoss};
use super::{DriveError, StoreManifest};
use crate::health::Reason;

/// The entry of log segment `file_id` while it is listed, live and on hot.
pub(crate) fn listed(c: &Catalogue, file_id: u64) -> Option<&FileEntry> {
    let f = FileRef {
        kind: kind::LOG_SEGMENT,
        file_id,
    };
    c.file(f)
        .filter(|e| e.is_live() && e.tier == Tier::Hot && e.description.hash != [0; 32])
        .filter(|_| !c.released().contains_key(&f))
}

/// The listed, live segments on hot that a recorded log-scoped loss names by file and no compacted file counts: what a
/// start sealed over a loss, and what a crash left between a rebuild's rename and its record.
pub(crate) fn named_by_losses(c: &Catalogue) -> impl Iterator<Item = &FileEntry> {
    let named: BTreeSet<u64> = c
        .losses()
        .flat_map(|l| l.log_spans.iter().map(|s| s.0))
        .collect();
    named
        .into_iter()
        .filter_map(|f| listed(c, f))
        .filter(|e| !counted(c, e.description.file_ref()))
}

/// Whether a compacted file, live or not, names segment `f` as an input: outcome 6 is refused for it (`format.md`
/// A.14).
pub(crate) fn counted(c: &Catalogue, f: FileRef) -> bool {
    c.files()
        .any(|e| e.description.kind == kind::COMPACTED && e.description.inputs.contains(&f))
}

impl StoreManifest {
    /// Appends `0x24` outcome 6 giving a rebuilt segment its new `description` and clearing `finding`.
    pub(crate) fn restate_segment(
        &mut self,
        description: FileDescription,
        finding: Option<u64>,
        written_at: i64,
    ) -> Result<u32, DriveError> {
        let r = self.appender.restate(description, finding, written_at);
        let restatement = self.on_result(r)?;
        self.published
            .announce(self.appender.catalogue().last_epoch());
        Ok(restatement)
    }

    /// Whether the manifest may still take a record.
    pub(crate) fn can_write(&self) -> bool {
        !self.appender.is_faulted() && lock(&self.fault).is_none()
    }

    /// Appends one log-scoped `0x23` per span of `l` not recorded yet, each built from the catalogue as it stands at
    /// the append. `copies` is asked of the segment under `ask_own`, where the file is not the one described (I-9), and
    /// always of its damaged compacted files (Q-13862); `marked` are the files this run found damaged or unsupported.
    pub(crate) fn record_segment_loss(
        &mut self,
        l: &SegmentLoss<'_>,
        (copies, ask_own): (Option<&dyn CopyOracle>, bool),
        marked: Marked,
        by: Recorder,
        written_at: i64,
    ) -> Result<LossOutcome, DriveError> {
        let c = self.appender.catalogue();
        let file = FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: l.file_id,
        };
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
        let may_come = |f| copies.is_some_and(|o| o.answer(f, written_at) == CopyAnswer::MayCome);
        if ask_own && may_come(file) {
            return Ok(LossOutcome::MayCome);
        }
        let damaged = Damaged::of(marked, c);
        if covering(c, range, &damaged).is_some() {
            return Ok(LossOutcome::Covered);
        }
        let whole = covering(c, range, &Damaged::default());
        if whole.is_some_and(|h| h.into_iter().all(|f| !damaged.contains(&f) || may_come(f))) {
            return Ok(LossOutcome::MayCome);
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

/// The live hot segments with an uncleared finding of damage, for health, refreshed as the slot is given back.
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
    /// by the release.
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
