//! The files the uploads leave behind because their local bytes do not read as listed (`spec.md` §8 Continuous
//! backup): one failing file holds back no other file, and stays owed until it goes up or other files hold its facts.
//! A segment found damaged holds up those after it only until the check's second read has recorded the finding.

use std::collections::BTreeMap;
use std::io;

use kvik_files::catalogue::{Catalogue, FileEntry};
use kvik_files::desc::{FileRef, kind};

use super::UploadError;

/// Whether `e` is the failure of one local file, not of the bucket or the store.
fn of_one_file(e: &UploadError) -> Option<FileRef> {
    match e {
        UploadError::LocalHash { file }
        | UploadError::TooLarge { file, .. }
        | UploadError::Unreadable { file, .. } => Some(*file),
        _ => None,
    }
}

#[derive(Debug)]
struct Failed {
    restatement: u32,
    text: String,
    /// `None` once a step has reported it: the file is tried again.
    error: Option<UploadError>,
}

/// What an upload found of a log segment's local file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Found {
    Absent,
    Damaged,
}

/// See the module documentation. Kept for the process: after a restart each file is tried once more.
#[derive(Debug, Default)]
pub(super) struct Behind {
    failed: BTreeMap<FileRef, Failed>,
    /// Segments no upload can take from the local disk, under the restatement tried.
    unsound: BTreeMap<FileRef, (u32, Found)>,
    /// The files found damaged and not yet told.
    damaged: Vec<FileRef>,
}

impl Behind {
    /// Notes the failure of `e`'s local file; an error that is not one comes back.
    pub(super) fn note(&mut self, e: &FileEntry, error: UploadError) -> Result<(), UploadError> {
        let f = e.description.file_ref();
        if of_one_file(&error) != Some(f) {
            return Err(error);
        }
        let found = match &error {
            UploadError::LocalHash { .. } => Some(Found::Damaged),
            UploadError::Unreadable { source, .. } if source.kind() == io::ErrorKind::NotFound => {
                Some(Found::Absent)
            }
            _ => None,
        };
        if found == Some(Found::Damaged) {
            self.damaged.push(f);
        }
        match found.filter(|_| f.kind == kind::LOG_SEGMENT) {
            Some(x) => self.unsound.insert(f, (e.restatement, x)),
            None => self.unsound.remove(&f),
        };
        let failed = Failed {
            restatement: e.restatement,
            text: error.to_string(),
            error: Some(error),
        };
        self.failed.insert(f, failed);
        Ok(())
    }

    /// Whether `e` failed since the queue was last tried through.
    pub(super) fn tried(&self, e: &FileEntry) -> bool {
        self.failed
            .get(&e.description.file_ref())
            .is_some_and(|x| x.restatement == e.restatement && x.error.is_some())
    }

    /// The file went up.
    pub(super) fn done(&mut self, f: FileRef) {
        self.failed.remove(&f);
        self.unsound.remove(&f);
    }

    /// Forgets the failures of files no longer owed.
    pub(super) fn keep(&mut self, owed: impl Fn(FileRef) -> bool) {
        self.failed.retain(|f, _| owed(*f));
    }

    /// The first failure, once every file has been tried: each is tried again from the next step.
    pub(super) fn report(&mut self) -> Option<UploadError> {
        let mut errors = self.failed.values_mut().map(|x| x.error.take());
        let first = errors.next().flatten();
        errors.for_each(drop);
        first
    }

    /// The first failure of a file still owed.
    pub(super) fn text(&self) -> Option<&str> {
        self.failed.values().next().map(|x| x.text.as_str())
    }

    /// Whether the segment `e` is known not to read as listed from the local disk. A read that did not match is no
    /// finding until the manifest records one, the check's second read behind it (Q-10256). [`Self::follow`] has dropped
    /// what was found of a file restated since.
    pub(super) fn unsound(
        &self,
        e: &FileEntry,
        snap: &Catalogue,
        on_disk: impl Fn() -> bool,
    ) -> bool {
        let f = e.description.file_ref();
        match self.unsound.get(&f) {
            Some((_, Found::Absent)) => !on_disk(),
            Some((_, Found::Damaged)) => snap.hot_finding(f).is_some(),
            None => false,
        }
    }

    /// The segments whose local file an upload did not find.
    pub(super) fn absent(&self) -> impl Iterator<Item = FileRef> + '_ {
        let absent = self.unsound.iter().filter(|x| x.1.1 == Found::Absent);
        absent.map(|(f, _)| *f)
    }

    /// The segments no upload could take from the local disk.
    pub(super) fn unsound_files(&self) -> impl Iterator<Item = FileRef> + '_ {
        self.unsound.keys().copied()
    }

    /// Forgets the segments retired or restated since. A released one is kept: forgotten, it would be queued again.
    pub(super) fn follow(&mut self, snap: &Catalogue) {
        self.unsound.retain(|f, (r, _)| {
            let e = snap.file(*f);
            e.is_some_and(|e| e.is_live() && e.restatement == *r)
        });
    }

    pub(super) fn take_damaged(&mut self) -> Vec<FileRef> {
        std::mem::take(&mut self.damaged)
    }
}
