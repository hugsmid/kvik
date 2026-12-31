//! What the upload driver sends and in what order, and the records its cursor takes in (Q-280, Q-282).

use std::collections::BTreeSet;

use kvik_files::bucket_loss::{held_elsewhere, lost_with};
use kvik_files::catalogue::{Catalogue, FileEntry, Tier};
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_files::quarantine::{Quarantine, Reason};
use kvik_files::record::{Body, Record};
use kvik_files::release::live_meeting;
use kvik_files::restore::PartRecord;
use kvik_files::tier::CopyVerified;

use super::behind::Behind;
use super::driver::Cursor;
use crate::uploaded::{UploadedRecord, opens_manifest};

/// The files a record names that must be copied before it goes up (Q-282).
fn names(r: &Record) -> Vec<FileRef> {
    match &r.body {
        Body::Publish(p) => p.published.iter().map(FileDescription::file_ref).collect(),
        Body::Sealed(s) => s.iter().map(FileDescription::file_ref).collect(),
        _ => Vec::new(),
    }
}

pub(super) fn copied(e: &FileEntry) -> bool {
    e.verified.contains(&Tier::Deep)
}

/// The kinds with a local path, so an upload (backup-81d 3.1, 3.6; `format.md` A.12; Q-285).
const UPLOADED_KINDS: &[u8] = &[kind::LOG_SEGMENT, kind::COMPACTED];

fn uploaded(f: FileRef) -> bool {
    UPLOADED_KINDS.contains(&f.kind)
}

/// Whether no `put` can land for the file: its key holds other content, which nothing overwrites (Q-12777). A file
/// rebuilt in place since has a new key and no copy record under it yet.
fn barred(e: &FileEntry, snap: &Catalogue) -> bool {
    let of_key = e.deep.is_some() || e.restatement == 0;
    let found = snap.bucket_finding(e.description.file_ref());
    of_key && found.is_some_and(|(_, r)| r == Reason::DamagedInDeep)
}

/// Whether the file can never be copied: barred, or judged lost in the bucket with no local file to send again
/// (Q-12778), or given up. A record that waited for it would end the backup of every later one, and its own upload
/// would fail every step.
fn uncopyable(
    e: &FileEntry,
    snap: &Catalogue,
    behind: &Behind,
    on_disk: &impl Fn(&FileDescription) -> bool,
) -> bool {
    let d = &e.description;
    barred(e, snap)
        || (snap.bucket_finding(d.file_ref()).is_some() && !on_disk(d))
        || given_up(e, snap, behind, on_disk)
}

/// Whether the file is a log segment recorded damaged, or absent, here whose facts are safe without it.
pub(super) fn given_up(
    e: &FileEntry,
    snap: &Catalogue,
    behind: &Behind,
    on_disk: &impl Fn(&FileDescription) -> bool,
) -> bool {
    let d = &e.description;
    d.kind == kind::LOG_SEGMENT
        && !copied(e)
        && behind.unsound(e, snap, || on_disk(d))
        && held_elsewhere(snap, d.file_ref())
}

/// Whether every live file `r` names that has a local path is verified in deep, or can never be.
pub(super) fn ready(
    r: &Record,
    snap: &Catalogue,
    behind: &Behind,
    on_disk: impl Fn(&FileDescription) -> bool,
) -> bool {
    names(r).into_iter().filter(|f| uploaded(*f)).all(|f| {
        snap.file(f)
            .is_none_or(|e| !e.is_live() || copied(e) || uncopyable(e, snap, behind, &on_disk))
    })
}

/// The upload queue: live files with a local path not verified in deep; log segments first, as the only copy of new
/// facts and what a restore reads, then by ascending position (Q-280). A file that can never be copied is
/// left out.
pub(super) fn queue<'a>(
    snap: &'a Catalogue,
    behind: &Behind,
    on_disk: impl Fn(&FileDescription) -> bool,
) -> Vec<&'a FileEntry> {
    let mut q: Vec<&FileEntry> = snap
        .live()
        .filter(|e| uploaded(e.description.file_ref()) && !copied(e))
        .filter(|e| !uncopyable(e, snap, behind, &on_disk))
        .collect();
    q.sort_by_key(|e| {
        let d = &e.description;
        (
            d.kind != kind::LOG_SEGMENT,
            d.range.map(|r| r.0),
            d.file_ref(),
        )
    });
    q
}

/// A fresh copy-verified record: one written since the last rebuild record, so it carries no field 100.
pub(super) fn fresh_copy(r: &Record) -> Option<FileRef> {
    fresh_deep_copy(r).map(|c| c.file.file_ref())
}

pub(super) fn fresh_deep_copy(r: &Record) -> Option<CopyVerified> {
    match CopyVerified::from_body(&r.body) {
        Some(Ok(c)) if r.old_epoch.is_none() && c.tier == Tier::Deep => Some(c),
        _ => None,
    }
}

/// The file a fresh quarantine record says is lost or damaged in the bucket.
fn fresh_bucket_finding(r: &Record) -> Option<FileRef> {
    match Quarantine::from_body(&r.body) {
        Some(Ok(q))
            if r.old_epoch.is_none()
                && matches!(q.reason, Reason::DamagedInDeep | Reason::LostInBucket) =>
        {
            Some(q.file.file_ref())
        }
        _ => None,
    }
}

/// The files a fresh (uncarried) restore record, or this part of one, lists.
fn fresh_restore(r: &Record) -> Vec<FileRef> {
    match PartRecord::from_body(&r.body) {
        Some(Ok(p)) if r.old_epoch.is_none() => p
            .record
            .files
            .iter()
            .map(|f| f.description.file_ref())
            .collect(),
        _ => Vec::new(),
    }
}

/// Takes the synced records of `records` into the cursor. Returns the files whose copy they judge lost or damaged
/// with no later copy record, so that no memory of having seen the object outlives it.
pub(super) fn take(c: &mut Cursor, records: Vec<Record>, snap: &Catalogue) -> BTreeSet<FileRef> {
    let mut judged = BTreeSet::new();
    for r in records {
        if r.epoch <= c.scanned || r.epoch > snap.last_epoch() {
            continue;
        }
        // With the field-100 test in `fresh_copy`: while the bucket lists no record epoch above the local manifest's,
        // a carried copy cannot reach `backed_up_through`, since a file's publishing record goes up only once it is
        // verified and its fresh `0x27`, appended first, replaces the entry (Q-280). These guards matter when it
        // does, a reused epoch or a directory put back from an older copy, where they keep the figure behind the
        // files not yet verified again.
        if matches!(r.body, Body::Rebuild(_)) {
            c.copied_at.clear();
        }
        if let Some(f) = fresh_copy(&r) {
            c.copied_at.insert(f, r.epoch);
            judged.remove(&f);
        }
        if let Some(f) = fresh_bucket_finding(&r) {
            c.copied_at.remove(&f);
            judged.insert(f);
        }
        // Q-342: a restore fetched each file it lists and checked both hashes (S11), so its fresh record counts
        // as their copy-verified record where the snapshot shows the copy verified.
        for f in fresh_restore(&r) {
            if snap.file(f).is_some_and(copied) {
                c.copied_at.insert(f, r.epoch);
            }
        }
        // The predecessor in the manifest read, which is deterministic, so a repeated `put` sends the same bytes
        // whatever the listing showed (Q-610).
        let previous = if opens_manifest(&r) { 0 } else { c.scanned };
        c.scanned = r.epoch;
        if r.epoch > c.uploaded {
            c.pending.push_back(UploadedRecord {
                previous,
                record: r,
            });
        }
    }
    judged
}

/// Whether the bucket lists the file and a verified copy of it.
fn sent(c: &Cursor, e: &FileEntry) -> bool {
    let copy = c.copied_at.get(&e.description.file_ref());
    listed(c, e) && copy.is_some_and(|x| *x <= c.uploaded)
}

fn listed(c: &Cursor, e: &FileEntry) -> bool {
    e.published.is_none_or(|p| p <= c.uploaded)
}

/// Whether the segment never goes up, being released with its object judged lost or damaged, or `given_up`, and its
/// positions are in the bucket all the same: in compacted files that are each sent, or named by losses that are. Every
/// file that meets it counts, as files of one run hold different series (Q-12783, Q-13558).
fn held_in_bucket(c: &Cursor, e: &FileEntry, snap: &Catalogue, given_up: bool) -> bool {
    let f = e.description.file_ref();
    let judged = snap.released().contains_key(&f) && snap.bucket_finding(f).is_some();
    let never = judged || given_up;
    let Some(range) = e.description.range.filter(|_| never && listed(c, e)) else {
        return false;
    };
    if given_up && lost_with(snap, f, |_| false).is_empty() {
        return snap
            .losses()
            .filter(|l| {
                let log = l.log.as_ref();
                log.is_some_and(|r| r.first <= range.1 && range.0 <= r.last)
            })
            .all(|l| l.epochs.iter().all(|x| *x <= c.uploaded));
    }
    let mut holders = BTreeSet::new();
    for h in live_meeting(snap, range).filter(|h| h.description.kind == kind::COMPACTED) {
        let r = h.description.file_ref();
        if !copied(h) || snap.is_lost_file(r) || !sent(c, h) {
            return false;
        }
        holders.insert(r);
    }
    !holders.is_empty() && lost_with(snap, f, |h| holders.contains(&h)).is_empty()
}

/// The last position of the longest run of live log segments, from the first, whose sealed-segment and
/// copy-verified records are both uploaded, or whose positions the bucket holds otherwise.
pub(super) fn backed_up_through(
    c: &Cursor,
    snap: &Catalogue,
    given_up: impl Fn(&FileEntry) -> bool,
) -> Option<(u32, u64)> {
    let mut segs: Vec<&FileEntry> = snap
        .live()
        .filter(|e| e.description.kind == kind::LOG_SEGMENT)
        .collect();
    segs.sort_by_key(|e| (e.description.range.map(|r| r.0), e.description.file_ref()));
    let mut through = None;
    for e in segs {
        if !sent(c, e) && !held_in_bucket(c, e, snap, given_up(e)) {
            break;
        }
        if let Some((_, last)) = e.description.range {
            through = Some(last);
        }
    }
    through
}

#[cfg(test)]
mod take_tests;
