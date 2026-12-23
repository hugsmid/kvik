//! What the uploads work from (Q-12793): the driver's own fold of the manifest, with the upload queue, the front
//! record's files and the live log segments kept in order beside it. A record changes what it names, so a step costs
//! the same however many files the store holds.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use kvik_files::catalogue::{Catalogue, FileEntry, Tier};
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_files::quarantine::Quarantine;
use kvik_files::record::{Body, Record};
use kvik_files::residence::Residence;
use kvik_files::restore::RestoreRecord;
use kvik_files::tier::CopyVerified;
use kvik_log::manifest::RecordPosition;

use super::driver::Cursor;
use crate::uploaded::opens_manifest;

pub(super) fn copied(e: &FileEntry) -> bool {
    e.verified.contains(&Tier::Deep)
}

/// The kinds with a local path, so an upload (backup-81d 3.1, 3.6; `format.md` A.12; Q-285).
const UPLOADED_KINDS: &[u8] = &[kind::LOG_SEGMENT, kind::COMPACTED];

pub(super) fn uploaded(f: FileRef) -> bool {
    UPLOADED_KINDS.contains(&f.kind)
}

/// The files a record names that must be copied before it goes up (Q-282).
pub(super) fn names(r: &Record) -> Vec<FileRef> {
    match &r.body {
        Body::Publish(p) => p.published.iter().map(FileDescription::file_ref).collect(),
        Body::Sealed(s) => s.iter().map(FileDescription::file_ref).collect(),
        _ => Vec::new(),
    }
}

/// A file's place in the upload queue: log segments first, as the only copy of new facts and what a restore reads,
/// then by ascending position (Q-280; backup-81d 3.6).
type Key = (bool, Option<RecordPosition>, FileRef);

/// The key of `e` while it is to be uploaded: live, with a local path, not verified in deep.
fn key(e: &FileEntry) -> Option<Key> {
    let d = &e.description;
    let f = d.file_ref();
    (e.is_live() && uploaded(f) && !copied(e))
        .then(|| (d.kind != kind::LOG_SEGMENT, d.range.map(|r| r.0), f))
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
        Body::Publish(p) => files(&mut p.published.iter().chain(&p.retired)),
        Body::Acknowledgement(a) => match &a.restated {
            Some(rs) => files(&mut std::iter::once(&rs.description)),
            None => Touched::None,
        },
        Body::Rebuild(_) => Touched::All,
        b @ Body::Other { .. } => {
            if let Some(Ok(c)) = CopyVerified::from_body(b) {
                return files(&mut std::iter::once(&c.file));
            }
            if let Some(Ok(rr)) = RestoreRecord::from_body(b) {
                return files(&mut rr.files.iter().map(|f| &f.description));
            }
            if matches!(Quarantine::from_body(b), Some(Ok(_)))
                || matches!(Residence::from_body(b), Some(Ok(_)))
            {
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
    queue: BTreeSet<Key>,
    /// Each queued file's key: a restated file's range, and so its key, can change.
    key_of: BTreeMap<FileRef, Key>,
    front: Option<Front>,
    /// The live log segments by first position.
    segments: BTreeSet<(Option<RecordPosition>, FileRef)>,
    first_of: BTreeMap<FileRef, Option<RecordPosition>>,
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

    /// Works out again what the noted changes may have moved; with no cursor every segment is blocked.
    pub(super) fn update(&mut self, cursor: Option<&Cursor>) {
        match std::mem::take(&mut self.stale) {
            Touched::None => {}
            Touched::Files(files) => {
                for f in files {
                    self.evaluate(f, cursor);
                }
            }
            Touched::All => {
                let known = self.key_of.keys().chain(self.first_of.keys()).copied();
                let files: BTreeSet<FileRef> = self
                    .catalogue
                    .files()
                    .map(|e| e.description.file_ref())
                    .chain(known)
                    .chain(self.sizes.keys().copied())
                    .chain(self.unsized_files.iter().copied())
                    .collect();
                for f in files {
                    self.evaluate(f, cursor);
                }
            }
        }
    }

    fn evaluate(&mut self, f: FileRef, cursor: Option<&Cursor>) {
        self.visit(1);
        let e = self.catalogue.file(f);
        let segment = e
            .filter(|e| e.is_live() && f.kind == kind::LOG_SEGMENT)
            .map(|e| {
                let up = cursor.is_some_and(|c| {
                    e.published.is_none_or(|p| p <= c.uploaded)
                        && c.copied_at.get(&f).is_some_and(|x| *x <= c.uploaded)
                });
                (e.description.range.map(|r| r.0), up)
            });
        let new = e.and_then(key);
        self.unmeasured.insert(f);
        if let Some(first) = self.first_of.remove(&f) {
            self.segments.remove(&(first, f));
            self.blocked.remove(&(first, f));
        }
        if let Some((first, up)) = segment {
            self.first_of.insert(f, first);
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

    /// Whether every live file `front`, the first pending record, names that has a local path is verified in deep:
    /// whether none is queued.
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

    /// The first file of the queue.
    pub(super) fn first(&mut self) -> Option<FileEntry> {
        let (_, _, f) = *self.queue.first()?;
        self.visit(1);
        self.catalogue.file(f).cloned()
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
    /// copy-verified records are both uploaded.
    pub(super) fn backed_up_through(&mut self) -> Option<RecordPosition> {
        let last = match self.blocked.first() {
            Some(b) => self.segments.range(..*b).next_back(),
            None => self.segments.last(),
        };
        let (_, f) = *last?;
        self.visit(1);
        self.catalogue.file(f)?.description.range.map(|r| r.1)
    }
}

#[cfg(test)]
mod tests;
