//! Withdrawing a log segment whose every position is recorded lost (`format.md` A.14 `0x2B`; Q-13009, Q-13086).

use std::collections::BTreeSet;

use super::{Disk, FileClass, FileId, Locality, ManifestOp, ManifestRecord, Model};
use crate::types::Position;

/// Why a segment is not withdrawn, the first in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum NotWithdrawn {
    /// The engine is down or read-only.
    Down,
    /// Not a sealed, listed log segment still in the log, or one that can be read.
    NotLost,
    /// A compacted file, listed or retired, names it as an input.
    Compacted,
    /// A copy is there or may still come.
    CopyMayCome,
    /// No log-scoped lost range in force holds this position of it.
    Unrecorded(Position),
}

impl Disk {
    /// Every segment a record withdrew.
    pub fn withdrawn(&self) -> BTreeSet<FileId> {
        self.manifest
            .iter()
            .filter_map(|r| match r.op {
                ManifestOp::Withdrawn { file } => Some(file),
                _ => None,
            })
            .collect()
    }
}

impl Model {
    /// Withdraws segment `f`: it leaves the listed files and its finding stops being open, unseen still. Its positions
    /// stay recorded lost.
    pub fn withdraw(&mut self, f: FileId) -> Result<(), NotWithdrawn> {
        if !self.vol().is_ok_and(|v| !v.read_only) {
            return Err(NotWithdrawn::Down);
        }
        let d = &self.disk;
        let segment = d
            .files
            .get(&f)
            .is_some_and(|s| s.class == FileClass::Segment && s.sealed);
        if !segment
            || !d.listed_at(d.latest_epoch()).contains(&f)
            || self.released_segments().contains(&f)
            || d.locality(f) == Locality::Hot
        {
            return Err(NotWithdrawn::NotLost);
        }
        if d.compacted_segments().contains(&f) {
            return Err(NotWithdrawn::Compacted);
        }
        if d.copy_may_come(f) {
            return Err(NotWithdrawn::CopyMayCome);
        }
        let (mut p, last) = d.span(f).ok_or(NotWithdrawn::NotLost)?;
        while p <= last {
            if !d.log_scoped(p) || !d.is_hidden(p) {
                return Err(NotWithdrawn::Unrecorded(p));
            }
            p = p.next();
        }
        self.disk.hot.remove(&f);
        self.disk.corrupt.remove(&f);
        self.disk.quarantined.remove(&f);
        self.disk.cover(last);
        let epoch = self.disk.epoch();
        self.disk.manifest.push(ManifestRecord {
            epoch,
            at: self.wall,
            op: ManifestOp::Withdrawn { file: f },
        });
        Ok(())
    }
}
