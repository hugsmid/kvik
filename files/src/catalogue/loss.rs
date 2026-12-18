//! Losses, their acknowledgement and the corruptions seen (`format.md` A.14, Q-7030).

use std::collections::{BTreeMap, BTreeSet};

use kvik_log::manifest::{LostRange, RecordPosition};

use super::Catalogue;
use crate::corruption::Corruption;
use crate::desc::{FileRef, kind};
use crate::quarantine::Reason;
use crate::record::{
    AckedLoss, Acknowledgement, OUTCOME_FROM_COPY, OUTCOME_READS_CLEAN, OUTCOME_REBUILT_IN_PLACE,
};

/// One loss, under its identity: a log-scoped part and the compacted files lost under it, kept apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Loss {
    /// The log-scoped part: the latest record without fields 14 and 15, its range widened to every such range.
    pub log: Option<LostRange>,
    /// The files lost, each once, in the order first recorded.
    pub files: Vec<LostFile>,
    /// The epochs of the records that name it, in order.
    pub epochs: Vec<u64>,
    /// The epoch of the first record of its log-scoped part (R-3, Q-9700).
    pub log_epoch: Option<u64>,
    /// Whether its log-scoped part is absent or inside an acknowledged range of its identity (Q-9690).
    pub log_acknowledged: bool,
    /// Every log-scoped record's bytes as `(file_id, offset, length)`, in order (compaction C-1).
    pub log_spans: Vec<(u64, u64, u64)>,
    /// Whether `log_acknowledged` holds and every file's finding is seen.
    pub acknowledged: bool,
    latest: LostRange,
}

/// A compacted file lost under a loss (`0x23` fields 14 and 15).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LostFile {
    /// The file.
    pub file: FileRef,
    /// The first record that named it.
    pub record: LostRange,
    /// That record's epoch, in memory only (Q-7695).
    pub epoch: u64,
    /// Its position count for the range's generation (field 15).
    pub positions: u64,
    /// The finding of the latest quarantine record naming it at or before that record.
    pub finding: Corruption,
}

impl Loss {
    /// The union of both parts' ranges, for listing.
    pub fn extent(&self) -> (RecordPosition, RecordPosition) {
        let ranges = self
            .log
            .iter()
            .chain(self.files.iter().map(|f| &f.record))
            .map(|l| (l.first, l.last));
        ranges
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
            .unwrap_or((self.latest.first, self.latest.last))
    }

    /// Its identity.
    pub fn identity(&self) -> RecordPosition {
        self.latest.identity
    }

    /// The latest record that names it, either part.
    pub fn latest(&self) -> &LostRange {
        &self.latest
    }
}

impl Catalogue {
    pub(super) fn record_loss(&mut self, epoch: u64, l: &LostRange) {
        let loss = self.losses.entry(l.identity).or_insert_with(|| Loss {
            log: None,
            files: Vec::new(),
            epochs: Vec::new(),
            log_epoch: None,
            log_spans: Vec::new(),
            log_acknowledged: false,
            acknowledged: false,
            latest: l.clone(),
        });
        match l.positions {
            Some(positions) => {
                let file = FileRef {
                    kind: kind::COMPACTED,
                    file_id: l.file_id,
                };
                let at = self
                    .findings
                    .get(&file)
                    .and_then(|v| v.last())
                    .copied()
                    .unwrap_or(0);
                let finding = Corruption::File { file, epoch: at };
                if !loss.files.iter().any(|f| f.file == file) {
                    loss.files.push(LostFile {
                        file,
                        record: l.clone(),
                        epoch,
                        positions,
                        finding,
                    });
                }
            }
            None => {
                let widened = match &loss.log {
                    Some(o) => LostRange {
                        first: o.first.min(l.first),
                        last: o.last.max(l.last),
                        ..l.clone()
                    },
                    None => l.clone(),
                };
                loss.log = Some(widened);
                loss.log_spans.push((l.file_id, l.offset, l.length));
                loss.log_epoch.get_or_insert(epoch);
            }
        }
        loss.latest = l.clone();
        loss.epochs.push(epoch);
        self.refresh_ack(l.identity);
    }

    pub(super) fn record_ack(&mut self, l: &AckedLoss) {
        self.acks
            .entry(l.identity)
            .or_default()
            .push((l.first, l.last));
        self.refresh_ack(l.identity);
    }

    pub(super) fn apply_ack(&mut self, a: &Acknowledgement) {
        for l in &a.losses {
            self.record_ack(l);
        }
        if a.seen.is_empty() {
            return;
        }
        // Outcomes 5 and 6 clear their finding without seeing it (restore-83 2.4 S6; self-repair A2.4): it stays for an
        // operator to see.
        if !matches!(
            a.outcome,
            Some(OUTCOME_FROM_COPY | OUTCOME_REBUILT_IN_PLACE)
        ) {
            self.seen.extend(a.seen.iter().copied());
        }
        if matches!(
            a.outcome,
            Some(OUTCOME_READS_CLEAN | OUTCOME_FROM_COPY | OUTCOME_REBUILT_IN_PLACE)
        ) {
            for c in &a.seen {
                self.cleared.insert(*c);
                if let Corruption::File { file, .. } = c {
                    self.refresh_quarantined(*file);
                }
            }
        }
        let ids: Vec<RecordPosition> = self.losses.keys().copied().collect();
        for id in ids {
            self.refresh_ack(id);
        }
    }

    /// Names seen the finding of a carried file-scoped loss the source acknowledged (`0x25` field 15, Q-8963).
    pub(super) fn see_carried_file_loss(&mut self, identity: RecordPosition, file_id: u64) {
        let Some(l) = self.losses.get(&identity) else {
            return;
        };
        if let Some(f) = l.files.iter().find(|f| f.file.file_id == file_id) {
            self.seen.insert(f.finding);
        }
        self.refresh_ack(identity);
    }

    pub(super) fn record_finding(&mut self, file: FileRef, epoch: u64, reason: Reason) {
        self.findings.entry(file).or_default().insert(epoch);
        self.finding_reasons.insert(epoch, reason);
        self.refresh_quarantined(file);
    }

    fn refresh_quarantined(&mut self, file: FileRef) {
        let latest = self.findings.get(&file).and_then(|v| {
            v.iter()
                .rev()
                .find(|e| {
                    !self
                        .cleared
                        .contains(&Corruption::File { file, epoch: **e })
                })
                .copied()
        });
        match latest {
            Some(e) => self.quarantined.insert(file, e),
            None => self.quarantined.remove(&file),
        };
    }

    pub(super) fn refresh_ack(&mut self, identity: RecordPosition) {
        let Some(l) = self.losses.get(&identity) else {
            return;
        };
        let log = l.log.as_ref().is_none_or(|r| {
            self.acks
                .get(&identity)
                .is_some_and(|v| v.iter().any(|(a, b)| *a <= r.first && r.last <= *b))
        });
        let files = l.files.iter().all(|f| self.seen.contains(&f.finding));
        if let Some(l) = self.losses.get_mut(&identity) {
            l.log_acknowledged = log;
            l.acknowledged = log && files;
        }
    }

    /// Whether `f` has an uncleared finding whose record says the hot file itself is damaged (reason 1): the other
    /// reasons say a copy elsewhere is, and the hot file is whole (Q-10500).
    pub fn damaged_on_hot(&self, f: FileRef) -> bool {
        self.findings.get(&f).is_some_and(|v| {
            v.iter().any(|e| {
                self.finding_reasons.get(e) == Some(&Reason::DamagedOnHot)
                    && !self
                        .cleared
                        .contains(&Corruption::File { file: f, epoch: *e })
            })
        })
    }

    /// Every finding of every file a quarantine record names, cleared or not.
    pub fn findings(&self) -> impl Iterator<Item = Corruption> + '_ {
        self.findings.iter().flat_map(|(f, v)| {
            v.iter().map(|e| Corruption::File {
                file: *f,
                epoch: *e,
            })
        })
    }

    /// Every corruption the records show, with whether an acknowledgement names it seen: each file finding and
    /// each loss by its identity (`spec.md` §8 Attention).
    pub fn corruptions(&self) -> impl Iterator<Item = (Corruption, bool)> + '_ {
        self.findings()
            .chain(self.losses.keys().map(|id| Corruption::Loss(*id)))
            .map(|c| (c, self.seen.contains(&c)))
    }

    /// The corruptions an acknowledgement names seen.
    pub fn seen(&self) -> &BTreeSet<Corruption> {
        &self.seen
    }

    /// Every file a file-scoped lost-range record names, each once.
    pub fn lost_files(&self) -> impl Iterator<Item = &LostFile> {
        let mut once = BTreeSet::new();
        self.losses
            .values()
            .flat_map(|l| l.files.iter())
            .filter(move |f| once.insert(f.file))
    }

    /// The epoch of the earliest record naming `f` lost, under any identity.
    pub fn lost_file_epoch(&self, f: FileRef) -> Option<u64> {
        self.losses
            .values()
            .flat_map(|l| l.files.iter())
            .filter(|l| l.file == f)
            .map(|l| l.epoch)
            .min()
    }

    /// Whether a file-scoped lost-range record names `f`.
    pub fn is_lost_file(&self, f: FileRef) -> bool {
        self.lost_files().any(|l| l.file == f)
    }

    /// The positions of generation `g` that recorded file losses take from the live files, each file once (Q-7024).
    pub fn lost_file_positions(&self, g: u32) -> u64 {
        self.lost_files()
            .filter(|f| f.record.first.0 == g)
            .map(|f| f.positions)
            .fold(0, u64::saturating_add)
    }
}

pub(super) type Findings = BTreeMap<FileRef, BTreeSet<u64>>;
