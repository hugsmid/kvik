//! Sealed-segment records (`0x22`) from the running store (chunk track design 4.1 C1b; `format.md` A.14): the log's
//! own descriptions of segments it sealed, and of sealed segments no record listed at the start, appended on
//! `kvik-maint` through the store's manifest so that the listed segments of each generation stay a prefix of its
//! sealed segments (invariant L-1).

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::record::Body;
use kvik_log::fs::{DirEntry, Fs};
use kvik_log::name::SegmentName;
use kvik_log::segment::SealedFile;
use kvik_log::writer::share::{Background, Next};
use kvik_log::writer::{Clock, Reason, Watch};

use super::super::lock;
use super::unlisted::Unlisted;
use super::{Busy, DriveError, Driver, Slot};
use crate::durable::compact::job::Reports;

/// Descriptions in one record at most: a record stays far below the block limit during a catch-up (Q-3641).
pub(crate) const PER_RECORD: usize = 1024;

#[cfg(test)]
thread_local! {
    /// Cleared by a test that writes sealed-segment records itself: a store opened on this thread lists nothing.
    pub(crate) static LISTS: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Whether a store opened on this thread lists sealed segments when its manifest writer opens.
pub(crate) fn lists() -> bool {
    #[cfg(test)]
    return LISTS.get();
    #[cfg(not(test))]
    true
}

/// What the lister needs once the log runs.
pub(crate) struct Ctx {
    /// The store's manifest.
    pub(crate) slot: Arc<Slot>,
    /// The log, for its descriptions and synced mark.
    pub(crate) watch: Watch,
}

/// Set once the log has started; the lister is idle until then.
pub(crate) type Handle = Arc<OnceLock<Ctx>>;

/// The damaged segments that hold back the listing, as `(generation, file_id)`: at most the lowest unlisted one of each
/// generation, for the examination to describe as it stands (`docs/spec.md` §8 Corrupt block).
#[derive(Debug, Default)]
pub(crate) struct Blocks(Mutex<Blocked>);

#[derive(Debug, Default)]
struct Blocked {
    named: BTreeSet<(u32, u64)>,
    /// Segments taken out because a record lists them: a change wakes the lister.
    listed: u64,
}

impl Blocks {
    fn lock(&self) -> MutexGuard<'_, Blocked> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The segments named, ascending.
    pub(crate) fn named(&self) -> Vec<(u32, u64)> {
        self.lock().named.iter().copied().collect()
    }

    /// Replaces the segments named; call with the slot driven, so that none listed since is named again.
    pub(crate) fn publish(&self, named: BTreeSet<(u32, u64)>) {
        self.lock().named = named;
    }

    /// Takes out a segment that a record lists; call with the slot driven.
    pub(crate) fn listed(&self, segment: (u32, u64)) {
        let mut b = self.lock();
        if b.named.remove(&segment) {
            b.listed += 1;
        }
    }
}

/// What the lister last looked for a block with: only a change has it look again.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Look {
    /// The segments whose check failed, less those the writer has still to act on.
    damaged: BTreeSet<u64>,
    /// [`Blocked::listed`].
    listed: u64,
}

/// The segments whose check failed. One that could not be read ([`Reason::SegmentUnreadable`]) is waited for and holds
/// nothing back for good.
fn failed(reasons: Vec<Reason>, way: impl FnOnce() -> BTreeSet<u64>) -> BTreeSet<u64> {
    let of = |r| match r {
        Reason::SegmentDamaged { file_id } => Some(file_id),
        _ => None,
    };
    let mut damaged: BTreeSet<u64> = reasons.into_iter().filter_map(of).collect();
    if !damaged.is_empty() {
        let way = way();
        damaged.retain(|f| !way.contains(f));
    }
    damaged
}

/// The first segment without a description in each generation, where it is one of `damaged` and nothing below it is
/// unlisted: what lies above a segment still to be listed is not judged.
fn blocked(u: &Unlisted, damaged: &BTreeSet<u64>) -> BTreeSet<(u32, u64)> {
    let lowest = |g| u.files.range((g, 0)..).next();
    let first = u.first.iter().map(|(&g, &(id, _))| (g, id));
    first
        .filter(|s| damaged.contains(&s.1) && lowest(s.0) == Some(s))
        .collect()
}

/// The description a sealed-segment record carries for `f` (`format.md` A.14, kind 1).
pub(crate) fn description(f: &SealedFile) -> FileDescription {
    let g = f.id.generation;
    FileDescription {
        kind: kind::LOG_SEGMENT,
        class: FileClass::None,
        generation: g,
        file_id: f.id.file_id,
        range: f.sequences.map(|(a, b)| ((g, a), (g, b))),
        hash: f.sha256,
        inputs: Vec::new(),
    }
}

/// The sealed files of a log directory as `(generation, file_id)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Sealed {
    /// The log's segments.
    pub(crate) kept: BTreeSet<(u32, u64)>,
    /// Identical copies of a segment under a further name: no part of the log, and never deleted (format.md A.12).
    pub(crate) strays: BTreeSet<(u32, u64)>,
}

/// The sealed files in the log of the store in `dir`: what the lister, the planner, settle and health all see
/// (format.md A.12, Q-4201).
pub(crate) fn sealed_in_log(fs: &dyn Fs, dir: &Path, store_id: [u8; 16]) -> io::Result<Sealed> {
    let manifest = fs
        .open(
            &dir.join(kvik_log::store::MANIFEST),
            kvik_log::fs::OpenMode::Read,
        )
        .and_then(|f| kvik_log::manifest::read_open(&*f));
    let listed = match manifest {
        Ok(b) => kvik_log::manifest::read_manifest(&b, &store_id)
            .map(|m| listed_unreleased(&b, &m))
            .unwrap_or_default(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeSet::new(),
        Err(e) => return Err(e),
    };
    sealed_in_log_listed(fs, dir, store_id, &listed)
}

/// The segments `m` lists and no record releases: a copy may lie under a released segment's name (format.md A.12).
pub(crate) fn listed_unreleased(
    bytes: &[u8],
    m: &kvik_log::manifest::ManifestRead,
) -> BTreeSet<(u32, u64)> {
    let mut listed = kvik_log::manifest::listed_segments(bytes, m);
    for released in kvik_log::manifest::released_segments(bytes, m) {
        listed.remove(&released);
    }
    listed
}

/// [`sealed_in_log`] for a caller that has read the listed, unreleased segments itself.
pub(crate) fn sealed_in_log_listed(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    listed: &BTreeSet<(u32, u64)>,
) -> io::Result<Sealed> {
    let entries = fs.read_dir(&dir.join(kvik_log::store::LOG_DIR))?;
    let named = sealed_names(dir, entries);
    split(fs, dir, store_id, listed, &named).map_err(io::Error::other)
}

/// The log's sealed segments among `entries` of its directory, by the catalogue. A misnamed file, which refuses the
/// next start, counts as a segment and fails nothing here, but under a released name: what lies there is not the
/// segment that was released.
pub(crate) fn sealed_by_catalogue(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    c: &Catalogue,
    entries: Vec<DirEntry>,
) -> BTreeSet<(u32, u64)> {
    let released = |g: u32, file_id: u64| {
        let f = FileRef {
            kind: kind::LOG_SEGMENT,
            file_id,
        };
        c.released().contains_key(&f) && c.file(f).is_some_and(|e| e.description.generation == g)
    };
    let listed = c
        .files()
        .map(|e| &e.description)
        .filter(|d| d.kind == kind::LOG_SEGMENT && !released(d.generation, d.file_id))
        .map(|d| (d.generation, d.file_id))
        .collect();
    let named = sealed_names(dir, entries);
    let kept = split(fs, dir, store_id, &listed, &named).map(|s| s.kept);
    let refused = kept.is_err();
    let mut kept = kept.unwrap_or_else(|_| keys(&named));
    kept.retain(|&(generation, file_id)| {
        let n = SegmentName {
            generation,
            file_id,
            sealed: true,
        };
        let log = dir.join(kvik_log::store::LOG_DIR);
        !(released(generation, file_id)
            && kvik_log::sealed_check::names_another(fs, &log.join(n.to_string()), &n))
            && !(refused
                && !listed.contains(&(generation, file_id))
                && kvik_log::sealed_check::is_stray(fs, &log, &n))
    });
    kept
}

/// The sealed segments `entries` of the log directory name, in order, with their paths and lengths.
fn sealed_names(dir: &Path, entries: Vec<DirEntry>) -> Vec<(SegmentName, PathBuf, u64)> {
    let log = dir.join(kvik_log::store::LOG_DIR);
    let mut sealed: Vec<(SegmentName, PathBuf, u64)> = entries
        .into_iter()
        .filter(|e| !kvik_log::fs::is_side_name(&e.name))
        .filter_map(|e| {
            // Length 0: gone when examined; a sealed segment is never empty (Q-7096).
            SegmentName::parse(&e.name)
                .filter(|n| n.sealed && e.len > 0)
                .map(|n| (n, log.join(&e.name), e.len))
        })
        .collect();
    sealed.sort();
    sealed
}

fn keys(sealed: &[(SegmentName, PathBuf, u64)]) -> BTreeSet<(u32, u64)> {
    sealed
        .iter()
        .map(|(n, _, _)| (n.generation, n.file_id))
        .collect()
}

fn split(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    listed: &BTreeSet<(u32, u64)>,
    sealed: &[(SegmentName, PathBuf, u64)],
) -> Result<Sealed, kvik_log::store::StoreError> {
    let unlisted: Vec<(SegmentName, u64)> = sealed
        .iter()
        .filter(|(n, _, _)| !listed.contains(&(n.generation, n.file_id)))
        .map(|(n, _, len)| (*n, *len))
        .collect();
    let all = keys(sealed);
    let less = |strays: &BTreeSet<(u32, u64)>| Sealed {
        kept: all.difference(strays).copied().collect(),
        strays: strays.clone(),
    };
    // Sealed files never change, so the same names and lengths give the same strays.
    let key = (dir.to_path_buf(), store_id, unlisted);
    let memo = SEALED_MEMO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((k, strays)) = memo.as_ref()
        && *k == key
    {
        return Ok(less(strays));
    }
    drop(memo);
    let named: Vec<(SegmentName, PathBuf)> =
        sealed.iter().map(|(n, p, _)| (*n, p.clone())).collect();
    let check = kvik_log::sealed_check::check_sealed(fs, store_id, &named, |n| {
        !listed.contains(&(n.generation, n.file_id))
    })?;
    let strays: BTreeSet<(u32, u64)> = named
        .iter()
        .filter(|(n, _)| !check.keeps(n))
        .map(|(n, _)| (n.generation, n.file_id))
        .collect();
    let out = less(&strays);
    *SEALED_MEMO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((key, strays));
    Ok(out)
}

type SealedKey = (PathBuf, [u8; 16], Vec<(SegmentName, u64)>);
type SealedMemo = Option<(SealedKey, BTreeSet<(u32, u64)>)>;

static SEALED_MEMO: std::sync::Mutex<SealedMemo> = std::sync::Mutex::new(None);

/// The pending descriptions that may be listed now, ascending by id: in each generation, only while every sealed
/// segment below is listed or listed with them (L-1). `sealed` is every sealed segment as `(generation, file_id)`.
pub(crate) fn appendable(
    pending: &BTreeMap<u64, FileDescription>,
    sealed: &BTreeSet<(u32, u64)>,
    listed: impl Fn(u64) -> bool,
) -> Vec<FileDescription> {
    let mut blocked = BTreeSet::new();
    let mut out = Vec::new();
    for &(g, id) in sealed {
        if listed(id) || blocked.contains(&g) {
            continue;
        }
        match pending.get(&id).filter(|d| d.generation == g) {
            Some(d) => out.push(d.clone()),
            None => {
                blocked.insert(g);
            }
        }
    }
    out.sort_by_key(|d| d.file_id);
    out.truncate(PER_RECORD);
    out
}

fn is_listed(catalogue: &Catalogue, file_id: u64) -> bool {
    catalogue
        .file(FileRef {
            kind: kind::LOG_SEGMENT,
            file_id,
        })
        .is_some()
}

/// The length of each sealed segment in the log directory `log`, by `file_id`; empty when it cannot be read.
pub(crate) fn sealed_lens(fs: &dyn Fs, log: &Path) -> BTreeMap<u64, u64> {
    fs.read_dir(log)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| {
            SegmentName::parse(&e.name)
                .filter(|n| n.sealed)
                .map(|n| (n.file_id, e.len))
        })
        .collect()
}

/// Consecutive failed reads of the log's state, with nothing listed between, after which a settle gives up (Q-4282).
pub(crate) const READ_FAILURES: u32 = 64;

/// Why the last step listed nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    /// Asked again at the next idle check: the slot was held, the mark was below, or the directory unreadable.
    Retry,
    /// Until a new description arrives or a block changes: a lower sealed segment in the same generation has none yet.
    Description,
}

/// The `Background` task that lists sealed segments; the chunk task takes it over (design 4.1 C1c1).
pub(crate) struct Lister {
    ctx: Handle,
    fs: Arc<dyn Fs>,
    log_dir: PathBuf,
    clock: Arc<dyn Clock>,
    pending: BTreeMap<u64, FileDescription>,
    /// Where each look publishes what it left unlisted.
    report: Option<Reports>,
    wait: Option<Wait>,
    /// A refused or failed append other than M-2's: nothing more is listed in this process; the next start lists.
    stopped: bool,
    /// Records appended in this process.
    appended: u64,
    /// Read from the descriptor once: fixed for the process.
    store_id: Option<[u8; 16]>,
    /// The log writer had a description on its way when `next` last looked (Q-4281).
    en_route: bool,
    /// Consecutive failed reads of the log's state and the last error (Q-4282).
    failures: (u32, Option<String>),
    /// The strays the last good look found, until taken.
    strays: Option<BTreeSet<(u32, u64)>>,
    /// Where the segments that hold the listing back are named.
    blocks: Option<Arc<Blocks>>,
    looked: Option<Look>,
}

impl Lister {
    pub(crate) fn new(
        ctx: Handle,
        fs: Arc<dyn Fs>,
        log_dir: PathBuf,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            ctx,
            fs,
            log_dir,
            clock,
            pending: BTreeMap::new(),
            report: None,
            wait: None,
            stopped: false,
            appended: 0,
            store_id: None,
            en_route: false,
            failures: (0, None),
            strays: None,
            blocks: None,
            looked: None,
        }
    }

    /// Publishes what each look left unlisted in `report` from now on.
    pub(crate) fn report_to(&mut self, report: Reports) {
        self.report = Some(report);
    }

    /// Publishes the sealed segments `d` does not list and, by what `sight` found damaged, those that hold back the
    /// listing; called while the slot is held, so that a copy made of a segment just listed never meets it still counted
    /// here.
    fn publish(&mut self, sealed: &BTreeSet<(u32, u64)>, d: &Driver, sight: Option<Look>) {
        let catalogue = d.appender().catalogue();
        let u = Unlisted::of(
            sealed,
            |id| is_listed(catalogue, id),
            |g, id| self.pending.get(&id).is_some_and(|d| d.generation == g),
        );
        if let (Some(blocks), Some(l)) = (&self.blocks, &sight) {
            blocks.publish(blocked(&u, &l.damaged));
            self.looked = sight;
        }
        if let Some(report) = &self.report {
            lock(report).unlisted = Arc::new(u);
        }
    }

    /// The strays the last good look at the log directory found, once.
    pub(crate) fn take_strays(&mut self) -> Option<BTreeSet<(u32, u64)>> {
        self.strays.take()
    }

    /// Names the damaged segments that hold back the listing in `blocks`.
    pub(crate) fn name_blocks(&mut self, blocks: Arc<Blocks>) {
        self.blocks = Some(blocks);
    }

    /// What a look for a block would go by now; `None` where none is named.
    fn sight(&self, ctx: &Ctx) -> Option<Look> {
        let listed = self.blocks.as_ref()?.lock().listed;
        let damaged = failed(ctx.watch.reasons(), || (*ctx.watch.on_way()).clone());
        Some(Look { damaged, listed })
    }

    /// Whether a segment's check failed, or a block was listed, since the last look.
    fn unlooked(&self, now: Option<&Look>) -> bool {
        now.is_some_and(|n| match &self.looked {
            Some(l) => l != n,
            None => !n.damaged.is_empty(),
        })
    }

    /// Records appended in this process: a change means a segment newly listed.
    pub(crate) fn appended(&self) -> u64 {
        self.appended
    }

    /// Whether nothing more can be listed until a new segment is sealed or the store reopens; call after `next`.
    pub(crate) fn stuck(&self) -> bool {
        self.stopped
            || self.ctx.get().is_none()
            || (!self.en_route && (self.pending.is_empty() || self.wait == Some(Wait::Description)))
    }

    /// The error of the last read of the log's state, once [`READ_FAILURES`] in a row have failed.
    pub(crate) fn failing(&self) -> Option<&str> {
        (self.failures.0 >= READ_FAILURES)
            .then_some(self.failures.1.as_deref())
            .flatten()
    }

    fn sealed(&mut self) -> io::Result<Sealed> {
        let dir = self.log_dir.parent().unwrap_or(Path::new(""));
        let store_id = match self.store_id {
            Some(s) => s,
            None => {
                let s = kvik_log::store::read_descriptor(&*self.fs, dir)
                    .map_err(io::Error::other)?
                    .store_id;
                *self.store_id.insert(s)
            }
        };
        sealed_in_log(&*self.fs, dir, store_id)
    }

    fn list(&mut self, ctx: &Ctx) -> Option<Wait> {
        // Before the slot is driven: a change after this is seen by the next look.
        let sight = self.sight(ctx);
        let sealed = match self.sealed() {
            Ok(s) => {
                self.failures = (0, None);
                self.strays = Some(s.strays);
                s.kept
            }
            Err(e) => {
                self.failures = (self.failures.0.saturating_add(1), Some(e.to_string()));
                return Some(Wait::Retry);
            }
        };
        let mut d = match ctx.slot.drive() {
            Ok(d) => d,
            Err(Busy::Driven) => return Some(Wait::Retry),
            Err(Busy::Closed) => {
                self.stopped = true;
                return None;
            }
        };
        let catalogue = d.appender().catalogue();
        let batch = appendable(&self.pending, &sealed, |id| is_listed(catalogue, id));
        if batch.is_empty() {
            self.publish(&sealed, &d, sight);
            return Some(Wait::Description);
        }
        let ids: Vec<u64> = batch.iter().map(|d| d.file_id).collect();
        let r = d.append(Body::Sealed(batch), self.clock.wall());
        self.publish(&sealed, &d, sight.filter(|_| r.is_ok()));
        match r {
            Ok(_) => {
                for id in ids {
                    self.pending.remove(&id);
                }
                self.appended += 1;
                None
            }
            Err(DriveError::AboveMark { .. }) => Some(Wait::Retry),
            Err(DriveError::Append(_) | DriveError::Publish(_)) => {
                self.stopped = true;
                None
            }
        }
    }
}

impl Background for Lister {
    fn next(&mut self) -> Next {
        let Some(ctx) = self.ctx.get().filter(|_| !self.stopped) else {
            return Next::Idle;
        };
        self.en_route = ctx.watch.en_route();
        let new = ctx.watch.take_sealed();
        let sight = self.sight(ctx);
        let look = self.unlooked(sight.as_ref());
        if !new.is_empty() || (look && self.wait == Some(Wait::Description)) {
            self.wait = None;
        }
        self.pending
            .extend(new.iter().map(|f| (f.id.file_id, description(f))));
        if self.pending.is_empty() && !look {
            return Next::Idle;
        }
        match self.wait {
            Some(Wait::Description) => Next::Idle,
            Some(Wait::Retry) => {
                self.wait = None;
                Next::Idle
            }
            None => Next::Device(0),
        }
    }

    fn step(&mut self) {
        let ctx = self.ctx.clone();
        let Some(ctx) = ctx.get() else {
            return;
        };
        self.wait = self.list(ctx);
    }
}

#[cfg(test)]
mod tests;
