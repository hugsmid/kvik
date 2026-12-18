//! The fold of `0x24` outcome 6, a log segment rebuilt in place (self-repair A2.4, `format.md` A.14 `0x24`).

use super::{Catalogue, CatalogueError};
use crate::catalogue::Tier;
use crate::desc::{FileRef, kind};
use crate::record::Restated;

fn refused(file: FileRef, why: &'static str) -> CatalogueError {
    CatalogueError::Restated { file, why }
}

impl Catalogue {
    /// A rebuild in place restates a listed, live log segment within its range, above its restatement, while no live
    /// compacted file counts it (IG-11; F-3; Q-10991: any higher restatement is accepted).
    pub(super) fn check_restated(&self, r: &Restated) -> Result<(), CatalogueError> {
        let d = &r.description;
        let f = d.file_ref();
        let Some(e) = self.files.get(&f).filter(|e| e.is_live()) else {
            return Err(refused(f, "not a listed, live file"));
        };
        if f.kind != kind::LOG_SEGMENT {
            return Err(refused(f, "not a log segment"));
        }
        let old = &e.description;
        if d.generation != old.generation || d.class != old.class {
            return Err(CatalogueError::Conflict(f));
        }
        let inside = match (d.range, old.range) {
            (Some((a, z)), Some((oa, oz))) => oa <= a && a <= z && z <= oz,
            _ => false,
        };
        if !inside {
            return Err(refused(f, "a range not inside the entry's"));
        }
        if r.restatement <= e.restatement {
            return Err(refused(f, "a restatement not above the entry's"));
        }
        if self.files.values().any(|c| {
            c.is_live()
                && c.description.kind == kind::COMPACTED
                && c.description.inputs.contains(&f)
        }) {
            return Err(refused(f, "a segment a live compacted file counts"));
        }
        Ok(())
    }

    /// Replaces the entry's description and restatement; no tier but hot stays verified and no deep copy stays
    /// recorded (IG-10, Q-10753).
    pub(super) fn apply_restated(&mut self, r: &Restated) {
        if let Some(e) = self.files.get_mut(&r.description.file_ref()) {
            e.description = r.description.clone();
            e.restatement = r.restatement;
            e.verified.retain(|t| *t == Tier::Hot);
            e.deep = None;
        }
    }
}
