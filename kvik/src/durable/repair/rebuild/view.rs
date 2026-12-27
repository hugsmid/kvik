//! What the catalogue says of a segment that is up for a rebuild.

use std::path::Path;

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileDescription, kind};
use kvik_log::fs::Fs;

use super::super::segment::{Listed, Segments};
use super::{Lost, NO_EPOCH};
use crate::durable::compact::gap::Gaps;
use crate::durable::manifest::StoreManifest;
use crate::durable::manifest::segment_loss::{counted, listed};
use crate::durable::side_names::kept;

/// See the module documentation.
pub(super) struct View {
    pub(super) description: FileDescription,
    pub(super) gaps: Gaps,
    /// The epoch of the uncleared finding of damage on hot.
    pub(super) finding: Option<u64>,
    /// The ranges of the recorded losses that name it.
    pub(super) lost: Vec<Lost>,
    /// The epochs a kept name of it may carry (Q-13070).
    pub(super) epochs: Vec<u64>,
    /// The epoch its kept name takes.
    pub(super) epoch: u64,
    /// The covered case: a compacted file counts it.
    pub(super) counted: bool,
    /// A copy may come that holds other bytes than the damaged file.
    pub(super) may_come: bool,
    pub(super) can_write: bool,
    /// In a restored generation, an uncompacted segment of an earlier one lies below it: definitions no file gives.
    pub(super) open_below: bool,
    /// Its generation is earlier than the store's.
    pub(super) older: bool,
}

impl View {
    pub(super) fn of(m: &StoreManifest, file_id: u64, s: &dyn Segments, now: i64) -> Option<Self> {
        let c = m.appender().catalogue();
        let e = listed(c, file_id)?;
        let d = &e.description;
        let f = d.file_ref();
        // The latest open finding may be about the copy in the bucket, which a rebuild does not end.
        let finding = c.hot_finding(f);
        let (mut epochs, mut first, mut lost) = (Vec::from_iter(finding), None, Vec::new());
        for l in c.losses() {
            if l.log_spans.iter().any(|s| s.0 == file_id) {
                epochs.extend(&l.epochs);
                first = first.into_iter().chain(l.log_epoch).min();
                lost.push(l.extent());
            }
        }
        if epochs.is_empty() {
            epochs.push(NO_EPOCH);
        }
        Some(Self {
            description: d.clone(),
            gaps: Gaps::of(c, d.generation, file_id),
            finding,
            lost,
            epochs,
            epoch: finding.or(first).unwrap_or(NO_EPOCH),
            counted: counted(c, f),
            may_come: finding.is_some() && s.may_come(c, file_id, now),
            can_write: m.can_write(),
            open_below: open_below(c, d),
            older: d.generation < c.generation(),
        })
    }

    pub(super) fn listed(&self) -> Listed {
        Listed::of(&self.description)
    }

    /// The epoch of a kept name beside `n` that is another file than `n`: a rename happened and no record says so.
    pub(super) fn renamed(&self, fs: &dyn Fs, n: &Path) -> Option<u64> {
        let id = |p: &Path| {
            let f = fs.open(p, kvik_log::fs::OpenMode::Read).ok()?;
            f.identity().ok().flatten()
        };
        let n_id = id(n)?;
        let other = |e: &&u64| id(&kept(n, **e)).is_some_and(|k| k != n_id);
        self.epochs.iter().find(other).copied()
    }
}

fn open_below(c: &Catalogue, d: &FileDescription) -> bool {
    let newest = c.generation();
    let at = d.range.map(|r| r.0);
    c.live().any(|e| {
        let o = &e.description;
        o.kind == kind::LOG_SEGMENT
            && o.generation < newest
            && o.file_id != d.file_id
            && o.range.map(|r| r.0) < at
            && !counted(c, o.file_ref())
    })
}
