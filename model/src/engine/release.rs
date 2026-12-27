//! Release of compacted log segments (§7 Release; chunk track design 6.1), and under a backup (§7 Release (store
//! with a backup)).

use std::collections::{BTreeMap, BTreeSet};

use super::lost::LogLoss;
use super::{EntryBody, FileClass, FileId, Locality, ManifestOp, ManifestRecord, Model};
use crate::types::{Nanos, Position};

/// The precondition of §7 Release a segment fails, the first in the rule's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Held {
    /// Item 1: not a sealed, listed, local segment that a run names.
    NotCompacted,
    /// Items 1 to 4: a live compacted file meeting the segment is not readable, or a position has no holder and no
    /// lost file names it.
    Uncovered,
    /// Item 5: the clock is not synchronised.
    Unsynchronised,
    /// Item 5: `release_after` has not passed since the latest of the seal, each holder's publish and each meeting
    /// lost file's first loss record.
    Hold,
    /// Item 5: the grace hour has not passed since the start.
    Grace,
    /// A live lease names an epoch older than a holder's publish (X-6, Q-4290).
    Lease,
    /// Item 6: a lower segment of the generation is still local, or this is the highest sealed one.
    Order,
    /// Item 7: an unacknowledged log-scoped lost range names a position of the segment (spec §7 Release, Q-9320,
    /// K-3 R-2).
    Lost,
    /// The segment holds a label change and no label part covers it (spec §7 Release, Q-9986, Q-11535).
    NoLabelPart,
    /// The engine is down or read-only.
    Down,
    /// With a backup: the segment or a holder has no copy in the bucket (§7 Release (store with a backup)).
    NotCopied,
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

    /// Whether segment `f` may be released now: the first precondition it fails, in the rule's order. The seal time
    /// stands in for its last commit time (it is never earlier). Takes `&mut self` because looking at the leases
    /// expires stale ones.
    pub fn release_check(&mut self, f: FileId) -> Result<(), Held> {
        self.holds(f).first().map_or(Ok(()), |h| Err(*h))
    }

    /// Every precondition of §7 Release segment `f` fails; empty exactly when it may be released.
    pub fn release_holds(&mut self, f: FileId) -> BTreeSet<Held> {
        self.holds(f).into_iter().collect()
    }

    fn holds(&mut self, f: FileId) -> Vec<Held> {
        if self.vol().is_err() {
            return vec![Held::Down];
        }
        let leases = self.live_lease_epochs();
        let Ok(v) = self.vol() else {
            return vec![Held::Down];
        };
        let started = v.started;
        if v.read_only {
            return vec![Held::Down];
        }
        let Some(file) = self.disk.files.get(&f) else {
            return vec![Held::NotCompacted];
        };
        let listed = self.disk.listed_at(self.disk.latest_epoch());
        let Some(sealed_at) = file.sealed_at.filter(|_| file.sealed) else {
            return vec![Held::NotCompacted];
        };
        if file.class != FileClass::Segment
            || !listed.contains(&f)
            || self.disk.locality(f) != Locality::Hot
            || !self.disk.compacted_segments().contains(&f)
        {
            return vec![Held::NotCompacted];
        }
        let mut out = Vec::new();
        let positions: BTreeSet<Position> = file.entries().map(|e| e.position).collect();
        let Some(span) = self.disk.span(f) else {
            return vec![Held::NotCompacted];
        };
        // R-1 (D-4): holders by range, as the engine's catalogue test.
        let holders: Vec<FileId> = listed
            .iter()
            .copied()
            .filter(|h| self.disk.files[h].class != FileClass::Segment && self.disk.meets(*h, span))
            .collect();
        let held: BTreeSet<Position> = holders
            .iter()
            .flat_map(|h| self.disk.files[h].entries().map(|e| e.position))
            .collect();
        if holders
            .iter()
            .any(|h| self.disk.locality(*h) != Locality::Hot)
            || positions
                .iter()
                .any(|p| !held.contains(p) && !self.disk.file_scoped(*p))
        {
            out.push(Held::Uncovered);
        }
        if !self.clock_synchronised {
            out.push(Held::Unsynchronised);
        }
        let lost_meeting: Vec<Nanos> = self
            .disk
            .lost_files()
            .into_iter()
            .filter(|(l, ..)| self.disk.meets(*l, span))
            .filter_map(|(l, ..)| self.disk.lost_at(l))
            .collect();
        // K-3 R-3: the hold also runs from the first record of each log-scoped loss meeting the segment.
        let log_losses = self.disk.log_losses();
        let log_meeting = log_losses
            .values()
            .filter(|l| l.from <= span.1 && span.0 <= l.to)
            .map(|l| l.first_at);
        let origin = holders
            .iter()
            .map(|h| self.published_at(*h))
            .chain(lost_meeting)
            .chain(log_meeting)
            .fold(sealed_at, Nanos::max);
        if self.wall < origin.saturating_add(self.config.release_after) {
            out.push(Held::Hold);
        }
        if self.mono - started < self.config.grace {
            out.push(Held::Grace);
        }
        let newest_holder = holders
            .iter()
            .map(|h| self.published_epoch(*h))
            .max()
            .unwrap_or(u64::MAX);
        if leases.iter().any(|e| *e < newest_holder) {
            out.push(Held::Lease);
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
            out.push(Held::Order);
        }
        // I-3: a gap segment no longer holds its lost positions, so without a backup its range is what meets a loss.
        let range_meets = !self.disk.has_backup()
            && self.disk.span(f).is_some_and(|(a, b)| {
                log_losses
                    .values()
                    .any(|l| !l.acknowledged && l.from <= b && a <= l.to)
            });
        if range_meets || positions.iter().any(|p| self.lost_holds(*p, &log_losses)) {
            out.push(Held::Lost);
        }
        if file
            .entries()
            .any(|e| matches!(e.body, EntryBody::Label(_)))
        {
            out.push(Held::NoLabelPart);
        }
        if self.disk.has_backup() && !self.copied(std::iter::once(f).chain(holders)) {
            out.push(Held::NotCopied);
        }
        out
    }

    /// Every file of `files` has an object in the bucket.
    fn copied(&self, mut files: impl Iterator<Item = FileId>) -> bool {
        files.all(|f| self.disk.bucket.objects.contains_key(&f))
    }

    /// With no backup an unacknowledged log-scoped loss holds `p` (Q-9320, K-3 R-2); with one the call records
    /// per position and the test stays by position (Q-9411).
    fn lost_holds(&self, p: Position, log_losses: &BTreeMap<Position, LogLoss>) -> bool {
        if self.disk.has_backup() {
            self.disk.is_lost(p) && !self.disk.file_scoped(p)
        } else {
            log_losses
                .values()
                .any(|l| !l.acknowledged && l.from <= p && p <= l.to)
        }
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
        self.release_at_most(usize::MAX)
    }

    /// As [`Model::release`], stopping after `n` segments: an executor releases one a turn and may stop between two.
    pub fn release_at_most(&mut self, n: usize) -> Vec<FileId> {
        let mut out = Vec::new();
        let candidates: Vec<FileId> = self.disk.hot.iter().copied().collect();
        for f in candidates {
            if out.len() >= n {
                break;
            }
            // Item 6 counts a segment released earlier in this pass.
            if self.release_check(f).is_ok() {
                let span = self
                    .disk
                    .span(f)
                    .expect("a released segment holds a position");
                if self
                    .disk
                    .lost_files()
                    .iter()
                    .any(|(l, ..)| self.disk.meets(*l, span))
                {
                    self.counters.released_under_file_loss += 1;
                }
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

    /// Removes from the fast disk each retired compacted file whose retiring record is `grace` old on the monotonic
    /// clock (or the start, if later) and that no live lease predates (D-8, Q-9262); with a backup, only once every
    /// listed compacted file, the merge outputs among them, has a copy in the bucket.
    pub fn remove_retired(&mut self) -> Vec<FileId> {
        if self.disk.has_backup() && !self.copied(self.disk.compacted_listed().into_iter()) {
            return Vec::new();
        }
        let leases = self.live_lease_epochs();
        let Ok(v) = self.vol() else {
            return Vec::new();
        };
        if v.read_only {
            return Vec::new();
        }
        let out: Vec<FileId> = self
            .disk
            .retired()
            .into_iter()
            .filter(|(f, (epoch, _))| {
                let since = v
                    .retired_mono
                    .get(epoch)
                    .copied()
                    .unwrap_or(v.started)
                    .max(v.started);
                self.disk.hot.contains(f)
                    && self.disk.files[f].class != FileClass::Segment
                    && self.mono - since >= self.config.grace
                    && !leases.iter().any(|e| e < epoch)
            })
            .map(|(f, _)| f)
            .collect();
        for f in &out {
            self.disk.hot.remove(f);
        }
        out
    }
}
