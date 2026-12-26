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

mod bucket;
mod cold;
mod loss;
mod relist;
mod restate;
mod withdrawn;
use cold::check_gone;

pub use loss::{Closing, LogRecord, Loss, LostFile};
pub use relist::RestoredLoss;

use crate::corruption::Corruption;
use crate::desc::{FileDescription, FileRef, kind};
use crate::layout::CompactedLayout;
use crate::quarantine::Quarantine;
use crate::record::{Body, Rebuild, Record, RecordError, record_type};
use crate::residence::Residence;
use crate::restore::RestoreRecord;
use crate::tier::{CopyVerified, DeepCopy, TierGone};
use crate::withdrawn::SegmentWithdrawn;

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
    /// The epoch of the record that withdrew it, a log segment whose every position recorded losses hold (`0x2B`).
    pub withdrawn: Option<u64>,
    /// Where it is: published or listed on hot, moved by a residence record (`0x29` values 2 and 3).
    pub tier: Tier,
    /// The tiers where a copy is verified; cold stays marked while the file resides there (Q-10002). A rebuild record
    /// clears every mark (`spec.md` §7: a rebuilt manifest takes no file as verified in another tier until it is
    /// verified there again).
    pub verified: BTreeSet<Tier>,
    /// Its copy in the deep tier, from a copy-verified record (`0x27`); kept by a rebuild record, which clears only
    /// `verified` (Q-280).
    pub deep: Option<DeepCopy>,
    /// How often a rebuild in place restated it (`0x24` outcome 6); 0 at listing, and it never falls (IG-14).
    pub restatement: u32,
    /// The epoch of the fresh copy-verified or restore record that marked it verified in deep; cleared with
    /// `verified` (backup design 3.3, Q-10242). In memory only.
    pub deep_verified_at: Option<u64>,
}

impl FileEntry {
    /// Whether the file is listed at `epoch`: published at or before it (or by no record of this manifest), and
    /// neither retired nor withdrawn at or before it.
    pub fn live_at(&self, epoch: u64) -> bool {
        self.published.is_none_or(|p| p <= epoch)
            && self.retired.is_none_or(|r| r > epoch)
            && self.withdrawn.is_none_or(|w| w > epoch)
    }

    /// Whether it is live after the last record.
    pub fn is_live(&self) -> bool {
        self.retired.is_none() && self.withdrawn.is_none()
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
    /// A rebuild in place (`0x24` outcome 6) that the entry it restates does not allow (self-repair A2.4).
    #[error("rebuild in place of {file:?}: {why}")]
    Restated {
        /// The file.
        file: FileRef,
        /// Why.
        why: &'static str,
    },
    /// A segment-withdrawn record (`0x2B`) that its segment does not allow, or a later record naming that segment.
    #[error("withdrawal of {file:?}: {why}")]
    Withdrawn {
        /// The file.
        file: FileRef,
        /// Why.
        why: &'static str,
    },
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
    /// A local tier record (`0x27` tier 2, `0x29` values 2 and 3, `0x2A`) that the files it names, or its own
    /// epoch, do not allow (`spec.md` §8 Residence; Q-10002).
    #[error("tier record naming {file:?}: {why}")]
    Tier {
        /// The file, where the refusal is about one.
        file: Option<FileRef>,
        /// Why.
        why: &'static str,
    },
}

/// The fold of a manifest's records.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalogue {
    files: BTreeMap<FileRef, FileEntry>,
    /// Every input a file's description names, with that file; written by [`Catalogue::enter`] alone.
    named_by: BTreeSet<(FileRef, FileRef)>,
    losses: BTreeMap<RecordPosition, Loss>,
    /// Acknowledged ranges by identity, also for losses not yet recorded (`spec.md` §8 Acknowledging a loss).
    acks: BTreeMap<RecordPosition, Vec<loss::Closing>>,
    rebuilds: BTreeMap<u64, RebuildEntry>,
    rebuild_acks: BTreeSet<u64>,
    floors: BTreeMap<u8, u64>,
    restores: Vec<RestoreRecord>,
    /// The identities of losses only a restore record names.
    carried_losses: BTreeSet<RecordPosition>,
    /// Publish record field 3 of each compacted file that has one (Q-1850).
    layouts: BTreeMap<FileRef, CompactedLayout>,
    /// Log segments a residence record (`0x29`) names, with that record's epoch.
    released: BTreeMap<FileRef, u64>,
    /// The latest move of each moved file (Q-10161).
    placed: BTreeMap<FileRef, cold::Placed>,
    /// The identity epoch of the copy record that last marked a file verified in a tier, fresh records only.
    marked: BTreeMap<(FileRef, Tier), u64>,
    /// TIER GONE records by identity epoch.
    gone: BTreeMap<u64, TierGone>,
    /// Files with an uncleared finding, with the latest such quarantine record's epoch.
    quarantined: BTreeMap<FileRef, u64>,
    /// Every quarantine record's finding, by file: the record's identity epoch.
    findings: loss::Findings,
    /// Each quarantine record's reason, by its identity epoch.
    finding_reasons: BTreeMap<u64, crate::quarantine::Reason>,
    /// Corruptions an acknowledgement names seen (`0x24` field 5).
    seen: BTreeSet<Corruption>,
    /// File findings an outcome 4 acknowledgement read back clean.
    cleared: BTreeSet<Corruption>,
    /// The highest identity epoch that settles a file's findings about its copy in the bucket (Q-12777).
    bucket_settled: BTreeMap<FileRef, u64>,
    /// The wall time of each quarantine and lost-range record, by epoch: when its corruption was found.
    found_at: BTreeMap<u64, i64>,
    /// Publish field `0x8001` by `(generation, file_id)`: never removed, as it is a fact about the segment.
    left_out: BTreeMap<(u32, u64), u64>,
    /// Listings of files a loss names (Q-12876).
    relisted: relist::Relisted,
    last_epoch: u64,
    generation: u32,
    /// Set only inside a replay, which refreshes the losses' states once at the end.
    defer_acks: bool,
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
        c.defer_acks = true;
        for r in records {
            c.apply(r)?;
        }
        c.defer_acks = false;
        c.refresh_acks();
        Ok(c)
    }

    /// The fold of a damaged image's valid records (`spec.md` §7): an `0x8001` entry may name a segment no valid
    /// record lists, its `0x22` being among the corrupt ones; the rebuild's restated records are folded in full.
    pub fn replay_valid<'a>(
        records: impl IntoIterator<Item = &'a Record>,
    ) -> Result<Self, CatalogueError> {
        let mut c = Self::new();
        c.defer_acks = true;
        for r in records {
            c.apply_as(r, true)?;
        }
        c.defer_acks = false;
        c.refresh_acks();
        Ok(c)
    }

    /// Applies one of a damaged image's valid records, as [`Catalogue::replay_valid`] does.
    pub(crate) fn apply_valid(&mut self, r: &Record) -> Result<(), CatalogueError> {
        self.apply_as(r, true)
    }

    /// Whether [`Catalogue::apply`] would accept `r`, without applying it.
    pub fn check(&self, r: &Record) -> Result<(), CatalogueError> {
        self.check_as(r, false)
    }

    fn check_as(&self, r: &Record, unlisted_ok: bool) -> Result<(), CatalogueError> {
        if r.epoch <= self.last_epoch {
            return Err(CatalogueError::EpochNotAbove {
                epoch: r.epoch,
                last: self.last_epoch,
            });
        }
        let trusted = unlisted_ok || r.old_epoch.is_some();
        if !trusted {
            self.check_none_withdrawn(&r.body)?;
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
                        || !self.left_out_fits(e, unlisted_ok)
                }) {
                    return Err(CatalogueError::Conflict(FileRef {
                        kind: kind::LOG_SEGMENT,
                        file_id: e.file_id,
                    }));
                }
                self.check_publish(
                    &p.published,
                    &p.retired,
                    p.retired.is_empty().then_some(trusted),
                )
            }
            Body::Sealed(s) => self.check_publish(s, &[], None),
            Body::Acknowledgement(a) => match &a.restated {
                Some(rs) if self.is_withdrawn(rs.description.file_ref()) => {
                    self.check_described(&rs.description)
                }
                Some(rs) => self.check_restated(rs, unlisted_ok),
                None => Ok(()),
            },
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
                self.check_publish(&listed, &[], None)
            }
            Body::Other { .. } => {
                if let Some(Ok(c)) = CopyVerified::from_body(&r.body) {
                    return if self.is_withdrawn(c.file.file_ref()) {
                        self.check_described(&c.file)
                    } else {
                        self.check_copy(&c)
                    };
                }
                if let Some(Ok(q)) = Quarantine::from_body(&r.body) {
                    return self.check_described(&q.file);
                }
                if let Some(Ok(g)) = TierGone::from_body(&r.body) {
                    return check_gone(r, &g);
                }
                if let Some(Ok(w)) = SegmentWithdrawn::from_body(&r.body) {
                    return self.check_withdrawn(&w, trusted);
                }
                match Residence::from_body(&r.body) {
                    Some(Ok(v)) => self.check_residence(r, &v),
                    _ => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }

    /// Applies one record. On an error nothing changes.
    pub fn apply(&mut self, r: &Record) -> Result<(), CatalogueError> {
        self.apply_as(r, false)
    }

    fn apply_as(&mut self, r: &Record, unlisted_ok: bool) -> Result<(), CatalogueError> {
        self.check_as(r, unlisted_ok)?;
        if matches!(r.body, Body::LostRange(_) | Body::Rebuild(_))
            || matches!(
                &r.body,
                Body::Other {
                    record_type: record_type::QUARANTINE | record_type::TIER_GONE,
                    ..
                }
            )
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
                self.apply_restore(r.epoch, r.written_at, rr, r.old_epoch.is_some());
            }
            Body::Other { .. } => {
                if let Some(Ok(c)) = CopyVerified::from_body(&r.body) {
                    if r.old_epoch.is_none() {
                        self.marked.insert((c.file.file_ref(), c.tier), r.epoch);
                    }
                    let (f, t) = (c.file.file_ref(), c.tier);
                    self.apply_copy(r.epoch, c, r.old_epoch.is_some());
                    if t == Tier::Deep {
                        self.settle_bucket(f, r.identity_epoch());
                    }
                }
                if let Some(Ok(q)) = Quarantine::from_body(&r.body) {
                    self.record_finding(q.file.file_ref(), r.identity_epoch(), q.reason);
                    self.unverify_deep(q.file.file_ref(), r.identity_epoch(), q.reason);
                }
                if let Some(Ok(v)) = Residence::from_body(&r.body) {
                    self.apply_residence(r, &v);
                }
                if let Some(Ok(g)) = TierGone::from_body(&r.body) {
                    self.apply_gone(r.identity_epoch(), &g);
                }
                if let Some(Ok(w)) = SegmentWithdrawn::from_body(&r.body) {
                    self.apply_withdrawn(r.epoch, &w);
                }
            }
            Body::Publish(p) => {
                self.apply_listing(r.epoch, p, unlisted_ok || r.old_epoch.is_some());
                for e in &p.left_out {
                    self.left_out.insert((e.generation, e.file_id), e.positions);
                }
                for l in &p.layouts {
                    self.layouts
                        .entry(l.file_ref())
                        .or_insert_with(|| l.clone());
                }
                for d in &p.published {
                    let t = self.placed_tier(d.file_ref());
                    self.enter(d, Some(r.epoch), t);
                }
                for d in &p.retired {
                    let t = self.placed_tier(d.file_ref());
                    let e = self.enter(d, None, t);
                    e.retired.get_or_insert(r.epoch);
                }
            }
            Body::Sealed(s) => {
                for d in s {
                    let t = self.placed_tier(d.file_ref());
                    self.enter(d, Some(r.epoch), t);
                }
            }
            Body::LostRange(l) => self.record_loss(r.epoch, r.identity_epoch(), r.written_at, l),
            Body::Acknowledgement(a) => {
                self.apply_ack(r.epoch, a);
                if let Some(rs) = &a.restated {
                    self.apply_restated(rs);
                }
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
        if unlisted_ok || r.old_epoch.is_some() {
            self.strip_named(&r.body);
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

    /// The entry of the file `d` describes, made if no record named it before.
    fn enter(&mut self, d: &FileDescription, published: Option<u64>, tier: Tier) -> &mut FileEntry {
        self.named_by
            .extend(d.inputs.iter().map(|i| (*i, d.file_ref())));
        self.files
            .entry(d.file_ref())
            .or_insert_with(|| entry(d, published, tier))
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

    /// Checks a record that publishes `published` and retires `retired`; `relist` is whether a listing of a file again is
    /// trusted, `None` where the record cannot be one.
    fn check_publish(
        &self,
        published: &[FileDescription],
        retired: &[FileDescription],
        relist: Option<bool>,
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
                && !relist.is_some_and(|t| self.may_relist(d, t))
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
        // A trusted listing retires its inputs itself.
        for d in published
            .iter()
            .filter(|d| d.kind == kind::COMPACTED)
            .filter(|d| relist != Some(true) || !self.lists_again(d))
        {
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
        for d in published.iter().filter(|d| d.kind == kind::COMPACTED) {
            let f = d.file_ref();
            if let Some(o) = self.naming(f).find(|o| {
                !retiring.contains(o) && self.files.get(o).is_some_and(FileEntry::is_live)
            }) {
                return Err(CatalogueError::InputStillLive {
                    output: o,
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

    /// The files whose descriptions name `f` as an input, live or retired, in order.
    pub fn naming(&self, f: FileRef) -> impl Iterator<Item = FileRef> + '_ {
        self.named_by
            .range((f, FileRef::LEAST)..=(f, FileRef::GREATEST))
            .map(|(_, by)| *by)
    }

    /// Every input of kind `k` with each file naming it, in order.
    pub(crate) fn inputs_of_kind(
        &self,
        k: u8,
    ) -> impl DoubleEndedIterator<Item = (FileRef, FileRef)> {
        let (first, last) = ids_of(k);
        self.named_by
            .range((first, FileRef::LEAST)..=(last, FileRef::GREATEST))
            .copied()
    }

    /// Every file a record names, by identity.
    pub fn files(&self) -> impl Iterator<Item = &FileEntry> {
        self.files.values()
    }

    /// Q-9750: an entry names a known segment of its own generation and fewer positions than its span; with
    /// `unlisted_ok`, a segment no record lists passes.
    fn left_out_fits(&self, e: &crate::record::LeftOut, unlisted_ok: bool) -> bool {
        let f = FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: e.file_id,
        };
        let Some(s) = self.file(f) else {
            return unlisted_ok;
        };
        let d = &s.description;
        d.generation == e.generation
            && d.range.is_some_and(|(a, b)| {
                a.0 == b.0 && b.1.checked_sub(a.1).is_some_and(|span| e.positions <= span)
            })
    }

    /// One file.
    pub fn file(&self, f: FileRef) -> Option<&FileEntry> {
        self.files.get(&f)
    }

    /// Files with an open finding of any reason, each with the latest one's epoch (`spec.md` §8 Corrupt block).
    pub fn quarantined(&self) -> &BTreeMap<FileRef, u64> {
        &self.quarantined
    }

    /// The log segments residence records name, each with the epoch of the first record naming it.
    pub fn released(&self) -> &BTreeMap<FileRef, u64> {
        &self.released
    }

    /// The epoch in this manifest of the latest move (`0x29` value 2 or 3) of `f`, by which leases and irreversibility
    /// are judged: a rebuilt manifest gives a carried move a new one.
    pub fn moved_at(&self, f: FileRef) -> Option<u64> {
        self.placed.get(&f).map(|p| p.epoch)
    }

    /// The files listed at `epoch`, for a reader that took it.
    pub fn at_epoch(&self, epoch: u64) -> Vec<&FileEntry> {
        self.files
            .values()
            .filter(|e| e.live_at(epoch) && !self.absent_at(e.description.file_ref(), epoch))
            .collect()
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
            .flat_map(|(id, v)| v.iter().map(move |c| (*id, c.first, c.last)))
    }

    /// Every field-1 entry by identity, in record order (`format.md` A.14 `0x24`).
    pub fn closings(&self) -> impl Iterator<Item = (RecordPosition, &loss::Closing)> + '_ {
        self.acks
            .iter()
            .flat_map(|(id, v)| v.iter().map(move |c| (*id, c)))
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

    /// Every log segment compactions left positions out of, as `(generation, file_id)`, with how many.
    pub fn left_out_segments(&self) -> impl Iterator<Item = ((u32, u64), u64)> + '_ {
        self.left_out.iter().map(|(s, n)| (*s, *n))
    }

    /// The wall time of the quarantine, lost-range or rebuild record of identity epoch `epoch`.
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
        let (first, last) = ids_of(k);
        let listed = self.files.range(first..=last).next_back();
        let input = self.inputs_of_kind(k).next_back();
        let named = listed
            .map(|(f, _)| f.file_id)
            .into_iter()
            .chain(input.map(|(i, _)| i.file_id));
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

fn ids_of(kind: u8) -> (FileRef, FileRef) {
    (
        FileRef { kind, file_id: 0 },
        FileRef {
            kind,
            file_id: u64::MAX,
        },
    )
}

fn restore_of(b: &Body) -> Result<RestoreRecord, CatalogueError> {
    RestoreRecord::from_body(b)
        .unwrap_or(Err(RecordError::Invalid("not a restore record")))
        .map_err(CatalogueError::Restore)
}

fn entry(d: &FileDescription, published: Option<u64>, tier: Tier) -> FileEntry {
    FileEntry {
        description: d.clone(),
        published,
        retired: None,
        withdrawn: None,
        tier,
        verified: BTreeSet::new(),
        deep: None,
        restatement: 0,
        deep_verified_at: None,
    }
}

#[cfg(test)]
mod tests;
