//! The damaged set every release, retire and loss check reads (design corruption-ack 3.3, N5).

use std::collections::BTreeSet;

use crate::catalogue::Catalogue;
use crate::desc::FileRef;

/// Files marked damaged in this process run joined with every file with an uncleared quarantine finding.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Damaged(BTreeSet<FileRef>);

impl Damaged {
    /// The only constructor: `marked` plus [`Catalogue::quarantined`], so a quarantine before a restart still counts.
    pub fn of(marked: impl IntoIterator<Item = FileRef>, c: &Catalogue) -> Self {
        let mut s: BTreeSet<FileRef> = marked.into_iter().collect();
        s.extend(c.quarantined().keys().copied());
        Self(s)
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
