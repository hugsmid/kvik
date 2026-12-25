//! What a restore installs, from the records it read (`spec.md` §8 Restore step 1). Pure, and differential against
//! the model's `restore_from`. The restored log ends before the first listed log segment with no copy-verified record:
//! routine, not an error. One the source gave up, as its facts are recorded lost or in compacted files, is named lost
//! and passed over where a copied segment follows it (Q-13889).

use std::collections::{BTreeMap, BTreeSet};

use kvik_files::bucket_loss::{held_elsewhere, lost_with};
use kvik_files::catalogue::{Catalogue, FileEntry, Loss, Tier};
use kvik_files::corruption::Corruption;
use kvik_files::desc::{FileRef, kind};
use kvik_files::record::{AckedLoss, Body, OUTCOME_RESTORED, Record};
use kvik_files::restore::{RestoreRecord, RestoredFile};
use kvik_files::tier::DeepCopy;
use kvik_log::manifest::{LossCause, LostRange, RecordPosition};
use kvik_log::mark::ResetStamp;

use crate::uploaded::{UploadedRecord, opens_manifest};

/// What a plan is for.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlanMode {
    /// A restore that claims a generation.
    Full,
    /// A drill: claims nothing, uploads nothing.
    Drill,
}

/// What a plan is made from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanInput<'a> {
    /// The generation claimed by the executor; a drill passes the highest claimed + 1.
    pub generation: u32,
    /// The reset stamp's nonce.
    pub nonce: u64,
    /// The generation of the records read.
    pub source_generation: u32,
    /// The fold of the records read (Q-108 applied by the reader).
    pub source: &'a Catalogue,
    /// Full or drill.
    pub mode: PlanMode,
    /// Positions a recovery entry names as `after`; empty for a log with no gap.
    pub recovery_after: &'a [RecordPosition],
    /// Rule W (self-repair A2.11): the object `stat` reported under the key of a live log segment whose restatement
    /// is 1 or more and which has no copy record; the planner takes it as that segment's copy.
    pub reported: &'a BTreeMap<FileRef, DeepCopy>,
}

/// The restore record to write and the files to fetch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestorePlan {
    /// The record.
    pub record: RestoreRecord,
    /// The files to fetch, ascending by position.
    pub fetch: Vec<RestoredFile>,
}

/// Why no plan can be made.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PlanError {
    /// No records were read.
    #[error("no manifest records")]
    NoRecords,
    /// No generation is left to claim.
    #[error("no generation is left")]
    GenerationsExhausted,
    /// A file at or below a carried end has no copy.
    #[error("file {file:?} has no verified copy")]
    NotCopied {
        /// The file.
        file: FileRef,
    },
    /// No file holds a position at or below the end.
    #[error("no file holds {at:?}")]
    MissingBelowEnd {
        /// The position.
        at: RecordPosition,
    },
    /// The records contradict each other.
    #[error("invalid source: {0}")]
    Invalid(&'static str),
}

/// The signature of the planner, so that a restore driver takes a hand-written one until 8.3a's lands.
pub type PlanFn = fn(&PlanInput<'_>) -> Result<RestorePlan, PlanError>;

/// The plan for `input` (`spec.md` §8 Restore step 1, Generations).
///
/// The restored log is scanned in the source generation only, from sequence 1, over the copied log segments' ranges:
/// a gap that a recorded loss covers, or that a recovery entry named in `recovery_after` follows directly, does not
/// end it (Q-290). Positions of earlier generations at or below a carried end must be held by copied segments or
/// recorded losses. Every live file with a recorded copy in deep is listed, set-aside ones included; no other file is.
pub fn plan(input: &PlanInput<'_>) -> Result<RestorePlan, PlanError> {
    let src = input.source;
    let s = input.source_generation;
    if src.last_epoch() == 0 {
        return Err(PlanError::NoRecords);
    }
    if s == u32::MAX {
        return Err(PlanError::GenerationsExhausted);
    }
    if input.generation <= s {
        return Err(PlanError::Invalid(
            "the generation is not above the source generation",
        ));
    }
    if src.generation() != s {
        return Err(PlanError::Invalid(
            "the records read are of another generation",
        ));
    }
    if input.nonce == 0 {
        return Err(PlanError::Invalid("a reset stamp's nonce is never zero"));
    }
    let read = src.restores().last();
    match read {
        None if s > 0 => {
            return Err(PlanError::Invalid(
                "a generation above 0 without its restore record",
            ));
        }
        Some(r) if r.generation != s => {
            return Err(PlanError::Invalid(
                "the restore record read is of another generation",
            ));
        }
        _ => {}
    }
    let carried_ends = read
        .map(|r| r.set_aside().ends().to_vec())
        .unwrap_or_default();
    let segments: Vec<&FileEntry> = src
        .live()
        .filter(|e| e.description.kind == kind::LOG_SEGMENT)
        .collect();
    let given_up = segments
        .iter()
        .filter(|e| backed_up(e, input.reported).is_none() && !rule_w(e))
        .map(|e| e.description.file_ref())
        .filter(|f| held_elsewhere(src, *f))
        .collect();
    let scope = Scope {
        segments: &segments,
        given_up,
        losses: src
            .losses()
            .filter_map(|l| carried_extent(src, l))
            .collect(),
        after: input.recovery_after,
        reported: input.reported,
    };
    for k in settled_generations(&carried_ends) {
        let bound = carried_ends
            .iter()
            .filter(|e| e.generation > k)
            .map(|e| e.end)
            .min()
            .filter(|b| b.0 == k);
        let Some((_, to)) = bound else { continue };
        let missing = scope.scan(k, Some(to))?.1;
        if let Some(at) = missing.filter(|q| *q <= to) {
            return Err(match scope.uncopied_holding((k, at)) {
                Some(file) => PlanError::NotCopied { file },
                None => PlanError::MissingBelowEnd { at: (k, at) },
            });
        }
    }
    let restored_end = match scope.scan(s, None)?.0 {
        Some(q) => (s, q),
        None => read.map_or((0, 0), |r| r.restored_end),
    };
    // Log segments only: a restore reads the log and compacts again (backup-81d 3.6; Q-10248).
    let mut files: Vec<RestoredFile> = src
        .live()
        .filter(|e| e.description.kind == kind::LOG_SEGMENT)
        .filter(|e| !src.is_lost_file(e.description.file_ref()))
        .filter_map(|e| {
            Some(RestoredFile {
                description: e.description.clone(),
                tier: e.tier,
                copy: backed_up(e, input.reported)?.clone(),
            })
        })
        .collect();
    files.sort_by_key(|f| {
        let d = &f.description;
        (d.kind, d.generation, d.file_id)
    });
    // A void outcome-1 entry is not carried: the restore reads every carried entry as an operator's (Q-11740).
    let mut acknowledgements: Vec<AckedLoss> = src
        .closings()
        .filter(|(_, c)| !src.closing_void(c))
        // The loss it closed is not carried, and the entry alone would close a later loss of that identity.
        .filter(|(id, c)| {
            c.outcome != OUTCOME_RESTORED
                || src
                    .loss(*id)
                    .is_none_or(|l| l.files.is_empty() || carried_extent(src, l).is_some())
        })
        .map(|(identity, c)| AckedLoss {
            identity,
            first: c.first,
            last: c.last,
        })
        .collect();
    acknowledgements.sort();
    acknowledgements.dedup();
    // Every identity's file-scoped losses, not one per file: two losses can name the same file (Q-8962). A file listed
    // again since is no loss: its rows would be withheld from the restored store (Q-12878).
    let mut file_losses: Vec<LostRange> = src
        .losses()
        .flat_map(|l| src.still_lost(l))
        .map(|f| f.record.clone())
        .collect();
    file_losses.sort_by_key(|l| (l.identity, l.file_id));
    let mut file_loss_acks: Vec<(RecordPosition, u64)> = src
        .losses()
        .flat_map(|l| src.still_lost(l))
        .filter(|f| src.seen().contains(&f.finding))
        .map(|f| (f.record.identity, f.record.file_id))
        .collect();
    file_loss_acks.sort();
    let log_loss_acks = src
        .losses()
        .filter(|l| l.log.is_some() && src.seen().contains(&Corruption::Loss(l.identity())))
        .map(Loss::identity)
        .collect();
    let stamp = ResetStamp {
        sequence: 1,
        nonce: input.nonce,
    };
    let mut losses: Vec<LostRange> = src.losses().filter_map(|l| l.log.clone()).collect();
    for e in scope.passed(restored_end, &carried_ends) {
        for run in lost_with(src, e.description.file_ref(), |_| false) {
            losses.extend(loss_of_run(&losses, e, run, stamp));
        }
    }
    losses.sort_by_key(|l| l.identity);
    let record = RestoreRecord {
        generation: input.generation,
        stamp,
        source_generation: s,
        restored_end,
        carried_ends,
        losses,
        acknowledgements,
        entry_losses: read.map(|r| r.entry_losses.clone()).unwrap_or_default(),
        files,
        file_losses,
        file_loss_acks,
        log_loss_acks,
        drill: input.mode == PlanMode::Drill,
    };
    record.check().map_err(PlanError::Invalid)?;
    let fetch = fetch_set(&record);
    Ok(RestorePlan { record, fetch })
}

/// The range of `l` a restore record carries: its log-scoped part and its files still lost.
fn carried_extent(c: &Catalogue, l: &Loss) -> Option<(RecordPosition, RecordPosition)> {
    l.log
        .iter()
        .chain(c.still_lost(l).map(|f| &f.record))
        .map(|r| (r.first, r.last))
        .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
}

/// The files a restore record fetches, in fetch order: the one list the planner, a resume and the restored
/// directory's check use (I-5).
pub fn fetch_set(record: &RestoreRecord) -> Vec<RestoredFile> {
    let mut fetch: Vec<RestoredFile> = record
        .files
        .iter()
        // Passes every file of a plan of log segments only (Q-11440); the restore driver refuses other kinds.
        .filter(|f| f.description.kind == kind::LOG_SEGMENT || f.tier != Tier::Deep)
        .cloned()
        .collect();
    fetch.sort_by_key(|f| {
        let d = &f.description;
        (d.range.map_or((d.generation, 0), |r| r.0), d.file_ref())
    });
    fetch
}

/// The generations whose positions a carried end settles: those its end lies in (`spec.md` §8 Restore step 1).
fn settled_generations(ends: &[kvik_log::setaside::RestoredEnd]) -> BTreeSet<u32> {
    ends.iter().map(|e| e.end.0).collect()
}

/// The loss of `run`, positions of the segment `e` that no recorded loss names, as the restore records a listed file
/// the bucket has lost; `None` when one of `losses` holds it, closed as restored. An identity names one loss.
fn loss_of_run(
    losses: &[LostRange],
    e: &FileEntry,
    (first, last): (RecordPosition, RecordPosition),
    stamp: ResetStamp,
) -> Option<LostRange> {
    if losses.iter().any(|l| l.first <= first && last <= l.last) {
        return None;
    }
    let sequence =
        (first.1..=last.1).find(|q| losses.iter().all(|l| l.identity != (first.0, *q)))?;
    Some(LostRange {
        positions: None,
        identity: (first.0, sequence),
        first,
        last,
        file_id: e.description.file_id,
        offset: 0,
        length: 0,
        cause: LossCause::LostInBucket,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: Some(stamp),
    })
}

struct Scope<'a> {
    segments: &'a [&'a FileEntry],
    /// Segments without a copy whose facts are recorded lost or in compacted files (Q-13889).
    given_up: BTreeSet<FileRef>,
    losses: Vec<(RecordPosition, RecordPosition)>,
    after: &'a [RecordPosition],
    reported: &'a BTreeMap<FileRef, DeepCopy>,
}

impl Scope<'_> {
    /// Scans generation `g` from sequence 1 (to `to`, if given): the last sequence held before the first gap that no
    /// loss covers and no recovery entry bridges, and that gap's first sequence.
    fn scan(&self, g: u32, to: Option<u64>) -> Result<(Option<u64>, Option<u64>), PlanError> {
        let (mut held, mut uncopied, mut given_up) = (Vec::new(), Vec::new(), Vec::new());
        for e in self.segments.iter() {
            if let Some(r) = clip(e, g)? {
                if backed_up(e, self.reported).is_some() {
                    &mut held
                } else if self.given_up.contains(&e.description.file_ref()) {
                    &mut given_up
                } else {
                    &mut uncopied
                }
                .push(r);
            }
        }
        let held = merged(held);
        let losses = self
            .losses
            .iter()
            .filter_map(|(a, b)| clip_range(*a, *b, g));
        // Below a copied segment one given up is a loss; above the last it is a segment without a copy.
        let mut gap = Gap {
            losses: merged(losses.clone().chain(given_up.iter().copied()).collect()),
            uncopied: merged(uncopied.clone()),
            after: self
                .after
                .iter()
                .filter(|p| p.0 == g)
                .map(|p| p.1)
                .collect(),
        };
        let mut covered = 0u64;
        let mut last_held = None;
        for &(a, b) in &held {
            if a > covered + 1
                && let Some(u) = gap.first_unbridged(covered + 1, a - 1, true)
            {
                return Ok((last_held, Some(u)));
            }
            if b > covered {
                covered = b;
                last_held = Some(b);
            }
            if covered == u64::MAX {
                return Ok((last_held, None));
            }
        }
        gap.losses = merged(losses.collect());
        gap.uncopied = merged(uncopied.into_iter().chain(given_up).collect());
        let tail = to
            .filter(|t| *t > covered)
            .and_then(|t| gap.first_unbridged(covered + 1, t, false));
        Ok((last_held, tail))
    }

    /// The segments given up that the restored log goes on above: below its end, or below the end of a generation
    /// `carried` settles.
    fn passed<'b>(
        &'b self,
        end: RecordPosition,
        carried: &'b [kvik_log::setaside::RestoredEnd],
    ) -> impl Iterator<Item = &'b FileEntry> {
        self.segments.iter().copied().filter(move |e| {
            let given_up = self.given_up.contains(&e.description.file_ref());
            given_up
                && e.description.range.is_some_and(|(_, last)| {
                    let settled = carried
                        .iter()
                        .filter(|c| c.generation > last.0)
                        .all(|c| last <= c.end);
                    last <= end && settled
                })
        })
    }

    fn uncopied_holding(&self, p: RecordPosition) -> Option<FileRef> {
        self.segments
            .iter()
            .find(|e| backed_up(e, self.reported).is_none() && e.description.holds(p))
            .map(|e| e.description.file_ref())
    }
}

/// A file's recorded copy in deep, verified there or not since a rebuild (Q-295): a copy gone since is found at fetch
/// and recorded lost.
fn backed_up<'a>(
    e: &'a FileEntry,
    reported: &'a BTreeMap<FileRef, DeepCopy>,
) -> Option<&'a DeepCopy> {
    e.deep.as_ref().or_else(|| {
        reported
            .get(&e.description.file_ref())
            .filter(|_| rule_w(e))
    })
}

/// A segment rule W asks the bucket about: restated, with no copy record (self-repair A2.11, Q-10990).
pub(crate) fn rule_w(e: &FileEntry) -> bool {
    e.description.kind == kind::LOG_SEGMENT && e.restatement > 0 && e.deep.is_none()
}

/// The sequences of generation `g` a segment holds.
fn clip(e: &FileEntry, g: u32) -> Result<Option<(u64, u64)>, PlanError> {
    let Some((a, b)) = e.description.range else {
        return Ok(None);
    };
    if a.0 != b.0 {
        return Err(PlanError::Invalid(
            "a log segment holding positions of two generations",
        ));
    }
    Ok(clip_range(a, b, g))
}

fn clip_range(a: RecordPosition, b: RecordPosition, g: u32) -> Option<(u64, u64)> {
    if a.0 > g || b.0 < g {
        return None;
    }
    let lo = if a.0 == g { a.1 } else { 0 };
    let hi = if b.0 == g { b.1 } else { u64::MAX };
    Some((lo, hi))
}

/// Sorted, with overlapping and adjacent ranges joined.
fn merged(mut v: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    v.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(v.len());
    for (a, b) in v {
        match out.last_mut() {
            Some(l) if a <= l.1.saturating_add(1) => l.1 = l.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// What may fill a gap between copied segments in one generation.
struct Gap {
    losses: Vec<(u64, u64)>,
    uncopied: Vec<(u64, u64)>,
    after: BTreeSet<u64>,
}

impl Gap {
    /// The first sequence of `lo..=hi` that ends the restored log (`spec.md` §8 Restore step 1): one a listed segment
    /// without a copy holds, or one no loss covers, unless a recovery entry right after `hi` names the sequence before
    /// the uncovered rest as its `after`. `None`: the gap does not end the log.
    fn first_unbridged(&self, lo: u64, hi: u64, entry_follows: bool) -> Option<u64> {
        let first_in = |v: &[(u64, u64)]| {
            let j = v.partition_point(|&(_, b)| b < lo);
            v.get(j).filter(|r| r.0 <= hi).map(|r| r.0.max(lo))
        };
        let i = self.losses.partition_point(|&(_, b)| b < lo);
        let unlost = match self.losses.get(i) {
            Some(&(a, b)) if a <= lo => b.checked_add(1).filter(|u| *u <= hi),
            _ => Some(lo),
        };
        if let Some(w) = first_in(&self.uncopied) {
            return Some(unlost.map_or(w, |u| u.min(w)));
        }
        let u = unlost?;
        let loss_inside = self.losses[i..].iter().any(|&(a, _)| a > u && a <= hi);
        if entry_follows && !loss_inside && self.after.contains(&(u - 1)) {
            return None;
        }
        Some(u)
    }
}

/// The records a restore reads, from one generation's records in epoch order (Q-108): from the last rebuild record
/// whose rebuilt manifest is whole in the list, its closing empty record (one without field 100) included, up to the
/// next rebuild record; with no whole rebuilt manifest, the records before the first rebuild record that opens one.
pub fn records_to_read(records: &[Record]) -> &[Record] {
    let closes = |r: &Record| matches!(r.body, Body::Empty) && r.old_epoch.is_none();
    let mut end = records.len();
    while let Some(i) = records[..end].iter().rposition(opens_manifest) {
        if records[i + 1..end].iter().any(closes) {
            return &records[i..end];
        }
        end = i;
    }
    &records[..end]
}

/// Where listed records stop forming the chain their uploaded forms name (`format.md` A.17 Uploaded forms, Q-611).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChainBreak {
    /// The record at `epoch` names `previous`, which lies between it and the record listed before it: the listing
    /// does not show it, or the bucket no longer holds it.
    Missing {
        /// The record.
        epoch: u64,
        /// The epoch it names.
        previous: u64,
    },
    /// The record at `epoch` names `previous`, which no listing could hide: none where one is listed before it, or
    /// one at or below the record listed before it.
    Forked {
        /// The record.
        epoch: u64,
        /// The epoch it names.
        previous: u64,
    },
    /// The listing shows `epoch` twice or out of order.
    Repeated {
        /// The epoch.
        epoch: u64,
    },
}

/// Checks that each record of one generation's listing, in listed order, names the record listed before it, and the
/// first and each rebuild record that opens a rebuilt manifest name none (Q-611). Epochs may skip (format A.14).
pub fn check_chain(listed: &[UploadedRecord]) -> Result<(), ChainBreak> {
    let mut before: Option<u64> = None;
    for u in listed {
        let (epoch, previous) = (u.record.epoch, u.previous);
        if before.is_some_and(|b| epoch <= b) {
            return Err(ChainBreak::Repeated { epoch });
        }
        let want = match before {
            Some(b) if !opens_manifest(&u.record) => b,
            _ => 0,
        };
        if previous != want {
            return Err(if previous > want && !opens_manifest(&u.record) {
                ChainBreak::Missing { epoch, previous }
            } else {
                ChainBreak::Forked { epoch, previous }
            });
        }
        before = Some(epoch);
    }
    Ok(())
}

/// How many epochs after a record a restore asks for, so that a record hidden behind skipped epochs is still found
/// (format A.14 lets epochs skip; Q-614).
pub const TAIL_PROBES: u64 = 8;

/// The epochs a restore asks for after the last listed record `last` (Q-612, Q-614).
pub fn after_last(last: u64) -> impl Iterator<Item = u64> {
    (1..=TAIL_PROBES).map_while(move |k| last.checked_add(k))
}

/// The epochs a restore asks for where `read` ends before `listed` does: those after the last read and below the
/// next listed, since no later record names the end of the manifest it reads; with nothing read, epoch 1, the
/// generation's first record, unless listed (Q-612, Q-614).
pub fn read_tail(listed: &[Record], read: &[Record]) -> Vec<u64> {
    let Some(end) = read.last().map(|r| r.epoch) else {
        return match listed.first() {
            Some(f) if f.epoch > 1 => vec![1],
            _ => Vec::new(),
        };
    };
    let Some(next) = listed.iter().find(|r| r.epoch > end).map(|r| r.epoch) else {
        return Vec::new();
    };
    after_last(end).take_while(|e| *e < next).collect()
}
