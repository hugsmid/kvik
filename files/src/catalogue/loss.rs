//! Losses, their acknowledgement and the corruptions seen (`format.md` A.14, Q-7030).

use std::collections::{BTreeMap, BTreeSet};

use kvik_log::manifest::{LostRange, RecordPosition};

use super::Catalogue;
use crate::corruption::Corruption;
use crate::desc::{FileRef, kind};
use crate::record::{
    AckedLoss, Acknowledgement, OUTCOME_FROM_COPY, OUTCOME_OPERATOR, OUTCOME_READS_CLEAN,
    OUTCOME_RESEND_ENDED, OUTCOME_RESTORED,
};

/// One field-1 entry of an acknowledgement or closing record (`format.md` A.14 `0x24`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Closing {
    /// The record's epoch.
    pub epoch: u64,
    /// The first position, as reported.
    pub first: RecordPosition,
    /// The last position, as reported.
    pub last: RecordPosition,
    /// The outcome, 3 where the record has none.
    pub outcome: u8,
    /// Field 4, with outcome 1.
    pub restored: Option<u64>,
}

impl Closing {
    /// Whether it is a closing record of self-repair (outcome 1 or 2), which closes a file's part by epoch (repair-85c I-6).
    pub fn by_engine(&self) -> bool {
        matches!(self.outcome, OUTCOME_RESTORED | OUTCOME_RESEND_ENDED)
    }

    fn covers(&self, first: RecordPosition, last: RecordPosition) -> bool {
        self.first <= first && last <= self.last
    }
}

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
    /// Whether its log-scoped part is absent or inside the acknowledged ranges (Q-9690, Q-11591).
    pub log_acknowledged: bool,
    /// Every log-scoped record's bytes as `(file_id, offset, length)`, in order (compaction C-1).
    pub log_spans: Vec<(u64, u64, u64)>,
    /// Whether `log_acknowledged` holds and every file's part is closed: its finding seen, or a closing record of
    /// outcome 1 or 2 above its record over its range (repair-85c I-6, Q-10425).
    pub acknowledged: bool,
    /// The latest `written_at` of the records that name it (repair-85c R-4).
    pub written_at: i64,
    /// Every log-scoped record as `(epoch, first, last)`, in order.
    log_records: Vec<(u64, RecordPosition, RecordPosition)>,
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
    /// The epoch of the latest record naming it under this identity: a closing record of outcome 1 closes only
    /// records below it (`format.md` A.14).
    pub latest_epoch: u64,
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
    pub(super) fn record_loss(&mut self, epoch: u64, written_at: i64, l: &LostRange) {
        let loss = self.losses.entry(l.identity).or_insert_with(|| Loss {
            log: None,
            files: Vec::new(),
            epochs: Vec::new(),
            log_epoch: None,
            log_spans: Vec::new(),
            log_acknowledged: false,
            acknowledged: false,
            written_at,
            log_records: Vec::new(),
            latest: l.clone(),
        });
        loss.written_at = loss.written_at.max(written_at);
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
                match loss.files.iter_mut().find(|f| f.file == file) {
                    Some(f) => f.latest_epoch = epoch,
                    None => loss.files.push(LostFile {
                        file,
                        record: l.clone(),
                        epoch,
                        latest_epoch: epoch,
                        positions,
                        finding,
                    }),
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
                loss.log_records.push((epoch, l.first, l.last));
                loss.log_spans.push((l.file_id, l.offset, l.length));
                loss.log_epoch.get_or_insert(epoch);
            }
        }
        loss.latest = l.clone();
        loss.epochs.push(epoch);
        self.refresh_acks();
    }

    /// A field-1 entry; `outcome` `None` reads as 3, as a restore record's carried one does (repair-85c R-17).
    pub(super) fn record_ack(
        &mut self,
        epoch: u64,
        l: &AckedLoss,
        outcome: Option<u8>,
        restored: Option<u64>,
    ) {
        let c = Closing {
            epoch,
            first: l.first,
            last: l.last,
            outcome: outcome.unwrap_or(OUTCOME_OPERATOR),
            restored,
        };
        self.acks.entry(l.identity).or_default().push(c);
        self.refresh_acks();
    }

    pub(super) fn apply_ack(&mut self, epoch: u64, a: &Acknowledgement) {
        for l in &a.losses {
            self.record_ack(epoch, l, a.outcome, a.restored);
        }
        if a.seen.is_empty() {
            return;
        }
        // Outcome 5 clears its finding without seeing it (restore-83 2.4 S6): it stays for an operator to see.
        if a.outcome != Some(OUTCOME_FROM_COPY) {
            self.seen.extend(a.seen.iter().copied());
        }
        if matches!(a.outcome, Some(OUTCOME_READS_CLEAN | OUTCOME_FROM_COPY)) {
            for c in &a.seen {
                self.cleared.insert(*c);
                if let Corruption::File { file, .. } = c {
                    self.refresh_quarantined(*file);
                }
            }
        }
        self.refresh_acks();
    }

    /// Names seen the finding of a carried file-scoped loss the source acknowledged (`0x25` field 15, Q-8963).
    pub(super) fn see_carried_file_loss(&mut self, identity: RecordPosition, file_id: u64) {
        let Some(l) = self.losses.get(&identity) else {
            return;
        };
        if let Some(f) = l.files.iter().find(|f| f.file.file_id == file_id) {
            self.seen.insert(f.finding);
        }
        self.refresh_acks();
    }

    pub(super) fn record_finding(&mut self, file: FileRef, epoch: u64) {
        self.findings.entry(file).or_default().insert(epoch);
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

    /// Every loss's state: an entry closes by position whatever identity it names, and a later record can void an
    /// outcome 1.
    fn refresh_acks(&mut self) {
        let ids: Vec<RecordPosition> = self.losses.keys().copied().collect();
        for id in ids {
            self.refresh_ack(id);
        }
    }

    /// Whether a closing record of outcome 1 no longer closes what it names: a lost-range record written after it
    /// meets its range (`format.md` A.14; repair-85c I-12).
    pub fn closing_void(&self, c: &Closing) -> bool {
        c.outcome == OUTCOME_RESTORED
            && self.losses.values().any(|l| {
                l.log_records
                    .iter()
                    .copied()
                    .chain(
                        l.files
                            .iter()
                            .map(|f| (f.latest_epoch, f.record.first, f.record.last)),
                    )
                    .any(|(e, a, b)| e > c.epoch && a <= c.last && c.first <= b)
            })
    }

    /// Whether a closing record of outcome 1 or 2 written after `epoch`, under any identity, covers `first..=last`:
    /// one names the loss's identity and extent, and ranges that meet are one loss (Q-1102).
    fn engine_closes(&self, epoch: u64, first: RecordPosition, last: RecordPosition) -> bool {
        self.acks.values().flatten().any(|c| {
            c.by_engine() && c.epoch > epoch && c.covers(first, last) && !self.closing_void(c)
        })
    }

    fn refresh_ack(&mut self, identity: RecordPosition) {
        let Some(l) = self.losses.get(&identity) else {
            return;
        };
        // The log-scoped part closes by range: inside the union of the entries of every identity, since ranges that
        // meet are one loss (Q-1108), with an entry of its own (corruption-ack B1) unless closing records alone cover
        // it, as they name one identity; outcome 1 only while no later record meets it (Q-11591).
        let log = l.log.as_ref().is_none_or(|r| {
            let live = || {
                self.acks
                    .values()
                    .flatten()
                    .filter(|c| !self.closing_void(c))
            };
            let own = self
                .acks
                .get(&identity)
                .is_some_and(|v| v.iter().any(|c| !self.closing_void(c)));
            let engine = live().filter(|c| c.by_engine()).map(|c| (c.first, c.last));
            covered(live().map(|c| (c.first, c.last)), r.first, r.last)
                && (own || covered(engine, r.first, r.last))
        });
        let files = l.files.iter().all(|f| {
            self.seen.contains(&f.finding)
                || self.engine_closes(f.latest_epoch, f.record.first, f.record.last)
        });
        if let Some(l) = self.losses.get_mut(&identity) {
            l.log_acknowledged = log;
            l.acknowledged = log && files;
        }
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

/// Whether `ranges` together hold every position of `first..=last`; positions follow one another within a generation.
fn covered(
    ranges: impl Iterator<Item = (RecordPosition, RecordPosition)>,
    first: RecordPosition,
    last: RecordPosition,
) -> bool {
    let mut ranges: Vec<_> = ranges.collect();
    ranges.sort();
    let mut need = first;
    for (a, b) in ranges {
        if a > need {
            return false;
        }
        if b >= last {
            return true;
        }
        if b >= need {
            let Some(s) = b.1.checked_add(1) else {
                return false;
            };
            need = (b.0, s);
        }
    }
    false
}
