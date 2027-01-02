//! Recording a compacted file lost on a store with no backup, and the range facts release and the call share
//! (§7 Release, §8 Self-repair; RX3b, `release-under-file-loss-2` 3.1 and 3.2).

use std::collections::{BTreeMap, BTreeSet};

use super::{Corruption, Disk, Error, FileClass, FileId, ManifestOp, ManifestRecord, Model};
use crate::recovery::{Acknowledged, LossCause, LostRecord, Outcome, cover};
use crate::types::{Nanos, Position};

/// A file-lost call (`Model::record_file_lost`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordLost {
    /// The compacted file.
    pub file: FileId,
    /// Pass over held sources when the file has no whole-file repair source (Q-7100 3.1 a).
    pub abandon_sources: bool,
}

/// One log-scoped loss, its records folded (`Disk::log_losses`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogLoss {
    /// First position of its widened range.
    pub from: Position,
    /// Last position of its widened range.
    pub to: Position,
    /// When the first log-scoped record of its identity was written (Q-9700).
    pub first_at: Nanos,
    /// Whether it is closed ([`Disk::log_losses`]).
    pub acknowledged: bool,
}

/// What a call passed over: each list ascending.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Abandoned {
    /// Local log segments the file's range meets.
    pub segments: Vec<FileId>,
    /// Retired inputs still on the fast disk.
    pub kept_inputs: Vec<FileId>,
}

/// Why a file-lost call is refused, in the order checked (inputs, then log, then files).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LostRefusal {
    /// Not a listed compacted file.
    NotCompacted,
    /// The file's positions are empty or cross a generation.
    RangeUnsupported,
    /// The hot copy reads clean.
    ReadsClean,
    /// A retired input of the file is still on the fast disk.
    InputsHeld(FileId),
    /// A local log segment meets the file's range.
    LogHolds(FileId),
    /// A healthy compacted file outside the file's run meets its range.
    FileHolds(FileId),
}

impl Disk {
    /// Lowest and highest position of the file's entries.
    pub fn span(&self, f: FileId) -> Option<(Position, Position)> {
        let file = self.files.get(&f)?;
        let lo = file.entries().map(|e| e.position).min()?;
        let hi = file.entries().map(|e| e.position).max()?;
        Some((lo, hi))
    }

    /// Whether the file's span overlaps `span`.
    pub fn meets(&self, f: FileId, span: (Position, Position)) -> bool {
        self.span(f)
            .is_some_and(|(a, b)| a <= span.1 && span.0 <= b)
    }

    fn publishing(&self, f: FileId) -> Option<&ManifestRecord> {
        self.manifest.iter().rev().find(
            |r| matches!(&r.op, ManifestOp::Publish { added, .. } if added.iter().any(|a| a.file == f)),
        )
    }

    /// The epoch of the latest record publishing `f`: two files are of one run when equal.
    pub fn run_of(&self, f: FileId) -> Option<u64> {
        self.publishing(f).map(|r| r.epoch)
    }

    /// Direct inputs: a run output's segments, or the files a merge output's record retired.
    pub fn inputs_of(&self, f: FileId) -> Vec<FileId> {
        match self.publishing(f).map(|r| &r.op) {
            Some(ManifestOp::Publish { added, retired, .. }) => {
                let from = &added
                    .iter()
                    .find(|a| a.file == f)
                    .expect("publishes f")
                    .from;
                if from.is_empty() {
                    retired.clone()
                } else {
                    from.clone()
                }
            }
            _ => Vec::new(),
        }
    }

    /// Compacted inputs, direct and deeper.
    pub fn under(&self, f: FileId) -> BTreeSet<FileId> {
        let mut out = BTreeSet::new();
        let mut stack = self.inputs_of(f);
        while let Some(g) = stack.pop() {
            if self
                .files
                .get(&g)
                .is_some_and(|s| s.class != FileClass::Segment)
                && out.insert(g)
            {
                stack.extend(self.inputs_of(g));
            }
        }
        out
    }

    /// Present on the fast disk, whatever any record says (H-8).
    pub fn on_disk(&self, f: FileId) -> bool {
        self.hot.contains(&f)
    }

    /// Whether `p` is a position of a file a `FileLost` record names.
    pub fn file_scoped(&self, p: Position) -> bool {
        self.lost_files().iter().any(|(f, ..)| {
            self.files
                .get(f)
                .is_some_and(|s| s.entries().any(|e| e.position == p))
        })
    }

    /// Indices of the lost-range records a file-lost call wrote: the records just before its `FileLost`, one per
    /// run of its file's positions (Q-9411).
    pub fn call_records(&self) -> BTreeSet<usize> {
        let mut of_call = BTreeSet::new();
        for (i, r) in self.manifest.iter().enumerate() {
            if let ManifestOp::FileLost { file, .. } = r.op {
                let mut runs = 0;
                let mut last: Option<Position> = None;
                for p in self.files[&file]
                    .entries()
                    .map(|e| e.position)
                    .collect::<BTreeSet<_>>()
                {
                    if last.map(|l| l.next()) != Some(p) {
                        runs += 1;
                    }
                    last = Some(p);
                }
                of_call.extend((0..i).rev().take(runs));
            }
        }
        of_call
    }

    /// Every file recorded lost under `ids`, listed again or not; none if their loss was closed as restored in full
    /// after the last of them, since a later loss of the log alone is no loss of files.
    pub fn files_of_loss(&self, ids: &[Position]) -> BTreeSet<FileId> {
        let closed = self.acknowledged();
        let ended = |epoch: u64, identity: Position| {
            closed.iter().any(|(e, a)| {
                *e > epoch && a.identity == identity && matches!(a.outcome, Outcome::Restored(_))
            })
        };
        let mut open = false;
        let mut files = BTreeSet::new();
        for r in &self.manifest {
            if let ManifestOp::FileLost { file, identity, .. } = r.op
                && ids.contains(&identity)
            {
                files.insert(file);
                open |= !ended(r.epoch, identity);
            }
        }
        if open { files } else { BTreeSet::new() }
    }

    /// Whether a lost range no file-lost call wrote names `p` (spec §7 Release, H-3, Q-9320).
    pub fn log_scoped(&self, p: Position) -> bool {
        let of_call = self.call_records();
        self.manifest.iter().enumerate().any(|(i, r)| {
            !of_call.contains(&i)
                && matches!(r.op, ManifestOp::LostRange { from, to, .. } if from <= p && p <= to)
        })
    }

    /// Log-scoped losses by identity: the widened range of their records outside file-lost calls, the time of the
    /// first log-scoped record naming the identity, and whether it is closed: the live entries of every identity
    /// together cover the range, with one of its own or closing records alone (K-3 R-2, Q-11591).
    pub fn log_losses(&self) -> BTreeMap<Position, LogLoss> {
        let of_call = self.call_records();
        let mut out: BTreeMap<Position, LogLoss> = BTreeMap::new();
        for (i, r) in self.manifest.iter().enumerate() {
            let ManifestOp::LostRange {
                from, to, identity, ..
            } = r.op
            else {
                continue;
            };
            if of_call.contains(&i) {
                continue;
            }
            out.entry(identity)
                .and_modify(|l| {
                    l.from = l.from.min(from);
                    l.to = l.to.max(to);
                })
                .or_insert(LogLoss {
                    from,
                    to,
                    first_at: r.at,
                    acknowledged: false,
                });
        }
        let records = self.lost_records();
        let mut live = self.acknowledged();
        live.retain(|(epoch, a)| {
            let again = |r: &LostRecord| r.epoch > *epoch && r.from <= a.to && a.from <= r.to;
            !(matches!(a.outcome, Outcome::Restored(_)) && records.iter().any(again))
        });
        let closing = |a: &Acknowledged| a.outcome != Outcome::Operator;
        for (id, l) in &mut out {
            let of = |only: &dyn Fn(&Acknowledged) -> bool| {
                let ranges = live.iter().filter(|(_, a)| only(a));
                cover(l.from, l.to, ranges.map(|(_, a)| (a.from, a.to)))
            };
            let own = live.iter().any(|(_, a)| a.identity == *id);
            l.acknowledged = (own && of(&|_| true)) || of(&closing);
        }
        out
    }

    /// The latest `FileLost` record of each file, listed again since or not: the file, its loss and its finding.
    pub fn last_lost_records(&self) -> Vec<(FileId, Position, u64)> {
        let mut out = BTreeMap::new();
        for r in &self.manifest {
            if let ManifestOp::FileLost {
                file,
                identity,
                finding,
            } = r.op
            {
                out.insert(file, (identity, finding));
            }
        }
        out.into_iter().map(|(f, (id, e))| (f, id, e)).collect()
    }

    /// Whether `finding` is one of a file whose latest `FileLost` record names another (Q-13134).
    pub(crate) fn lost_again_since(&self, finding: Corruption) -> bool {
        let Corruption::File(f, Some(e)) = finding else {
            return false;
        };
        let named = |r: &ManifestRecord| match r.op {
            ManifestOp::FileLost { file, finding, .. } if file == f => Some(finding),
            _ => None,
        };
        let last = self.manifest.iter().rev().find_map(named);
        last.is_some_and(|finding| finding != e)
    }

    /// The lowest identity of the losses that name `f`, listed again since or not: one lost again keeps it, even beside
    /// a lower loss (Q-13109).
    pub(super) fn loss_naming(&self, f: FileId) -> Option<Position> {
        let named = |r: &ManifestRecord| match r.op {
            ManifestOp::FileLost { file, identity, .. } if file == f => Some(identity),
            _ => None,
        };
        self.manifest.iter().filter_map(named).min()
    }

    /// The time of the first `FileLost` record naming `f`.
    pub fn lost_at(&self, f: FileId) -> Option<Nanos> {
        self.manifest.iter().find_map(|r| match r.op {
            ManifestOp::FileLost { file, .. } if file == f => Some(r.at),
            _ => None,
        })
    }

    /// A copy outside the fast disk exists or may come (Q-9261).
    pub fn has_backup(&self) -> bool {
        !self.cold.is_empty() || !self.bucket.objects.is_empty()
    }

    pub(crate) fn compacted_listed(&self) -> Vec<FileId> {
        self.listed_at(self.latest_epoch())
            .into_iter()
            .filter(|f| self.files[f].class != FileClass::Segment)
            .collect()
    }
}

impl Model {
    /// Whether a file-lost call for `file` would be refused, and what it would pass over; writes nothing. Skips the
    /// read-back (L-5), which only the call makes.
    pub fn lost_check(
        &self,
        file: FileId,
        abandon_sources: bool,
    ) -> Result<Abandoned, LostRefusal> {
        self.check_lost(file, abandon_sources, false)
    }

    fn check_lost(
        &self,
        f: FileId,
        abandon: bool,
        read_back: bool,
    ) -> Result<Abandoned, LostRefusal> {
        let d = &self.disk;
        if d.lost_files().iter().any(|(g, ..)| *g == f) || d.has_backup() {
            return Ok(Abandoned::default());
        }
        if !d.compacted_listed().contains(&f) {
            return Err(LostRefusal::NotCompacted);
        }
        let span = d
            .span(f)
            .filter(|(a, b)| a.generation == b.generation)
            .ok_or(LostRefusal::RangeUnsupported)?;
        if read_back && d.hot.contains(&f) && !d.corrupt.contains(&f) {
            return Err(LostRefusal::ReadsClean);
        }
        let inputs = d.inputs_of(f);
        let all = |kind: fn(FileClass) -> bool| {
            inputs
                .iter()
                .all(|g| kind(d.files[g].class) && d.on_disk(*g))
        };
        let source = !inputs.is_empty()
            && (all(|c| c == FileClass::Segment) || all(|c| c != FileClass::Segment));
        let waive = abandon && !source;
        let mut out = Abandoned {
            kept_inputs: d.under(f).into_iter().filter(|g| d.on_disk(*g)).collect(),
            segments: Vec::new(),
        };
        if let (Some(g), false) = (out.kept_inputs.first(), waive) {
            return Err(LostRefusal::InputsHeld(*g));
        }
        out.segments = d
            .listed_at(d.latest_epoch())
            .into_iter()
            .filter(|g| {
                let s = &d.files[g];
                s.class == FileClass::Segment && s.sealed && d.on_disk(*g) && d.meets(*g, span)
            })
            .collect();
        if let (Some(g), false) = (out.segments.first(), waive) {
            return Err(LostRefusal::LogHolds(*g));
        }
        let run = d.run_of(f);
        if let Some(g) = d.compacted_listed().into_iter().find(|g| {
            *g != f && d.meets(*g, span) && !d.quarantined.contains(g) && d.run_of(*g) != run
        }) {
            return Err(LostRefusal::FileHolds(g));
        }
        Ok(out)
    }

    /// Records compacted file `call.file` lost: on a store with no backup, refused as [`Model::lost_check`] says
    /// (and when its hot copy reads clean), else a quarantine record unless an unseen one names it (Q-7030), lost
    /// ranges over every position of the file, its `FileLost` record and a record retiring it. On a store with a
    /// backup, records as before (Q-9261). Refused while read-only.
    pub fn record_file_lost(&mut self, call: RecordLost) -> Result<Abandoned, Error> {
        if self.vol()?.read_only {
            return Err(Error::ReadOnly);
        }
        let f = call.file;
        if self.disk.lost_files().iter().any(|(g, ..)| *g == f) {
            return Ok(Abandoned::default());
        }
        if self.disk.has_backup() {
            self.record_with_backup(f);
            return Ok(Abandoned::default());
        }
        let out = self
            .check_lost(f, call.abandon_sources, true)
            .map_err(Error::LostRefused)?;
        let file = &self.disk.files[&f];
        let mine: BTreeSet<Position> = self
            .disk
            .visible_entries(f, file)
            .into_iter()
            .map(|e| e.position)
            .collect();
        let finding = self.finding(f);
        let lost: Vec<Position> = mine.iter().copied().collect();
        self.record_runs_of(self.disk.loss_naming(f), &lost, LossCause::Corruption);
        self.push_file_lost(f, &mine, finding);
        let epoch = self
            .disk
            .publish(self.wall, &[], Vec::new(), vec![f], Vec::new());
        let mono = self.mono;
        self.vol_mut()?.retired_mono.insert(epoch, mono);
        Ok(out)
    }

    /// The finding a file loss names: the latest quarantine record of `f` unless already seen, else a new one.
    fn finding(&mut self, f: FileId) -> u64 {
        let seen = self.seen();
        match self
            .quarantine_records()
            .into_iter()
            .filter(|(g, ..)| *g == f)
            .map(|(_, e, _)| e)
            .max()
        {
            Some(e) if !seen.contains(&super::Corruption::File(f, Some(e))) => e,
            _ => {
                self.record_quarantine(f, super::QuarantineCause::Damaged);
                self.disk.epoch() - 1
            }
        }
    }

    /// Lists a file recorded lost again once its copy is swapped in (Q-12876); nothing for any other file.
    pub(super) fn list_again(&mut self, f: FileId) {
        if !self.disk.lost_files().iter().any(|(g, ..)| *g == f) {
            return;
        }
        if let Some((_, hi)) = self.disk.span(f) {
            self.disk.cover(hi);
        }
        let epoch = self.disk.epoch();
        self.disk.manifest.push(ManifestRecord {
            epoch,
            at: self.wall,
            op: ManifestOp::FileBack { file: f },
        });
    }

    fn push_file_lost(&mut self, f: FileId, mine: &BTreeSet<Position>, finding: u64) {
        let (Some(lo), Some(hi)) = (mine.first().copied(), mine.last().copied()) else {
            return;
        };
        let meeting = || {
            let records = self.disk.lost_records();
            let met = records.iter().filter(|r| r.from <= hi && lo <= r.to);
            met.map(|r| r.identity).min()
        };
        let Some(identity) = self.disk.loss_naming(f).or_else(meeting) else {
            return;
        };
        let epoch = self.disk.epoch();
        self.disk.manifest.push(ManifestRecord {
            epoch,
            at: self.wall,
            op: ManifestOp::FileLost {
                file: f,
                identity,
                finding,
            },
        });
    }

    /// The call as it stood before RX3b, kept on a store with a backup (Q-9261): only positions no other readable
    /// file holds become lost; nothing is written for an unpublished or unreadable file.
    fn record_with_backup(&mut self, f: FileId) {
        if !self.disk.published().contains(&f) {
            return;
        }
        let Some(file) = self.disk.readable(f) else {
            return;
        };
        let mine: BTreeSet<Position> = self
            .disk
            .visible_entries(f, file)
            .into_iter()
            .map(|e| e.position)
            .collect();
        if mine.is_empty() {
            return;
        }
        let held = self.held_without(f, false);
        let lost: Vec<Position> = mine.difference(&held).copied().collect();
        let finding = self.finding(f);
        self.record_runs_of(self.disk.loss_naming(f), &lost, LossCause::Corruption);
        self.push_file_lost(f, &mine, finding);
    }
}
