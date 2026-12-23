//! The fold of `0x24` outcome 6, a log segment rebuilt in place (self-repair A2.4, `format.md` A.14 `0x24`).

use super::{Catalogue, CatalogueError};
use crate::catalogue::Tier;
use crate::desc::{FileRef, kind};
use crate::record::Restated;

fn refused(file: FileRef, why: &'static str) -> CatalogueError {
    CatalogueError::Restated { file, why }
}

impl Catalogue {
    /// A rebuild in place restates a listed, live log segment within its range, above its restatement, while no listed
    /// compacted file, live or retired, counts it (IG-11; F-3; Q-10991; Q-11841).
    /// With `unlisted_ok`, a file no record lists passes: its listing is among a damaged image's corrupt records.
    pub(super) fn check_restated(
        &self,
        r: &Restated,
        unlisted_ok: bool,
    ) -> Result<(), CatalogueError> {
        let d = &r.description;
        let f = d.file_ref();
        if unlisted_ok && !self.files.contains_key(&f) {
            return Ok(());
        }
        let Some(e) = self.files.get(&f).filter(|e| e.is_live()) else {
            return Err(refused(f, "not a listed, live file"));
        };
        if self.released.contains_key(&f) {
            return Err(refused(f, "a released segment"));
        }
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
        if self
            .files
            .values()
            .any(|c| c.description.kind == kind::COMPACTED && c.description.inputs.contains(&f))
        {
            return Err(refused(f, "a segment a compacted file counts"));
        }
        Ok(())
    }

    /// Replaces the entry's description and restatement; no tier but hot stays verified, and neither a deep copy nor
    /// its epoch stays recorded, so the next copy sets its own (IG-10, Q-11452).
    pub(super) fn apply_restated(&mut self, r: &Restated) {
        if let Some(e) = self.files.get_mut(&r.description.file_ref()) {
            e.description = r.description.clone();
            e.restatement = e.restatement.max(r.restatement);
            e.verified.retain(|t| *t == Tier::Hot);
            e.deep = None;
            e.deep_verified_at = None;
        }
    }
}
