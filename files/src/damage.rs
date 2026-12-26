//! The damaged sets: of every finding for release, retirement and moves, of local ones for merges and the loss check
//! (`format.md` A.14, Q-7086, Q-12777).

use std::collections::BTreeSet;

use crate::catalogue::Catalogue;
use crate::desc::FileRef;

/// Files marked damaged in this process run joined with files with an uncleared quarantine finding.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Damaged(BTreeSet<FileRef>);

impl Damaged {
    /// `marked` plus [`Catalogue::quarantined`], so a quarantine before a restart still counts, and so does a finding
    /// about the copy in the bucket: nothing is removed on the strength of such a file.
    pub fn of(marked: impl IntoIterator<Item = FileRef>, c: &Catalogue) -> Self {
        let mut s: BTreeSet<FileRef> = marked.into_iter().collect();
        s.extend(c.quarantined().keys().copied());
        Self(s)
    }

    /// `marked` plus the files with a finding about a local copy. A file whose copy in the bucket alone is lost or
    /// damaged is whole here: it merges, and it holds its positions.
    pub fn local(marked: impl IntoIterator<Item = FileRef>, c: &Catalogue) -> Self {
        let found = c.quarantined().keys().copied();
        let local = found.filter(|f| c.local_finding(*f).is_some());
        Self(marked.into_iter().chain(local).collect())
    }

    /// Whether `f` is damaged.
    pub fn contains(&self, f: &FileRef) -> bool {
        self.0.contains(f)
    }

    /// The files, in order.
    pub fn iter(&self) -> impl Iterator<Item = &FileRef> {
        self.0.iter()
    }

    /// Whether no file is damaged.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
