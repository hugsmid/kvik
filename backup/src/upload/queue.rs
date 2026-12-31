//! What the uploads work from (Q-280, Q-282, Q-12793): the driver's own fold of the manifest, with the upload queue, the
//! front record's files and the live log segments kept in order beside it, and the records its cursor takes in. A record
//! changes what it names, so a step costs the same however many files the store holds; only a file left behind, or
//! judged lost or damaged in the bucket, is judged again at every step, as other files and the disk decide it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use kvik_files::bucket_loss::{held_elsewhere, lost_with};
use kvik_files::catalogue::{Catalogue, FileEntry, Tier};
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_files::quarantine::{Quarantine, Reason};
use kvik_files::record::{Body, Record};
use kvik_files::release::live_meeting;
use kvik_files::residence::Residence;
use kvik_files::restore::{PartRecord, record_bytes_with, segment_entry_bytes};
use kvik_files::tier::CopyVerified;
use kvik_files::withdrawn::SegmentWithdrawn;
use kvik_log::manifest::RecordPosition;

use super::behind::Behind;
use super::driver::Cursor;
use crate::uploaded::{UploadedRecord, opens_manifest};

/// The files a record names that must be copied before it goes up (Q-282).
pub(super) fn names(r: &Record) -> Vec<FileRef> {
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

pub(super) fn uploaded(f: FileRef) -> bool {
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
pub(super) fn uncopyable(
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
pub(super) fn sent(c: &Cursor, e: &FileEntry) -> bool {
    let copy = c.copied_at.get(&e.description.file_ref());
    listed(c, e) && copy.is_some_and(|x| *x <= c.uploaded)
}

fn listed(c: &Cursor, e: &FileEntry) -> bool {
    e.published.is_none_or(|p| p <= c.uploaded)
}

/// Whether the segment never goes up, being released with its object judged lost or damaged, or `given_up`, and its
/// positions are in the bucket all the same: in compacted files that are each sent, or named by losses that are. Every
/// file that meets it counts, as files of one run hold different series (Q-12783, Q-13558).
pub(super) fn held_in_bucket(c: &Cursor, e: &FileEntry, snap: &Catalogue, given_up: bool) -> bool {
    let f = e.description.file_ref();
    let judged = snap.released().contains_key(&f) && snap.bucket_finding(f).is_some();
    let never = judged || given_up;
    let Some(range) = e.description.range.filter(|_| never && listed(c, e)) else {
        return false;
    };
    let losses_sent = snap
        .losses()
        .filter(|l| {
            let log = l.log.as_ref();
            log.is_some_and(|r| r.first <= range.1 && range.0 <= r.last)
        })
        .all(|l| l.epochs.iter().all(|x| *x <= c.uploaded));
    if !losses_sent {
        return false;
    }
    if given_up && lost_with(snap, f, |_| false).is_empty() {
        return true;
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

/// A file's place in the upload queue: log segments first, as the only copy of new facts and what a restore reads,
/// then by ascending position (Q-280; backup-81d 3.6).
type Key = (bool, Option<RecordPosition>, FileRef);

/// What the queue rests on beside the catalogue.
#[derive(Clone, Copy)]
pub(super) struct Around<'a> {
    pub(super) cursor: Option<&'a Cursor>,
    pub(super) behind: &'a Behind,
    pub(super) on_disk: &'a dyn Fn(&FileDescription) -> bool,
}

/// The key of `e` while it is to be uploaded: live, with a local path, not verified in deep, and not one that can never
/// be copied.
fn key(e: &FileEntry, snap: &Catalogue, around: Around<'_>) -> Option<Key> {
    let d = &e.description;
    let f = d.file_ref();
    let owed = e.is_live()
        && uploaded(f)
        && !copied(e)
        && !uncopyable(e, snap, around.behind, &around.on_disk);
    owed.then(|| (d.kind != kind::LOG_SEGMENT, d.range.map(|r| r.0), f))
}

/// The files whose entry, or whose copy's epoch, a record can change.
#[derive(Debug, Default, PartialEq, Eq)]
enum Touched {
    #[default]
    None,
    Files(BTreeSet<FileRef>),
    All,
}

impl Touched {
    fn add(&mut self, other: Self) {
        match (&mut *self, other) {
            (_, Self::None) | (Self::All, _) => {}
            (Self::Files(a), Self::Files(b)) => a.extend(b),
            (_, other) => *self = other,
        }
    }
}

fn touched(r: &Record) -> Touched {
    let files = |d: &mut dyn Iterator<Item = &FileDescription>| {
        Touched::Files(d.map(FileDescription::file_ref).collect())
    };
    match &r.body {
        Body::Empty | Body::LostRange(_) => Touched::None,
        Body::Sealed(s) => files(&mut s.iter()),
        Body::Publish(p) => {
            let mut t = files(&mut p.published.iter().chain(&p.retired));
            // A carried listing of a file again retires its inputs.
            if r.old_epoch.is_some() && p.retired.is_empty() {
                let inputs = p.published.iter().flat_map(|d| d.inputs.iter().copied());
                t.add(Touched::Files(
                    inputs.filter(|i| i.kind == kind::COMPACTED).collect(),
                ));
            }
            t
        }
        Body::Acknowledgement(a) => match &a.restated {
            Some(rs) => files(&mut std::iter::once(&rs.description)),
            None => Touched::None,
        },
        Body::Rebuild(_) => Touched::All,
        b @ Body::Other { .. } => {
            if let Some(Ok(c)) = CopyVerified::from_body(b) {
                return files(&mut std::iter::once(&c.file));
            }
            // Of a restore record in parts the last applies the files of all, which it does not name.
            if let Some(Ok(p)) = PartRecord::from_body(b)
                && p.part.is_none()
            {
                return files(&mut p.record.files.iter().map(|f| &f.description));
            }
            if let Some(Ok(q)) = Quarantine::from_body(b) {
                return files(&mut std::iter::once(&q.file));
            }
            if let Some(Ok(w)) = SegmentWithdrawn::from_body(b) {
                return files(&mut std::iter::once(&w.file));
            }
            if matches!(Residence::from_body(b), Some(Ok(_))) {
                return Touched::None;
            }
            Touched::All
        }
    }
}

/// The front pending record: the files it names and how many are queued.
#[derive(Debug)]
struct Front {
    epoch: u64,
    files: BTreeSet<FileRef>,
    queued: usize,
}

/// The fold and what is kept beside it, current once [`View::update`] has run after the last change.
#[derive(Debug, Default)]
pub(super) struct View {
    catalogue: Catalogue,
    loaded: bool,
    queue: BTreeSet<Key>,
    /// Each queued file's key: a restated file's range, and so its key, can change.
    key_of: BTreeMap<FileRef, Key>,
    front: Option<Front>,
    /// The files judged again at every [`View::update`]: owed ones with a finding in the bucket or left behind.
    watched: BTreeSet<FileRef>,
    /// The live log segments by first position.
    segments: BTreeSet<(Option<RecordPosition>, FileRef)>,
    /// Each one's first position, and its bytes in a restore record with their sum.
    first_of: BTreeMap<FileRef, (Option<RecordPosition>, u64)>,
    entry_bytes: u64,
    /// The `segments` whose listing or fresh copy-verified record is not uploaded.
    blocked: BTreeSet<(Option<RecordPosition>, FileRef)>,
    /// Changed since the last [`View::update`].
    stale: Touched,
    /// The sizes read of files queued at the last [`View::queued`], and their sum.
    sizes: BTreeMap<FileRef, u64>,
    bytes: u128,
    /// Files queued then whose size could not be read: tried again each time.
    unsized_files: BTreeSet<FileRef>,
    /// Evaluated since then.
    unmeasured: BTreeSet<FileRef>,
    visited: u64,
}

impl View {
    pub(super) fn catalogue(&self) -> &Catalogue {
        &self.catalogue
    }

    /// Whether [`View::load`] has run.
    pub(super) fn loaded(&self) -> bool {
        self.loaded
    }

    /// [`kvik_files::restore::record_bytes`] of the catalogue.
    pub(super) fn restore_bytes(&self) -> u64 {
        record_bytes_with(&self.catalogue, self.entry_bytes)
    }

    pub(super) fn is_queued(&self, f: FileRef) -> bool {
        self.key_of.contains_key(&f)
    }

    /// Catalogue entries looked at, one for each file a whole copy holds.
    pub(super) fn visited(&self) -> u64 {
        self.visited
    }

    fn visit(&mut self, n: usize) {
        self.visited = self.visited.saturating_add(n as u64);
    }

    /// Starts again from a snapshot; the sizes read stay, as the files are the same.
    pub(super) fn load(&mut self, snap: Arc<Catalogue>) {
        self.catalogue = Arc::unwrap_or_clone(snap);
        self.visit(self.catalogue.files().count());
        self.loaded = true;
        self.front = None;
        self.stale = Touched::All;
    }

    /// Folds the records of `records` above its own epoch and at or below `last`, and notes what they change. `false`
    /// when the view must be loaded again: a rebuilt manifest replaces the fold, not extends it; a record was refused;
    /// or the records do not reach `last`.
    pub(super) fn apply(&mut self, records: &[Record], last: u64) -> bool {
        let new = records.iter().filter(|r| r.epoch <= last);
        if new.clone().any(opens_manifest) {
            return false;
        }
        for r in new {
            self.touch(r);
            if r.epoch > self.catalogue.last_epoch() && self.catalogue.apply(r).is_err() {
                return false;
            }
        }
        self.catalogue.last_epoch() >= last
    }

    /// Notes what `r` names for the next [`View::update`]: after its fold, and once it is uploaded.
    pub(super) fn touch(&mut self, r: &Record) {
        self.stale.add(touched(r));
    }

    /// Works out again what the noted changes may have moved, and the files other files or the disk decide; with no
    /// cursor every segment is blocked.
    pub(super) fn update(&mut self, around: Around<'_>) {
        let mut files = match std::mem::take(&mut self.stale) {
            Touched::None => BTreeSet::new(),
            Touched::Files(files) => files,
            Touched::All => {
                let known = self.key_of.keys().chain(self.first_of.keys()).copied();
                self.catalogue
                    .files()
                    .map(|e| e.description.file_ref())
                    .chain(known)
                    .chain(self.sizes.keys().copied())
                    .chain(self.unsized_files.iter().copied())
                    .collect()
            }
        };
        files.append(&mut self.watched);
        files.extend(around.behind.unsound_files());
        // Once more after a file is no longer left behind.
        self.watched.extend(around.behind.unsound_files());
        for f in files {
            self.evaluate(f, around);
        }
    }

    fn evaluate(&mut self, f: FileRef, around: Around<'_>) {
        self.visit(1);
        let e = self.catalogue.file(f);
        let segment = e
            .filter(|e| e.is_live() && f.kind == kind::LOG_SEGMENT)
            .map(|e| {
                let up = around.cursor.is_some_and(|c| sent(c, e));
                let first = e.description.range.map(|r| r.0);
                (first, segment_entry_bytes(e), up)
            });
        let new = e.and_then(|e| key(e, &self.catalogue, around));
        if e.is_some_and(|e| e.is_live() && uploaded(f) && !copied(e))
            && self.catalogue.bucket_finding(f).is_some()
        {
            self.watched.insert(f);
        }
        self.unmeasured.insert(f);
        if let Some((first, bytes)) = self.first_of.remove(&f) {
            self.entry_bytes -= bytes;
            self.segments.remove(&(first, f));
            self.blocked.remove(&(first, f));
        }
        if let Some((first, bytes, up)) = segment {
            self.entry_bytes += bytes;
            self.first_of.insert(f, (first, bytes));
            self.segments.insert((first, f));
            if !up {
                self.blocked.insert((first, f));
            }
        }
        let old = match new {
            Some(k) => self.key_of.insert(f, k),
            None => self.key_of.remove(&f),
        };
        if old == new {
            return;
        }
        if let Some(k) = old {
            self.queue.remove(&k);
        }
        if let Some(k) = new {
            self.queue.insert(k);
        }
        if let Some(front) = self.front.as_mut().filter(|x| x.files.contains(&f)) {
            front.queued = front.queued - usize::from(old.is_some()) + usize::from(new.is_some());
        }
    }

    /// Whether every live file `front`, the first pending record, names that has a local path is verified in deep, or
    /// can never be: whether none is queued.
    pub(super) fn ready(&mut self, front: &Record) -> bool {
        if let Some(x) = self.front.as_ref().filter(|x| x.epoch == front.epoch) {
            return x.queued == 0;
        }
        let files: BTreeSet<FileRef> = names(front).into_iter().collect();
        self.visit(files.len());
        let queued = files.iter().filter(|f| self.key_of.contains_key(f)).count();
        self.front = Some(Front {
            epoch: front.epoch,
            files,
            queued,
        });
        queued == 0
    }

    /// The first file of the queue that `skip` does not pass over.
    pub(super) fn first(&mut self, skip: impl Fn(&FileEntry) -> bool) -> Option<FileEntry> {
        let mut looked = 0;
        let found = self
            .queue
            .iter()
            .filter_map(|(_, _, f)| {
                looked += 1;
                self.catalogue.file(*f)
            })
            .find(|e| !skip(e))
            .cloned();
        self.visit(looked);
        found
    }

    /// The files queued and their bytes by `size`, asked once for each file it answers for, in the queue's order; a
    /// file it does not answer for counts 0 and is asked for again next time.
    pub(super) fn queued(
        &mut self,
        mut size: impl FnMut(&FileDescription) -> Option<u64>,
    ) -> (u64, u64) {
        let mut ask: BTreeSet<Key> = self
            .unsized_files
            .iter()
            .filter_map(|f| self.key_of.get(f).copied())
            .collect();
        for f in std::mem::take(&mut self.unmeasured) {
            match self.key_of.get(&f) {
                Some(k) => {
                    if !self.sizes.contains_key(&f) {
                        ask.insert(*k);
                    }
                }
                None => {
                    self.unsized_files.remove(&f);
                    if let Some(n) = self.sizes.remove(&f) {
                        self.bytes -= u128::from(n);
                    }
                }
            }
        }
        self.visit(ask.len());
        for (_, _, f) in ask {
            let n = self.catalogue.file(f).and_then(|e| size(&e.description));
            if let Some(n) = n {
                self.unsized_files.remove(&f);
                self.sizes.insert(f, n);
                self.bytes += u128::from(n);
            } else {
                self.unsized_files.insert(f);
            }
        }
        (
            self.queue.len() as u64,
            u64::try_from(self.bytes).unwrap_or(u64::MAX),
        )
    }

    /// The last position of the longest run of live log segments, from the first, whose sealed-segment and
    /// copy-verified records are both uploaded, or whose positions the bucket holds otherwise.
    pub(super) fn backed_up_through(&mut self, around: Around<'_>) -> Option<RecordPosition> {
        let c = around.cursor?;
        let snap = &self.catalogue;
        let stop = self.blocked.iter().find(|(_, f)| {
            snap.file(*f).is_none_or(|e| {
                let given_up = given_up(e, snap, around.behind, &around.on_disk);
                !held_in_bucket(c, e, snap, given_up)
            })
        });
        let (_, f) = *match stop {
            Some(b) => self.segments.range(..*b).next_back(),
            None => self.segments.last(),
        }?;
        self.visit(1);
        self.catalogue.file(f)?.description.range.map(|r| r.1)
    }
}

#[cfg(test)]
mod take_tests;
#[cfg(test)]
mod tests;
