//! The file catalogue: what the manifest's records say, folded in order (`spec.md` §7 Manifest). Which files are
//! live and retired at each epoch, where each is and where it is verified, the losses with their acknowledgements,
//! the rebuilds and the `file_id` floors.
//!
//! The fold is [`Catalogue::apply`]; it refuses a record that contradicts the records before it and then changes
//! nothing. A file a record retires without any record having published it is entered as retired: every record
//! that names a file repeats its description, so the retirement alone says what the file was. A restore record
//! enters the files it lists, with their copies, and the losses and acknowledgements it carries, so a generation's
//! records are complete without those before it (`spec.md` §8 Generations). A record of a type whose layout a later
//! roadmap item gives (quarantine) or of an unknown skippable type changes nothing here until its item lays it out;
//! so a quarantined file stays listed as live until roadmap 8.1. A copy-verified record (`0x27`) sets the file's deep
//! copy and marks its tier verified; one carried into a rebuilt manifest sets the copy only (Q-280).

use std::collections::{BTreeMap, BTreeSet};

use kvik_log::manifest::{LossCause, RecordPosition};

mod loss;

pub use loss::{Loss, LostFile};

use crate::corruption::Corruption;
use crate::desc::{FileDescription, FileRef, kind};
use crate::layout::CompactedLayout;
use crate::quarantine::Quarantine;
use crate::record::{Body, Rebuild, Record, RecordError, record_type};
use crate::residence::Residence;
use crate::restore::RestoreRecord;
use crate::tier::{CopyVerified, DeepCopy};

/// A storage tier (`spec.md` §8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Tier {
    /// Fast local disk.
    Hot,
    /// Another local path.
    Cold,
    /// The bucket.
    Deep,
}

/// One file the manifest names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    /// What the records say about it.
    pub description: FileDescription,
    /// The epoch of the record that published it (or listed it, for a sealed log segment); `None` when no record
    /// in this manifest did.
    pub published: Option<u64>,
    /// The epoch of the record that retired it.
    pub retired: Option<u64>,
    /// Where it is. A file is published or listed on hot; tier moves are laid out by roadmap 8.1.
    pub tier: Tier,
    /// The tiers other than its own where a copy is verified. A rebuild record clears every mark (`spec.md` §7: a
    /// rebuilt manifest takes no file as verified in another tier until it is verified there again).
    pub verified: BTreeSet<Tier>,
    /// Its copy in the deep tier, from a copy-verified record (`0x27`); kept by a rebuild record, which clears only
    /// `verified` (Q-280).
    pub deep: Option<DeepCopy>,
    /// The epoch of the fresh copy-verified or restore record that marked it verified in deep; cleared with
    /// `verified` (backup design 3.3, Q-10242). In memory only.
    pub deep_verified_at: Option<u64>,
}

impl FileEntry {
    /// Whether the file is listed at `epoch`: published at or before it (or by no record of this manifest), and
    /// not retired at or before it.
    pub fn live_at(&self, epoch: u64) -> bool {
        self.published.is_none_or(|p| p <= epoch) && self.retired.is_none_or(|r| r > epoch)
    }

    /// Whether it is live after the last record.
    pub fn is_live(&self) -> bool {
        self.retired.is_none()
    }
}

/// One rebuild record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebuildEntry {
    /// The epoch other records refer to it by: its field 100 where it has one.
    pub identity_epoch: u64,
    /// Its epoch in this manifest.
    pub epoch: u64,
    /// What it says.
    pub record: Rebuild,
    /// Whether an acknowledgement names it.
    pub acknowledged: bool,
}

/// Why a record cannot be applied.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CatalogueError {
    /// Its epoch is not above the previous record's.
    #[error("epoch {epoch} is not above {last}")]
    EpochNotAbove {
        /// Its epoch.
        epoch: u64,
        /// The previous record's.
        last: u64,
    },
    /// It describes a file differently from an earlier record.
    #[error("file {0:?} is described differently by an earlier record")]
    Conflict(FileRef),
    /// It publishes a file and retires one a file-scoped lost-range record names (Q-7036).
    #[error("file {0:?} is retired by a publish though recorded lost")]
    InputLost(FileRef),
    /// It publishes a file that is retired.
    #[error("file {0:?} is published again after its retirement")]
    Republished(FileRef),
    /// A restore record whose fields do not decode (`format.md` A.14).
    #[error("restore record: {0}")]
    Restore(RecordError),
    /// A live compacted file would name a live compacted file as an input: both hold the same positions (`spec.md`
    /// §10 invariant 14).
    #[error("file {output:?} would be live with its input {input:?}")]
    InputStillLive {
        /// The output.
        output: FileRef,
        /// The input.
        input: FileRef,
    },
}

/// The fold of a manifest's records.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalogue {
    files: BTreeMap<FileRef, FileEntry>,
    losses: BTreeMap<RecordPosition, Loss>,
    /// Acknowledged ranges by identity, also for losses not yet recorded (`spec.md` §8 Acknowledging a loss).
    acks: BTreeMap<RecordPosition, Vec<(RecordPosition, RecordPosition)>>,
    rebuilds: BTreeMap<u64, RebuildEntry>,
    rebuild_acks: BTreeSet<u64>,
    floors: BTreeMap<u8, u64>,
    restores: Vec<RestoreRecord>,
    /// Publish record field 3 of each compacted file that has one (Q-1850).
    layouts: BTreeMap<FileRef, CompactedLayout>,
    /// Log segments a residence record (`0x29`) names, with that record's epoch.
    released: BTreeMap<FileRef, u64>,
    /// Files with an uncleared finding, with the latest such quarantine record's epoch.
    quarantined: BTreeMap<FileRef, u64>,
    /// Every quarantine record's finding, by file: the record's identity epoch.
    findings: loss::Findings,
    /// Corruptions an acknowledgement names seen (`0x24` field 5).
    seen: BTreeSet<Corruption>,
    /// File findings an outcome 4 acknowledgement read back clean.
    cleared: BTreeSet<Corruption>,
    /// The wall time of each quarantine and lost-range record, by epoch: when its corruption was found.
    found_at: BTreeMap<u64, i64>,
    /// Publish field `0x8001` by `(generation, file_id)`: never removed, as it is a fact about the segment.
    left_out: BTreeMap<(u32, u64), u64>,
    last_epoch: u64,
    generation: u32,
}

impl Catalogue {
    /// An empty catalogue.
    pub fn new() -> Self {
        Self::default()
    }

    /// The fold of `records`, in order.
    pub fn replay<'a>(
        records: impl IntoIterator<Item = &'a Record>,
    ) -> Result<Self, CatalogueError> {
        let mut c = Self::new();
        for r in records {
            c.apply(r)?;
        }
        Ok(c)
    }

    /// Whether [`Catalogue::apply`] would accept `r`, without applying it.
    pub fn check(&self, r: &Record) -> Result<(), CatalogueError> {
        if r.epoch <= self.last_epoch {
            return Err(CatalogueError::EpochNotAbove {
                epoch: r.epoch,
                last: self.last_epoch,
            });
        }
        match &r.body {
            Body::Publish(p) => {
                if let Some(l) = p
                    .layouts
                    .iter()
                    .find(|l| self.layouts.get(&l.file_ref()).is_some_and(|k| k != *l))
                {
                    return Err(CatalogueError::Conflict(l.file_ref()));
                }
                if let Some(e) = p.left_out.iter().find(|e| {
                    self.left_out
                        .get(&(e.generation, e.file_id))
                        .is_some_and(|n| *n != e.positions)
                        || !self.left_out_fits(e)
                }) {
                    return Err(CatalogueError::Conflict(FileRef {
                        kind: kind::LOG_SEGMENT,
                        file_id: e.file_id,
                    }));
                }
                self.check_publish(&p.published, &p.retired)
            }
            Body::Sealed(s) => self.check_publish(s, &[]),
            b @ Body::Other {
                record_type: record_type::RESTORE,
                ..
            } => {
                let rr = restore_of(b)?;
                if rr.generation != r.generation {
                    return Err(CatalogueError::Restore(RecordError::Invalid(
                        "a restore record of another generation than its record",
                    )));
                }
                // A generation begins with its one restore record; a rebuilt manifest carries it (spec §8 Generations).
                if r.old_epoch.is_none() && !self.restores.is_empty() {
                    return Err(CatalogueError::Restore(RecordError::Invalid(
                        "a second restore record",
                    )));
                }
                let listed: Vec<FileDescription> =
                    rr.files.iter().map(|f| f.description.clone()).collect();
                self.check_publish(&listed, &[])
            }
            Body::Other { .. } => {
                if let Some(Ok(c)) = CopyVerified::from_body(&r.body) {
                    return self.check_described(&c.file);
                }
                if let Some(Ok(q)) = Quarantine::from_body(&r.body) {
                    return self.check_described(&q.file);
                }
                match Residence::from_body(&r.body) {
                    Some(Ok(v)) => v.segments.iter().try_for_each(|d| self.check_described(d)),
                    _ => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }

    /// Applies one record. On an error nothing changes.
    pub fn apply(&mut self, r: &Record) -> Result<(), CatalogueError> {
        self.check(r)?;
        if matches!(r.body, Body::LostRange(_))
            || matches!(&r.body, Body::Other { record_type, .. } if *record_type == record_type::QUARANTINE)
        {
            self.found_at.insert(r.identity_epoch(), r.written_at);
        }
        match &r.body {
            Body::Empty => {}
            b @ Body::Other {
                record_type: record_type::RESTORE,
                ..
            } => {
                let rr = restore_of(b)?;
                self.apply_restore(r.epoch, rr, r.old_epoch.is_some());
            }
            Body::Other { .. } => {
                if let Some(Ok(c)) = CopyVerified::from_body(&r.body) {
                    self.apply_copy(r.epoch, c, r.old_epoch.is_some());
                }
                if let Some(Ok(q)) = Quarantine::from_body(&r.body) {
                    self.record_finding(q.file.file_ref(), r.identity_epoch());
                }
                if let Some(Ok(v)) = Residence::from_body(&r.body) {
                    for d in &v.segments {
                        self.released.entry(d.file_ref()).or_insert(r.epoch);
                    }
                }
            }
            Body::Publish(p) => {
                for e in &p.left_out {
                    self.left_out.insert((e.generation, e.file_id), e.positions);
                }
                for l in &p.layouts {
                    self.layouts
                        .entry(l.file_ref())
                        .or_insert_with(|| l.clone());
                }
                for d in &p.published {
                    self.files
                        .entry(d.file_ref())
                        .or_insert_with(|| entry(d, Some(r.epoch)));
                }
                for d in &p.retired {
                    let e = self
                        .files
                        .entry(d.file_ref())
                        .or_insert_with(|| entry(d, None));
                    e.retired.get_or_insert(r.epoch);
                }
            }
            Body::Sealed(s) => {
                for d in s {
                    self.files
                        .entry(d.file_ref())
                        .or_insert_with(|| entry(d, Some(r.epoch)));
                }
            }
            Body::LostRange(l) => self.record_loss(r.epoch, l),
            Body::Acknowledgement(a) => {
                self.apply_ack(a);
                if let Some(e) = a.rebuild {
                    self.rebuild_acks.insert(e);
                    if let Some(rb) = self.rebuilds.get_mut(&e) {
                        rb.acknowledged = true;
                    }
                }
            }
            Body::Rebuild(rb) => {
                for (k, id) in &rb.floors {
                    let f = self.floors.entry(*k).or_default();
                    *f = (*f).max(*id);
                }
                for f in self.files.values_mut() {
                    f.verified.clear();
                    f.deep_verified_at = None;
                }
                let id = r.identity_epoch();
                self.rebuilds.insert(
                    id,
                    RebuildEntry {
                        identity_epoch: id,
                        epoch: r.epoch,
                        record: rb.clone(),
                        acknowledged: self.rebuild_acks.contains(&id),
                    },
                );
            }
        }
        self.last_epoch = r.epoch;
        self.generation = r.generation;
        Ok(())
    }

    /// A copy-verified record. A carried one (field 100) was verified before a rebuild, so it gives the copy but no
    /// verified mark (`spec.md` §7 Manifest: verified there again; Q-280).
    fn apply_copy(&mut self, epoch: u64, c: CopyVerified, carried: bool) {
        let f = c.file.file_ref();
        match (c.tier, carried) {
            (Tier::Deep, false) => self.record_copy(f, c.tier, c.copy, epoch),
            (Tier::Deep, true) => {
                if let Some(e) = self.files.get_mut(&f) {
                    e.deep = Some(c.copy);
                }
            }
            (t, false) => self.mark_verified(f, t),
            (_, true) => {}
        }
    }

    /// A record naming a file must describe it as earlier records do.
    fn check_described(&self, d: &FileDescription) -> Result<(), CatalogueError> {
        match self.files.get(&d.file_ref()) {
            Some(e) if e.description != *d => Err(CatalogueError::Conflict(d.file_ref())),
            _ => Ok(()),
        }
    }

    /// A carried restore record gives its files' copies and no verified mark, as a carried copy-verified record
    /// (`spec.md` §7 Manifest, Q-295).
    fn apply_restore(&mut self, epoch: u64, rr: RestoreRecord, carried: bool) {
        for f in &rr.files {
            let e = self
                .files
                .entry(f.description.file_ref())
                .or_insert_with(|| entry(&f.description, Some(epoch)));
            e.tier = f.tier;
            e.deep = Some(f.copy.clone());
            if !carried {
                e.verified.insert(Tier::Deep);
                e.deep_verified_at.get_or_insert(epoch);
            }
        }
        for l in rr.losses.iter().chain(&rr.file_losses) {
            self.record_loss(epoch, l);
        }
        for (identity, file_id) in &rr.file_loss_acks {
            self.see_carried_file_loss(*identity, *file_id);
        }
        for a in &rr.acknowledgements {
            self.record_ack(a);
        }
        self.restores.push(rr);
    }

    /// Checks a record that publishes `published` and retires `retired`.
    fn check_publish(
        &self,
        published: &[FileDescription],
        retired: &[FileDescription],
    ) -> Result<(), CatalogueError> {
        for d in published.iter().chain(retired) {
            if let Some(e) = self.files.get(&d.file_ref())
                && e.description != *d
            {
                return Err(CatalogueError::Conflict(d.file_ref()));
            }
        }
        for d in published {
            if self
                .files
                .get(&d.file_ref())
                .is_some_and(|e| e.retired.is_some())
            {
                return Err(CatalogueError::Republished(d.file_ref()));
            }
        }
        if !published.is_empty()
            && let Some(d) = retired.iter().find(|d| self.is_lost_file(d.file_ref()))
        {
            return Err(CatalogueError::InputLost(d.file_ref()));
        }
        let retiring: BTreeSet<FileRef> = retired.iter().map(FileDescription::file_ref).collect();
        let live_after = |f: &FileRef| -> bool {
            !retiring.contains(f)
                && (published.iter().any(|d| d.file_ref() == *f)
                    || self.files.get(f).is_some_and(FileEntry::is_live))
        };
        // Invariant 14 as the records can show it: no live compacted file names a live compacted file as input.
        for d in published.iter().filter(|d| d.kind == kind::COMPACTED) {
            if let Some(i) = d
                .inputs
                .iter()
                .find(|i| i.kind == kind::COMPACTED && live_after(i))
            {
                return Err(CatalogueError::InputStillLive {
                    output: d.file_ref(),
                    input: *i,
                });
            }
        }
        for d in published {
            let f = d.file_ref();
            if let Some(o) = self.files.values().find(|e| {
                e.is_live()
                    && !retiring.contains(&e.description.file_ref())
                    && e.description.inputs.contains(&f)
                    && f.kind == kind::COMPACTED
            }) {
                return Err(CatalogueError::InputStillLive {
                    output: o.description.file_ref(),
                    input: f,
                });
            }
        }
        Ok(())
    }

    /// Publish record field 3 of a compacted file, where a record gave it.
    pub fn layout(&self, f: FileRef) -> Option<&CompactedLayout> {
        self.layouts.get(&f)
    }

    /// Every file a record names, by identity.
    pub fn files(&self) -> impl Iterator<Item = &FileEntry> {
        self.files.values()
    }

    /// Q-9750: an entry names a known segment of its own generation and fewer positions than its span.
    fn left_out_fits(&self, e: &crate::record::LeftOut) -> bool {
        let f = FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: e.file_id,
        };
        self.file(f).is_some_and(|s| {
            let d = &s.description;
            d.generation == e.generation
                && d.range.is_some_and(|(a, b)| {
                    a.0 == b.0 && b.1.checked_sub(a.1).is_some_and(|span| e.positions <= span)
                })
        })
    }

    /// One file.
    pub fn file(&self, f: FileRef) -> Option<&FileEntry> {
        self.files.get(&f)
    }

    /// Files a quarantine record names, each with the latest such record's epoch (`spec.md` §8 Corrupt block).
    pub fn quarantined(&self) -> &BTreeMap<FileRef, u64> {
        &self.quarantined
    }

    /// The log segments residence records name, each with the epoch of the first record naming it.
    pub fn released(&self) -> &BTreeMap<FileRef, u64> {
        &self.released
    }

    /// The files listed at `epoch`, for a reader that took it.
    pub fn at_epoch(&self, epoch: u64) -> Vec<&FileEntry> {
        self.files.values().filter(|e| e.live_at(epoch)).collect()
    }

    /// The files live after the last record.
    pub fn live(&self) -> impl Iterator<Item = &FileEntry> {
        self.files.values().filter(|e| e.is_live())
    }

    /// Every loss, by identity.
    pub fn losses(&self) -> impl Iterator<Item = &Loss> {
        self.losses.values()
    }

    /// One loss.
    pub fn loss(&self, identity: RecordPosition) -> Option<&Loss> {
        self.losses.get(&identity)
    }

    /// The loss whose recorded range holds `p`, if any.
    pub fn loss_holding(&self, p: RecordPosition) -> Option<&Loss> {
        self.losses
            .values()
            .find(|l| l.log.as_ref().is_some_and(|r| r.first <= p && p <= r.last))
    }

    /// Every acknowledged range, by identity, recorded or not: `(identity, first, last)`.
    pub fn acknowledged_ranges(
        &self,
    ) -> impl Iterator<Item = (RecordPosition, RecordPosition, RecordPosition)> + '_ {
        self.acks
            .iter()
            .flat_map(|(id, v)| v.iter().map(move |(a, b)| (*id, *a, *b)))
    }

    /// Positions of generation `g` that compactions of its log segments left out (design K-3 §2.2).
    pub fn left_out(&self, g: u32) -> u64 {
        self.left_out
            .range((g, 0)..=(g, u64::MAX))
            .map(|(_, n)| *n)
            .fold(0, u64::saturating_add)
    }

    /// The left-out count recorded for one segment.
    pub fn left_out_of(&self, g: u32, file_id: u64) -> Option<u64> {
        self.left_out.get(&(g, file_id)).copied()
    }

    /// The wall time of the quarantine or lost-range record of `epoch`.
    pub fn found_at(&self, epoch: u64) -> Option<i64> {
        self.found_at.get(&epoch).copied()
    }

    /// Every rebuild record, by identity epoch.
    pub fn rebuilds(&self) -> impl Iterator<Item = &RebuildEntry> {
        self.rebuilds.values()
    }

    /// The rebuild record other records refer to by `identity_epoch`.
    pub fn rebuild(&self, identity_epoch: u64) -> Option<&RebuildEntry> {
        self.rebuilds.get(&identity_epoch)
    }

    /// The highest `file_id` of kind `k` the records name (files, inputs, lost ranges for log segments) or a
    /// rebuild record's floor gives; the next id is above it and above the local names and the mark (`format.md`
    /// A.12).
    pub fn id_floor(&self, k: u8) -> u64 {
        let named = self
            .files
            .values()
            .flat_map(|e| {
                std::iter::once(e.description.file_ref())
                    .chain(e.description.inputs.iter().copied())
            })
            .filter(|f| f.kind == k)
            .map(|f| f.file_id);
        let lost = self
            .losses
            .values()
            .filter(|_| k == kind::LOG_SEGMENT)
            .filter_map(|l| l.log.as_ref().map(|r| r.file_id));
        // Q-11550: a carried file-scoped loss names its file with no generation.
        let lost_files = self
            .lost_files()
            .filter(|l| l.file.kind == k)
            .map(|l| l.file.file_id);
        named
            .chain(lost)
            .chain(lost_files)
            .chain(self.floors.get(&k).copied())
            .max()
            .unwrap_or(0)
    }

    /// The epoch of the last record applied, 0 for none.
    pub fn last_epoch(&self) -> u64 {
        self.last_epoch
    }

    /// The generation of the last record applied.
    pub fn generation(&self) -> u32 {
        self.generation
    }

    /// Records a verified copy of a live file in tier `t` (the records that do so are laid out by roadmap 8.1).
    pub fn mark_verified(&mut self, f: FileRef, t: Tier) {
        if let Some(e) = self.files.get_mut(&f) {
            e.verified.insert(t);
        }
    }

    /// Records a verified copy `c` of a live file in tier `t` by the record of `epoch`: sets [`FileEntry::deep`] and
    /// marks `t` verified, keeping the epoch that first marked deep. The copy-verified record's fold calls it.
    pub fn record_copy(&mut self, f: FileRef, t: Tier, c: DeepCopy, epoch: u64) {
        if let Some(e) = self.files.get_mut(&f) {
            e.deep = Some(c);
            e.verified.insert(t);
            if t == Tier::Deep {
                e.deep_verified_at.get_or_insert(epoch);
            }
        }
    }

    /// Whether any file has a deep copy or a restore record is held: the store has had a backup (backup-81d 3.3,
    /// Q-10246).
    pub fn has_backup(&self) -> bool {
        !self.restores.is_empty() || self.files.values().any(|e| e.deep.is_some())
    }

    /// The restore records, in order.
    pub fn restores(&self) -> &[RestoreRecord] {
        &self.restores
    }

    /// The cause a recorded loss gives, if a loss holds `p`.
    pub fn cause_at(&self, p: RecordPosition) -> Option<LossCause> {
        self.loss_holding(p)
            .and_then(|l| l.log.as_ref())
            .map(|r| r.cause)
    }
}

fn restore_of(b: &Body) -> Result<RestoreRecord, CatalogueError> {
    RestoreRecord::from_body(b)
        .unwrap_or(Err(RecordError::Invalid("not a restore record")))
        .map_err(CatalogueError::Restore)
}

fn entry(d: &FileDescription, published: Option<u64>) -> FileEntry {
    FileEntry {
        description: d.clone(),
        published,
        retired: None,
        tier: Tier::Hot,
        verified: BTreeSet::new(),
        deep: None,
        deep_verified_at: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desc::FileClass;
    use crate::record::AckedLoss;
    use kvik_log::manifest::LostRange;

    fn segment(file_id: u64) -> FileDescription {
        FileDescription {
            kind: kind::LOG_SEGMENT,
            class: FileClass::None,
            generation: 0,
            file_id,
            range: Some(((0, 1), (0, 9))),
            hash: [3; 32],
            inputs: Vec::new(),
        }
    }

    #[test]
    fn record_copy_sets_the_deep_copy_and_marks_the_tier_verified() {
        let mut c = Catalogue::new();
        c.apply(&Record::new(2, 0, 0, Body::Sealed(vec![segment(1)])))
            .unwrap();
        let f = segment(1).file_ref();
        assert_eq!(c.file(f).unwrap().deep, None);
        let copy = DeepCopy {
            size: 100,
            sha256: [4; 32],
        };
        c.record_copy(f, Tier::Deep, copy.clone(), 3);
        c.record_copy(f, Tier::Deep, copy.clone(), 4);
        let e = c.file(f).unwrap();
        assert_eq!(e.deep, Some(copy.clone()));
        assert!(e.verified.contains(&Tier::Deep));
        assert_eq!(e.deep_verified_at, Some(3));
        let absent = segment(2).file_ref();
        c.record_copy(absent, Tier::Deep, copy, 5);
        assert!(c.file(absent).is_none());
    }

    fn copy(file_id: u64, carried: bool, epoch: u64) -> Record {
        let c = CopyVerified {
            file: segment(file_id),
            tier: Tier::Deep,
            copy: DeepCopy {
                size: 10 + file_id,
                sha256: [file_id as u8; 32],
            },
        };
        let mut r = Record::new(epoch, 0, 0, c.to_body());
        r.old_epoch = carried.then_some(epoch - 1);
        r
    }

    #[test]
    fn a_copy_verified_record_sets_the_copy_and_marks_deep_verified() {
        let c = Catalogue::replay(&[
            Record::new(2, 0, 0, Body::Sealed(vec![segment(1)])),
            copy(1, false, 3),
        ])
        .unwrap();
        let e = c.file(segment(1).file_ref()).unwrap();
        assert_eq!(e.deep.as_ref().map(|d| d.size), Some(11));
        assert!(e.verified.contains(&Tier::Deep));
        assert_eq!(e.deep_verified_at, Some(3));
    }

    #[test]
    fn q280_a_carried_copy_verified_record_sets_the_copy_but_no_verified_mark() {
        let rebuild = Record::new(10, 0, 0, Body::Rebuild(Rebuild::default()));
        let mut sealed = Record::new(11, 0, 0, Body::Sealed(vec![segment(1)]));
        sealed.old_epoch = Some(2);
        let c = Catalogue::replay(&[rebuild, sealed, copy(1, true, 12)]).unwrap();
        let e = c.file(segment(1).file_ref()).unwrap();
        assert_eq!(e.deep.as_ref().map(|d| d.size), Some(11));
        assert!(e.verified.is_empty());
        assert_eq!(e.deep_verified_at, None);
        let mut c = c;
        c.apply(&copy(1, false, 13)).unwrap();
        let e = c.file(segment(1).file_ref()).unwrap();
        assert!(e.verified.contains(&Tier::Deep));
        assert_eq!(e.deep_verified_at, Some(13));
    }

    #[test]
    fn a_rebuild_record_clears_verified_but_keeps_the_copy() {
        let mut c = Catalogue::replay(&[
            Record::new(2, 0, 0, Body::Sealed(vec![segment(1)])),
            copy(1, false, 3),
        ])
        .unwrap();
        c.apply(&Record::new(4, 0, 0, Body::Rebuild(Rebuild::default())))
            .unwrap();
        let e = c.file(segment(1).file_ref()).unwrap();
        assert!(e.verified.is_empty());
        assert!(e.deep.is_some());
        assert_eq!(e.deep_verified_at, None);
        c.apply(&copy(1, false, 5)).unwrap();
        assert_eq!(
            c.file(segment(1).file_ref()).unwrap().deep_verified_at,
            Some(5)
        );
    }

    #[test]
    fn q281_a_copy_verified_record_describing_a_file_otherwise_is_refused() {
        let mut c =
            Catalogue::replay(&[Record::new(2, 0, 0, Body::Sealed(vec![segment(1)]))]).unwrap();
        let mut other = segment(1);
        other.hash = [9; 32];
        let r = Record::new(
            3,
            0,
            0,
            CopyVerified {
                file: other,
                tier: Tier::Deep,
                copy: DeepCopy {
                    size: 1,
                    sha256: [0; 32],
                },
            }
            .to_body(),
        );
        assert_eq!(
            c.apply(&r),
            Err(CatalogueError::Conflict(segment(1).file_ref()))
        );
        assert!(c.file(segment(1).file_ref()).unwrap().deep.is_none());
    }

    fn lost(identity: RecordPosition, last: RecordPosition) -> LostRange {
        LostRange {
            positions: None,
            identity,
            first: identity,
            last,
            file_id: 1,
            offset: 0,
            length: 10,
            cause: LossCause::Corruption,
            boot_id: [1; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
        }
    }

    fn restore_record() -> RestoreRecord {
        use crate::restore::RestoredFile;
        use kvik_log::mark::ResetStamp;
        RestoreRecord {
            file_losses: Vec::new(),
            file_loss_acks: Vec::new(),
            generation: 1,
            stamp: ResetStamp {
                sequence: 1,
                nonce: 7,
            },
            source_generation: 0,
            restored_end: (0, 9),
            carried_ends: Vec::new(),
            losses: vec![lost((0, 4), (0, 5))],
            acknowledgements: vec![AckedLoss {
                identity: (0, 4),
                first: (0, 4),
                last: (0, 5),
            }],
            entry_losses: Vec::new(),
            files: vec![RestoredFile {
                description: segment(1),
                tier: Tier::Hot,
                copy: DeepCopy {
                    size: 50,
                    sha256: [6; 32],
                },
            }],
            drill: false,
        }
    }

    #[test]
    fn a_restore_record_with_no_files_alone_is_a_backup() {
        assert!(!Catalogue::default().has_backup());
        let mut rr = restore_record();
        rr.files.clear();
        let c = Catalogue::replay(&[Record::new(1, 1, 0, rr.to_body())]).unwrap();
        assert!(c.files().all(|e| e.deep.is_none()));
        assert!(c.has_backup());
    }

    #[test]
    fn a_restore_record_enters_its_files_copies_losses_and_acknowledgements() {
        let rr = restore_record();
        let c = Catalogue::replay(&[Record::new(1, 1, 0, rr.to_body())]).unwrap();
        assert_eq!(c.restores(), std::slice::from_ref(&rr));
        let e = c.file(segment(1).file_ref()).unwrap();
        assert_eq!(e.published, Some(1));
        assert_eq!(e.tier, Tier::Hot);
        assert_eq!(e.deep, Some(rr.files[0].copy.clone()));
        assert!(e.verified.contains(&Tier::Deep));
        assert_eq!(e.deep_verified_at, Some(1));
        let l = c.loss((0, 4)).unwrap();
        assert_eq!(l.log.as_ref(), Some(&rr.losses[0]));
        assert!(l.acknowledged);
        assert_eq!(c.generation(), 1);
    }

    #[test]
    fn a_carried_restore_record_gives_copies_but_no_verified_mark() {
        let rr = restore_record();
        let carried = Record {
            old_epoch: Some(1),
            ..Record::new(2, 1, 0, rr.to_body())
        };
        let c = Catalogue::replay(&[
            Record::new(1, 1, 0, Body::Rebuild(Rebuild::default())),
            carried,
        ])
        .unwrap();
        let e = c.file(segment(1).file_ref()).unwrap();
        assert_eq!(e.deep, Some(rr.files[0].copy.clone()));
        assert!(e.verified.is_empty());
        assert_eq!(e.deep_verified_at, None);
        assert_eq!(c.restores().len(), 1);
    }

    #[test]
    fn a_restore_record_of_another_generation_or_a_second_one_is_refused() {
        let rr = restore_record();
        let mut c = Catalogue::new();
        assert!(matches!(
            c.apply(&Record::new(1, 2, 0, rr.to_body())),
            Err(CatalogueError::Restore(RecordError::Invalid(_)))
        ));
        c.apply(&Record::new(1, 1, 0, rr.to_body())).unwrap();
        assert!(matches!(
            c.apply(&Record::new(2, 1, 0, rr.to_body())),
            Err(CatalogueError::Restore(RecordError::Invalid(_)))
        ));
        let carried = Record {
            old_epoch: Some(1),
            ..Record::new(2, 1, 0, rr.to_body())
        };
        c.apply(&carried).unwrap();
    }

    #[test]
    fn a_restore_record_that_does_not_decode_or_contradicts_is_refused_and_changes_nothing() {
        let mut c = Catalogue::new();
        let bad = Body::Other {
            record_type: record_type::RESTORE,
            skippable: false,
            fields: vec![(1, vec![0; 12])],
        };
        assert!(matches!(
            c.apply(&Record::new(1, 1, 0, bad)),
            Err(CatalogueError::Restore(RecordError::Invalid(_)))
        ));
        let mut other = segment(1);
        other.hash = [9; 32];
        c.apply(&Record::new(1, 1, 0, Body::Sealed(vec![other])))
            .unwrap();
        let before = c.clone();
        assert_eq!(
            c.apply(&Record::new(2, 1, 0, restore_record().to_body())),
            Err(CatalogueError::Conflict(segment(1).file_ref()))
        );
        assert_eq!(c, before);
    }
}
