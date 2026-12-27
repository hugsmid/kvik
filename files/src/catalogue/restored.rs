//! The fold of a restore record, whole or in parts (`format.md` A.14 `0x25`): its parts change nothing until the last.

use super::{Catalogue, CatalogueError, Tier};
use crate::corruption::Corruption;
use crate::desc::FileDescription;
use crate::record::{Body, Record, RecordError, record_type};
use crate::restore::{INTERRUPTED, Joined, PartRecord, RestoreRecord, UNFINISHED, join};

fn invalid(what: &'static str) -> CatalogueError {
    CatalogueError::Restore(RecordError::Invalid(what))
}

fn part_of(b: &Body) -> Result<PartRecord, CatalogueError> {
    PartRecord::from_body(b)
        .unwrap_or(Err(RecordError::Invalid("not a restore record")))
        .map_err(CatalogueError::Restore)
}

impl Catalogue {
    /// Whether the records applied end inside a restore record in parts: what a caller of [`Catalogue::apply`] asks
    /// after the last record, as [`Catalogue::replay`] does.
    pub fn restore_unfinished(&self) -> bool {
        self.joining.is_some()
    }

    pub(super) fn check_restore_whole(&self) -> Result<(), CatalogueError> {
        match self.restore_unfinished() {
            true => Err(CatalogueError::Restore(UNFINISHED)),
            false => Ok(()),
        }
    }

    pub(super) fn check_between_parts(&self, b: &Body) -> Result<(), CatalogueError> {
        if self.restore_unfinished() && b.record_type() != record_type::RESTORE {
            return Err(CatalogueError::Restore(INTERRUPTED));
        }
        Ok(())
    }

    /// Checks a `0x25` against the records before it. The files the whole record lists, once `b` completes it.
    pub(super) fn check_restore(
        &self,
        r: &Record,
        b: &Body,
    ) -> Result<Option<Vec<FileDescription>>, CatalogueError> {
        let p = part_of(b)?;
        if p.record.generation != r.generation {
            return Err(invalid(
                "a restore record of another generation than its record",
            ));
        }
        let carried = r.old_epoch.is_some();
        let open = match &self.joining {
            // A generation begins with its one restore record; a rebuilt manifest carries it (spec §8 Generations).
            None if !carried && !self.restores.is_empty() => {
                return Err(invalid("a second restore record"));
            }
            None => None,
            Some((_, c)) if *c != carried => {
                return Err(invalid("a restore record carried in part"));
            }
            Some((j, _)) => {
                let part = j.check(&p).map_err(CatalogueError::Restore)?;
                if part.number < part.of {
                    return Ok(None);
                }
                Some(j.clone())
            }
        };
        match join(open, p).map_err(CatalogueError::Restore)? {
            Joined::Whole(rr) => Ok(Some(rr.files.into_iter().map(|f| f.description).collect())),
            Joined::Open(_) => Ok(None),
        }
    }

    /// Applies a `0x25` that [`Catalogue::check_restore`] accepted: the record joined, at its last part's epoch.
    pub(super) fn apply_restore_record(
        &mut self,
        r: &Record,
        b: &Body,
        trusted: bool,
    ) -> Result<(), CatalogueError> {
        let carried = r.old_epoch.is_some();
        let open = self.joining.take().map(|(j, _)| j);
        match join(open, part_of(b)?).map_err(CatalogueError::Restore)? {
            Joined::Open(j) => self.joining = Some((j, carried)),
            Joined::Whole(rr) => {
                let listed = rr.files.iter().map(|f| f.description.file_ref());
                let listed: Vec<_> = if trusted {
                    listed.collect()
                } else {
                    Vec::new()
                };
                self.apply_restore(r.epoch, r.written_at, rr, carried);
                self.strip_files(listed);
            }
        }
        Ok(())
    }

    /// A carried restore record gives its files' copies and no verified mark, as a carried copy-verified record
    /// (`spec.md` §7 Manifest, Q-295).
    fn apply_restore(&mut self, epoch: u64, written_at: i64, rr: RestoreRecord, carried: bool) {
        for f in &rr.files {
            let e = self.enter(&f.description, Some(epoch), Tier::Hot);
            e.tier = f.tier;
            e.restatement = e.restatement.max(f.copy.restatement);
            e.deep = Some(f.copy.clone());
            if !carried {
                e.verified.insert(Tier::Deep);
                e.deep_verified_at.get_or_insert(epoch);
            }
        }
        for l in rr.losses.iter().chain(&rr.file_losses) {
            self.record_loss(epoch, epoch, written_at, l);
            self.carried_losses.insert(l.identity);
        }
        for (identity, file_id) in &rr.file_loss_acks {
            self.see_carried_file_loss(*identity, *file_id);
        }
        let log_seen = rr.log_loss_acks.iter().map(|id| Corruption::Loss(*id));
        self.seen.extend(log_seen);
        for a in &rr.acknowledgements {
            self.record_ack(epoch, a, None, None);
        }
        self.restores.push(rr);
    }
}
