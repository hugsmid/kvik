//! The retirement check (chunk track design 7.1 C4c1, G-5): the only maker of a [`Removal`]. Pure, like
//! [`crate::release::release_check`], so the executor runs it again in the step that removes.

use std::collections::{BTreeMap, BTreeSet};

use crate::catalogue::Catalogue;
use crate::desc::{FileRef, kind};
use crate::release::{Backup, Clocks, Evidence, Rules};

/// Licence to remove one retired compacted file, valid only in the step that made it.
#[derive(Debug, PartialEq, Eq)]
pub struct Removal {
    file: FileRef,
}

impl Removal {
    /// The file to remove.
    pub fn file(&self) -> FileRef {
        self.file
    }
}

/// Why a retired file stays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kept {
    /// Not a retired compacted file of the catalogue.
    NotRetired,
    /// The writer started, or the retiring record was written, less than the grace period ago.
    Grace,
    /// The retiring record or a holder's publish is not yet irreversible (spec §7; Q-4510).
    NotIrreversible,
    /// A live lease names an epoch older than the record that retired it.
    Lease,
    /// No live file holds its positions.
    NoHolder,
    /// A holder is marked damaged in this process run.
    Damaged(FileRef),
    /// A holder lacks a matching device read-back, with the cache dropped, started late enough.
    NoDeviceReadBack(FileRef),
    /// Its positions have left the local log and `log.release_after` has not passed since the latest holder's
    /// publish, or is `never`.
    Hold,
    /// Its positions have left the local log and the engine clock is not synchronised.
    Unsynchronised,
    /// The store has a backup and none is attached in this run (backup design 3.3, Q-10246).
    BackupDetached,
    /// The store's upload is stalled.
    UploadStalled,
    /// A live holder has no fresh deep copy at or below [`Backup::uploaded_through`] (spec §7: inputs are kept until
    /// the file is verified in another tier).
    HolderNotCopied(FileRef),
}

/// The state around a retired file that the catalogue does not hold.
#[derive(Clone, Debug)]
pub struct Facts<'a> {
    /// Log segments present locally; one a residence record names is not in the local log, present or not.
    pub local: &'a BTreeSet<FileRef>,
    /// The `written_at` of each record epoch that published a holder or retired the file.
    pub written_at: &'a BTreeMap<u64, i64>,
    /// Compacted files marked damaged in this process run or quarantined (Q-7086).
    pub damaged: &'a crate::damage::Damaged,
    /// No live lease names an epoch older than the record that retired the file.
    pub leases_clear: bool,
    /// The appender allows acting on the retiring record and each holder's publish (`Appender::irreversible`).
    pub irreversible: bool,
    /// `Some` when the store has or had a backup, as [`crate::release::Facts::backup`].
    pub backup: Option<Backup>,
}

/// The live files that now hold `file`'s positions: its successors, and theirs where a successor is retired too.
pub fn holders(c: &Catalogue, file: FileRef) -> Vec<FileRef> {
    let mut out = BTreeSet::new();
    let mut todo = vec![file];
    let mut seen = BTreeSet::new();
    while let Some(f) = todo.pop() {
        if !seen.insert(f) {
            continue;
        }
        for e in c.files().filter(|e| e.description.inputs.contains(&f)) {
            let r = e.description.file_ref();
            if e.retired.is_none() && e.published.is_some() {
                out.insert(r);
            } else {
                todo.push(r);
            }
        }
    }
    out.into_iter().collect()
}

/// The log segments under `file`, through its compacted inputs; `None` when an input is unknown to the catalogue or
/// none is found, which counts as not in the local log.
fn segments(c: &Catalogue, file: FileRef) -> Option<BTreeSet<FileRef>> {
    let mut out = BTreeSet::new();
    let mut todo = vec![file];
    while let Some(f) = todo.pop() {
        let e = c.file(f)?;
        for i in &e.description.inputs {
            if i.kind == kind::LOG_SEGMENT {
                out.insert(*i);
            } else {
                todo.push(*i);
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Whether the grace period has passed since the retiring record (spec §7, Q-7212); its time unknown holds.
fn past_grace(retired: Option<u64>, f: &Facts<'_>, clocks: Clocks, rules: Rules) -> bool {
    let grace = i64::try_from(rules.grace.as_nanos()).unwrap_or(i64::MAX);
    retired
        .and_then(|r| f.written_at.get(&r))
        .is_some_and(|w| clocks.now >= w.saturating_add(grace))
}

/// Q-3615: every position `file` holds has left the local log (each segment under it is absent from `local` or
/// named by a residence record); a file whose segments cannot be found counts as having left.
pub fn left_local_log(c: &Catalogue, file: FileRef, local: &BTreeSet<FileRef>) -> bool {
    segments(c, file).is_none_or(|v| {
        v.iter()
            .all(|s| !local.contains(s) || c.released().contains_key(s))
    })
}

/// G-5: `file` may be removed once the grace period has passed, no lease is older than its retiring record, and
/// each holder has a device read-back (cache dropped, after its publish; the publish check is the first read-back)
/// and is not damaged. When any of its positions has left the local log, each read-back must also start at least
/// `log.release_after` after the latest holder's publish.
pub fn retire_check(
    c: &Catalogue,
    file: FileRef,
    f: &Facts<'_>,
    e: &Evidence,
    clocks: Clocks,
    rules: Rules,
) -> Result<Removal, Kept> {
    let entry = c.file(file).ok_or(Kept::NotRetired)?;
    if entry.description.kind != kind::COMPACTED || entry.retired.is_none() {
        return Err(Kept::NotRetired);
    }
    // Q-11451: the whole-store rows first, as in the release check.
    if let Some(b) = f.backup {
        if !b.attached {
            return Err(Kept::BackupDetached);
        }
        if b.stalled {
            return Err(Kept::UploadStalled);
        }
    }
    if clocks.since_start < rules.grace || !past_grace(entry.retired, f, clocks, rules) {
        return Err(Kept::Grace);
    }
    if !f.irreversible {
        return Err(Kept::NotIrreversible);
    }
    if !f.leases_clear {
        return Err(Kept::Lease);
    }
    let holders = holders(c, file);
    if holders.is_empty() {
        return Err(Kept::NoHolder);
    }
    if let Some(h) = holders.iter().find(|h| f.damaged.contains(h)) {
        return Err(Kept::Damaged(*h));
    }
    if let Some(b) = f.backup {
        let copied = |h: &&FileRef| {
            c.file(**h)
                .and_then(|e| e.deep_verified_at)
                .is_some_and(|e| e <= b.uploaded_through)
        };
        if let Some(h) = holders.iter().find(|h| !copied(h)) {
            return Err(Kept::HolderNotCopied(*h));
        }
    }
    let published = |h: &FileRef| {
        c.file(*h)
            .and_then(|e| e.published)
            .and_then(|p| f.written_at.get(&p).copied())
    };
    let in_log = segments(c, file).is_some_and(|v| {
        v.iter()
            .all(|s| f.local.contains(s) && !c.released().contains_key(s))
    });
    let after = if in_log {
        None
    } else {
        if !clocks.synchronised {
            return Err(Kept::Unsynchronised);
        }
        let latest = holders
            .iter()
            .map(published)
            .collect::<Option<Vec<_>>>()
            .and_then(|v| v.into_iter().max());
        let (Some(ra), Some(latest)) = (rules.release_after, latest) else {
            return Err(Kept::Hold);
        };
        let ra = i64::try_from(ra.as_nanos()).unwrap_or(i64::MAX);
        let end = latest.saturating_add(ra);
        if clocks.now < end {
            return Err(Kept::Hold);
        }
        Some(end)
    };
    for h in &holders {
        let hash = c.file(*h).map(|e| e.description.hash).unwrap_or_default();
        let floor = after.or_else(|| published(h)).unwrap_or(i64::MAX);
        let fresh = e.device.get(&(*h, hash)).is_some_and(|r| {
            r.matched && r.cache_dropped && r.started_at >= floor && r.started_at <= clocks.now
        });
        if !fresh {
            return Err(Kept::NoDeviceReadBack(*h));
        }
    }
    Ok(Removal { file })
}
