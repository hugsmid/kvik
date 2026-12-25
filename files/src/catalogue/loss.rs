//! Losses, their acknowledgement and the corruptions seen (`format.md` A.14, Q-7030).

use std::collections::{BTreeMap, BTreeSet};

use kvik_log::manifest::{LossCause, LostRange, RecordPosition};

use super::Catalogue;
use crate::corruption::Corruption;
use crate::desc::{FileRef, kind};
use crate::quarantine::Reason;
use crate::record::{
    AckedLoss, Acknowledgement, OUTCOME_FROM_COPY, OUTCOME_OPERATOR, OUTCOME_READS_CLEAN,
    OUTCOME_REBUILT_IN_PLACE, OUTCOME_RESEND_ENDED, OUTCOME_RESTORED,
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
    /// Every log-scoped record as attention reads it, in order.
    pub log_named: Vec<LogRecord>,
    /// Every log-scoped record as `(epoch, first, last)`, in order.
    log_records: Vec<(u64, RecordPosition, RecordPosition)>,
    latest: LostRange,
}

/// One log-scoped lost-range record, for the corruption it names (`spec.md` §8 Attention).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogRecord {
    /// Its identity epoch, comparable with a finding's.
    pub identity_epoch: u64,
    /// When it was written.
    pub written_at: i64,
    /// Its first position.
    pub first: RecordPosition,
    /// Its cause.
    pub cause: LossCause,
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

    /// The first and last position of each log-scoped record, in order.
    pub(super) fn log_records(&self) -> impl Iterator<Item = (RecordPosition, RecordPosition)> {
        self.log_records.iter().map(|(_, a, b)| (*a, *b))
    }

    /// [`Loss::log_records`] less those one of `restored`, this identity's closings in force, covers: a record above a
    /// closing it meets leaves it not in force.
    pub(super) fn log_records_open(
        &self,
        restored: Vec<Closing>,
    ) -> impl Iterator<Item = (RecordPosition, RecordPosition)> {
        self.log_records
            .iter()
            .filter(move |(_, a, b)| !restored.iter().any(|c| c.covers(*a, *b)))
            .map(|(_, a, b)| (*a, *b))
    }

    /// The latest record that names it, either part.
    pub fn latest(&self) -> &LostRange {
        &self.latest
    }
}

impl Catalogue {
    pub(super) fn record_loss(
        &mut self,
        epoch: u64,
        identity: u64,
        written_at: i64,
        l: &LostRange,
    ) {
        self.carried_losses.remove(&l.identity);
        let back: BTreeSet<FileRef> = self
            .losses
            .get(&l.identity)
            .into_iter()
            .flat_map(|x| x.files.iter().filter(|f| self.is_back(f)))
            .map(|f| f.file)
            .collect();
        let loss = self.losses.entry(l.identity).or_insert_with(|| Loss {
            log: None,
            files: Vec::new(),
            epochs: Vec::new(),
            log_epoch: None,
            log_spans: Vec::new(),
            log_acknowledged: false,
            acknowledged: false,
            written_at,
            log_named: Vec::new(),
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
                    Some(f) => {
                        // Lost again after it was listed again: the new finding is the one to see (Q-7030).
                        if back.contains(&file) {
                            f.finding = finding;
                        }
                        f.latest_epoch = epoch;
                    }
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
                loss.log_named.push(LogRecord {
                    identity_epoch: identity,
                    written_at,
                    first: l.first,
                    cause: l.cause,
                });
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
                    if a.outcome == Some(OUTCOME_FROM_COPY) {
                        self.prove_listing(*file);
                    }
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

    pub(super) fn record_finding(&mut self, file: FileRef, epoch: u64, reason: Reason) {
        self.findings.entry(file).or_default().insert(epoch);
        self.finding_reasons.insert(epoch, reason);
        self.refresh_quarantined(file);
    }

    pub(super) fn refresh_quarantined(&mut self, file: FileRef) {
        if self.is_withdrawn(file) {
            self.quarantined.remove(&file);
            return;
        }
        let latest = self.findings.get(&file).and_then(|v| {
            v.iter()
                .rev()
                .find(|e| {
                    !self
                        .cleared
                        .contains(&Corruption::File { file, epoch: **e })
                        && !self.settled(file, **e)
                })
                .copied()
        });
        match latest {
            Some(e) => self.quarantined.insert(file, e),
            None => self.quarantined.remove(&file),
        };
    }

    /// Every loss's state: an entry closes by position whatever identity it names, and a later record can void an
    /// outcome 1. The live and engine unions are built once, so one refresh is O((A + L) log A + V·R) for V outcome-1
    /// entries and R lost-range records.
    pub(super) fn refresh_acks(&mut self) {
        if self.defer_acks {
            return;
        }
        let mut live = Vec::new();
        let mut engine = Vec::new();
        let mut own = BTreeSet::new();
        for (id, v) in &self.acks {
            for c in v.iter().filter(|c| !self.closing_void(c)) {
                own.insert(*id);
                live.push((c.first, c.last));
                if c.by_engine() {
                    engine.push(*c);
                }
            }
        }
        let live = union(live);
        let engine_union = union(engine.iter().map(|c| (c.first, c.last)).collect());
        let states: Vec<_> = self
            .losses
            .iter()
            .map(|(id, l)| {
                // The log-scoped part closes by range: inside the union of the entries of every identity, since
                // ranges that meet are one loss (Q-1108), with an entry of its own (corruption-ack B1) unless
                // closing records alone cover it, as they name one identity; outcome 1 only while no later record
                // meets it (Q-11591).
                let log = l.log.as_ref().is_none_or(|r| {
                    inside(&live, r.first, r.last)
                        && (own.contains(id) || inside(&engine_union, r.first, r.last))
                });
                // A file's part closes by an engine entry written after it, under any identity (Q-1102).
                let files = l.files.iter().all(|f| {
                    self.seen.contains(&f.finding)
                        || engine.iter().any(|c| {
                            c.epoch > f.latest_epoch && c.covers(f.record.first, f.record.last)
                        })
                });
                (*id, log, files)
            })
            .collect();
        for (id, log, files) in states {
            if let Some(l) = self.losses.get_mut(&id) {
                l.log_acknowledged = log;
                l.acknowledged = log && files;
            }
        }
    }

    /// The closings of outcome 1 under `identity` that close what they name.
    pub(super) fn restored_under(&self, identity: RecordPosition) -> Vec<Closing> {
        self.acks
            .get(&identity)
            .into_iter()
            .flatten()
            .filter(|c| c.outcome == OUTCOME_RESTORED && !self.closing_void(c))
            .copied()
            .collect()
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

    /// Whether `f` has an uncleared finding whose record says the hot file itself is damaged (reason 1): the other
    /// reasons say a copy elsewhere is, and the hot file is whole (Q-10500).
    pub fn damaged_on_hot(&self, f: FileRef) -> bool {
        self.hot_finding(f).is_some()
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

    /// The identities of losses that a restore carried from its source and no record since names.
    pub fn carried_losses(&self) -> impl Iterator<Item = RecordPosition> + '_ {
        self.carried_losses.iter().copied()
    }

    /// The corruptions an acknowledgement names seen.
    pub fn seen(&self) -> &BTreeSet<Corruption> {
        &self.seen
    }

    /// Whether an acknowledgement of outcome 4 or 5 cleared `c` (`format.md` A.14).
    pub fn cleared(&self, c: &Corruption) -> bool {
        self.cleared.contains(c)
    }

    /// Every file a file-scoped lost-range record names and no later record lists again (Q-12876), each once.
    pub fn lost_files(&self) -> impl Iterator<Item = &LostFile> {
        let mut once = BTreeSet::new();
        self.losses
            .values()
            .flat_map(|l| self.still_lost(l))
            .filter(move |f| once.insert(f.file))
    }

    /// The epoch of the earliest record naming the lost file `f`, under any identity.
    pub fn lost_file_epoch(&self, f: FileRef) -> Option<u64> {
        self.losses
            .values()
            .flat_map(|l| self.still_lost(l))
            .filter(|l| l.file == f)
            .map(|l| l.epoch)
            .min()
    }

    /// Whether `f` is one of [`Catalogue::lost_files`].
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
/// Sorted, disjoint ranges covering what `ranges` covers; ranges that abut join.
pub(super) fn union(
    mut ranges: Vec<(RecordPosition, RecordPosition)>,
) -> Vec<(RecordPosition, RecordPosition)> {
    ranges.sort();
    let mut out: Vec<(RecordPosition, RecordPosition)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        if let Some(top) = out.last_mut() {
            let next = (top.1.0, top.1.1.saturating_add(1));
            if a <= next {
                top.1 = top.1.max(b);
                continue;
            }
        }
        out.push((a, b));
    }
    out
}

/// Whether one range of a [`union`] holds `first..=last`.
pub(super) fn inside(
    union: &[(RecordPosition, RecordPosition)],
    first: RecordPosition,
    last: RecordPosition,
) -> bool {
    let i = union.partition_point(|r| r.0 <= first);
    i > 0 && union[i - 1].1 >= last
}
