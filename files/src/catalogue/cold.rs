//! The fold of the local tier records: `0x27` tier 2, `0x29` values 2 and 3 and TIER GONE (`format.md` A.14,
//! `spec.md` §8 Residence; Q-10002).

use super::{Catalogue, CatalogueError, Tier};
use crate::desc::FileRef;
use crate::record::Record;
use crate::residence::{RELEASED_NO_COPY, RESIDES_COLD, Residence};
use crate::tier::{CopyVerified, TierGone};

fn refused(file: FileRef, why: &'static str) -> CatalogueError {
    CatalogueError::Tier {
        file: Some(file),
        why,
    }
}

/// A TIER GONE record covers placements before itself only.
pub(super) fn check_gone(r: &Record, g: &TierGone) -> Result<(), CatalogueError> {
    if g.through >= r.identity_epoch() {
        return Err(CatalogueError::Tier {
            file: None,
            why: "a tier gone record covering its own epoch or later",
        });
    }
    Ok(())
}

impl Catalogue {
    /// A cold copy's hash is the plaintext hash the records give the file (`format.md` A.14 `0x27`).
    pub(super) fn check_copy(&self, c: &CopyVerified) -> Result<(), CatalogueError> {
        self.check_described(&c.file)?;
        if c.tier == Tier::Cold && c.copy.sha256 != c.file.hash {
            return Err(refused(
                c.file.file_ref(),
                "a cold copy whose hash is not the file's",
            ));
        }
        Ok(())
    }

    /// A move names live, unreleased files on the tier they leave; one to cold needs its cold copy verified. A
    /// carried record is applied as found: a rebuild clears every verified mark but not residence (Q-280, Q-10002).
    pub(super) fn check_residence(&self, r: &Record, v: &Residence) -> Result<(), CatalogueError> {
        v.segments
            .iter()
            .try_for_each(|d| self.check_described(d))?;
        if v.residence == RELEASED_NO_COPY || r.old_epoch.is_some() {
            return Ok(());
        }
        let (from, needs_cold) = if v.residence == RESIDES_COLD {
            (Tier::Hot, true)
        } else {
            (Tier::Cold, false)
        };
        for d in &v.segments {
            let f = d.file_ref();
            let Some(e) = self.files.get(&f).filter(|e| e.is_live()) else {
                return Err(refused(f, "a move of a file that is not live"));
            };
            if self.released.contains_key(&f) {
                return Err(refused(f, "a move of a released segment"));
            }
            if e.tier != from {
                return Err(refused(f, "a move of a file not on the tier it leaves"));
            }
            if needs_cold && !e.verified.contains(&Tier::Cold) {
                return Err(refused(f, "a move to cold with no verified cold copy"));
            }
        }
        Ok(())
    }

    pub(super) fn apply_residence(&mut self, epoch: u64, v: &Residence) {
        if v.residence == RELEASED_NO_COPY {
            for d in &v.segments {
                self.released.entry(d.file_ref()).or_insert(epoch);
            }
            return;
        }
        let to = if v.residence == RESIDES_COLD {
            Tier::Cold
        } else {
            Tier::Hot
        };
        for d in &v.segments {
            if let Some(e) = self.files.get_mut(&d.file_ref()) {
                e.tier = to;
            }
        }
    }

    /// Cold leaves every file's verified marks; each live, unreleased file residing there is a finding dated at the
    /// record, as a damaged file whose tier failed (`spec.md` §8 Residence).
    pub(super) fn apply_gone(&mut self, identity: u64, g: &TierGone) {
        let mut damaged = Vec::new();
        for (f, e) in &mut self.files {
            e.verified.remove(&g.tier);
            if e.tier == g.tier && e.is_live() && !self.released.contains_key(f) {
                damaged.push(*f);
            }
        }
        for f in damaged {
            self.record_finding(f, identity);
        }
    }
}
