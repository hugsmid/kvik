//! The fold of the local tier records: `0x27` tier 2, `0x29` values 2 and 3 and TIER GONE (`format.md` A.14,
//! `spec.md` §8 Residence; Q-10002).

use super::{Catalogue, CatalogueError, FileEntry, Tier};
use crate::desc::FileRef;
use crate::record::Record;
use crate::residence::{RELEASED_DEEP, RELEASED_NO_COPY, RESIDES_COLD, Residence};
use crate::tier::{CopyVerified, TierGone};

/// The move that set a file's residence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Placed {
    /// Its identity epoch, which orders moves (Q-10161).
    identity: u64,
    /// Its epoch in this manifest.
    pub(super) epoch: u64,
    tier: Tier,
}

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
        // IG-15: a deep copy is of the restatement the entry names, so its key is that restatement's (A2.11).
        if c.tier == Tier::Deep
            && self
                .files
                .get(&c.file.file_ref())
                .is_some_and(|e| e.restatement != c.copy.restatement)
        {
            return Err(CatalogueError::Conflict(c.file.file_ref()));
        }
        if c.tier == Tier::Cold && c.copy.sha256 != c.file.hash {
            return Err(refused(
                c.file.file_ref(),
                "a cold copy whose hash is not the file's",
            ));
        }
        Ok(())
    }

    /// A move may not name a file a record retired or a released segment; every other precondition (live, on the
    /// tier it leaves, cold verified) rests on earlier records a rebuild may have lost, so it is the writer's check
    /// (Q-10160).
    pub(super) fn check_residence(&self, r: &Record, v: &Residence) -> Result<(), CatalogueError> {
        v.segments
            .iter()
            .try_for_each(|d| self.check_described(d))?;
        if matches!(v.residence, RELEASED_NO_COPY | RELEASED_DEEP) || r.old_epoch.is_some() {
            return Ok(());
        }
        for d in &v.segments {
            let f = d.file_ref();
            if self.released.contains_key(&f) {
                return Err(refused(f, "a move of a released segment"));
            }
            if self.files.get(&f).is_some_and(|e| !e.is_live()) {
                return Err(refused(f, "a move of a retired file"));
            }
        }
        Ok(())
    }

    /// Residence is the highest identity epoch's, in whatever order a rebuilt manifest folds it (Q-10161).
    pub(super) fn apply_residence(&mut self, r: &Record, v: &Residence) {
        if matches!(v.residence, RELEASED_NO_COPY | RELEASED_DEEP) {
            for d in &v.segments {
                self.released.entry(d.file_ref()).or_insert(r.epoch);
            }
            return;
        }
        let to = if v.residence == RESIDES_COLD {
            Tier::Cold
        } else {
            Tier::Hot
        };
        let identity = r.identity_epoch();
        for d in &v.segments {
            let f = d.file_ref();
            if self.placed.get(&f).is_some_and(|p| p.identity >= identity) {
                continue;
            }
            self.placed.insert(
                f,
                Placed {
                    identity,
                    epoch: r.epoch,
                    tier: to,
                },
            );
            if let Some(e) = self.files.get_mut(&f) {
                e.tier = to;
            }
            let covering: Vec<u64> = self
                .gone
                .iter()
                .filter(|(_, g)| g.tier == to && g.through >= identity)
                .map(|(id, _)| *id)
                .collect();
            for id in covering {
                self.damage(f, id);
            }
        }
    }

    /// The tier a file a record lists takes: the latest move's, else hot.
    pub(super) fn placed_tier(&self, f: FileRef) -> Tier {
        self.placed.get(&f).map_or(Tier::Hot, |p| p.tier)
    }

    fn damage(&mut self, f: FileRef, identity: u64) {
        let live = self.files.get(&f).is_none_or(FileEntry::is_live);
        if live && !self.released.contains_key(&f) {
            // spec §8 Residence: a TIER GONE finding has cold as the failed tier.
            self.record_finding(f, identity, crate::quarantine::Reason::DamagedOnCold);
        }
    }

    /// Each file placed on the tier at or below `through` is a finding dated at the record, as a damaged file whose
    /// tier failed, and loses the tier's verified mark unless a later copy set it (`spec.md` §8 Residence; Q-10161).
    pub(super) fn apply_gone(&mut self, identity: u64, g: &TierGone) {
        for (f, e) in &mut self.files {
            if self
                .marked
                .get(&(*f, g.tier))
                .is_none_or(|m| *m <= g.through)
            {
                e.verified.remove(&g.tier);
            }
        }
        let placed: Vec<FileRef> = self
            .placed
            .iter()
            .filter(|(_, p)| p.tier == g.tier && p.identity <= g.through)
            .map(|(f, _)| *f)
            .collect();
        for f in placed {
            self.damage(f, identity);
        }
        self.gone.insert(identity, g.clone());
    }
}
