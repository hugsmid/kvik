//! Sealed-segment records (`0x22`) from the running store (chunk track design 4.1 C1b; `format.md` A.14): the log's
//! own descriptions of segments it sealed, and of sealed segments no record listed at the start, appended on
//! `kvik-maint` through the store's manifest so that the listed segments of each generation stay a prefix of its
//! sealed segments (invariant L-1).

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::record::Body;
use kvik_log::fs::{DirEntry, Fs};
use kvik_log::name::SegmentName;
use kvik_log::segment::SealedFile;
use kvik_log::writer::share::{Background, Next};
use kvik_log::writer::{Clock, Watch};

use super::{Busy, DriveError, Slot};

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
    /// What else lies under a segment's name: no part of the log, and never deleted (format.md A.12).
    pub(crate) strays: Strays,
}

/// The files of a log directory that are no part of the log, for health (format.md A.12).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Strays {
    /// Under a segment's name.
    pub(crate) named: BTreeSet<(u32, u64)>,
    /// The names of those a seal moved aside ([`kvik_log::fs::aside_name`]).
    pub(crate) aside: BTreeSet<String>,
}

/// The sealed files in the log of the store in `dir`: what the lister, the planner, settle and health all see
/// (format.md A.12, Q-4201).
pub(crate) fn sealed_in_log(fs: &dyn Fs, dir: &Path, store_id: [u8; 16]) -> io::Result<Sealed> {
    let manifest = fs
        .open(
            &dir.join(kvik_log::store::MANIFEST),
            kvik_log::fs::OpenMode::Read,
        )
        .and_then(|f| crate::durable::compact::run::read_whole(&*f));
    let recorded = match manifest {
        Ok(b) => kvik_log::manifest::read_manifest(&b, &store_id)
            .map(|m| Recorded::of(&b, &m))
            .unwrap_or_default(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Recorded::default(),
        Err(e) => return Err(e),
    };
    sealed_in_log_listed(fs, dir, store_id, &recorded)
}

/// What a manifest says of the log's segments: a stray may lie under a released one's name (format.md A.12).
#[derive(Clone, Debug, Default)]
pub(crate) struct Recorded {
    /// Listed, and released by no record.
    listed: BTreeSet<(u32, u64)>,
    released: BTreeSet<(u32, u64)>,
}

impl Recorded {
    pub(crate) fn of(bytes: &[u8], m: &kvik_log::manifest::ManifestRead) -> Self {
        let released = kvik_log::manifest::released_segments(bytes, m);
        let mut listed = kvik_log::manifest::listed_segments(bytes, m);
        listed.retain(|s| !released.contains(s));
        Self { listed, released }
    }

    fn in_catalogue(c: &Catalogue) -> Self {
        let (released, listed) = c
            .files()
            .map(|e| &e.description)
            .filter(|d| d.kind == kind::LOG_SEGMENT)
            .map(|d| (d.generation, d.file_id))
            .partition(|&(_, file_id)| {
                c.released().contains_key(&FileRef {
                    kind: kind::LOG_SEGMENT,
                    file_id,
                })
            });
        Self { listed, released }
    }
}

/// [`sealed_in_log`] for a caller that has read the manifest itself.
pub(crate) fn sealed_in_log_listed(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    recorded: &Recorded,
) -> io::Result<Sealed> {
    let entries = fs.read_dir(&dir.join(kvik_log::store::LOG_DIR))?;
    let aside = entries
        .iter()
        .filter(|e| kvik_log::fs::is_aside_name(&e.name))
        .map(|e| e.name.clone())
        .collect();
    let mut sealed =
        split(fs, dir, store_id, recorded, &Names::of(dir, entries)).map_err(io::Error::other)?;
    sealed.strays.aside = aside;
    Ok(sealed)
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
    let recorded = Recorded::in_catalogue(c);
    let named = Names::of(dir, entries);
    if let Ok(sealed) = split(fs, dir, store_id, &recorded, &named) {
        return sealed.kept;
    }
    let astray = not_the_released(fs, dir, store_id, &recorded, &named);
    let mut kept = named.keys();
    kept.retain(|&(generation, file_id)| {
        let n = SegmentName {
            generation,
            file_id,
            sealed: true,
        };
        let log = dir.join(kvik_log::store::LOG_DIR);
        !astray.contains(&(generation, file_id))
            && (recorded.listed.contains(&(generation, file_id))
                || kvik_log::sealed_check::stray_of(fs, &log, &store_id, &n).is_none())
    });
    kept
}

/// What lies under a released segment's name and is not that segment (Q-13690). A file is read once for its name and
/// length; one that cannot be read counts as the segment.
fn not_the_released(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    recorded: &Recorded,
    names: &Names,
) -> BTreeSet<(u32, u64)> {
    let log = dir.join(kvik_log::store::LOG_DIR);
    released_memo().retain(|(path, _), _| {
        path.parent() != Some(&*log) || names.sealed.iter().any(|(_, p, _)| p == path)
    });
    let is_it = |n: &SegmentName, path: &PathBuf, len: u64| {
        let remembered = released_memo().get(&(path.clone(), store_id)).copied();
        match remembered {
            Some((l, is_it)) if l == len => is_it,
            _ => is_released_now(fs, dir, store_id, n, None).unwrap_or(true),
        }
    };
    names
        .sealed
        .iter()
        .filter(|(n, _, _)| recorded.released.contains(&(n.generation, n.file_id)))
        .filter(|(n, path, len)| !is_it(n, path, *len))
        .map(|(n, _, _)| (n.generation, n.file_id))
        .collect()
}

/// The files among `entries` of the log directory that a reader takes for a released segment and that are not it: one
/// whose header names another segment is passed over where it lies (format.md A.12, Q-13690).
pub(crate) fn taken_for_released(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    c: &Catalogue,
    entries: Vec<DirEntry>,
) -> Vec<PathBuf> {
    let named = Names::of(dir, entries);
    let astray = not_the_released(fs, dir, store_id, &Recorded::in_catalogue(c), &named);
    named
        .sealed
        .into_iter()
        .filter(|(n, path, _)| {
            astray.contains(&(n.generation, n.file_id))
                && !kvik_log::sealed_check::names_another(fs, path, n)
        })
        .map(|(_, path, _)| path)
        .collect()
}

/// Whether the file under the name of the released segment `n` is that segment, by its bytes now; `known` as
/// [`kvik_log::sealed_check::is_released_segment`] takes it.
pub(crate) fn is_released_now(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    n: &SegmentName,
    known: Option<[u8; 32]>,
) -> io::Result<bool> {
    let path = dir.join(kvik_log::store::LOG_DIR).join(n.to_string());
    let len = fs.open(&path, kvik_log::fs::OpenMode::Read)?.len()?;
    let is_it = kvik_log::sealed_check::is_released_segment(fs, &store_id, n, &path, known)?;
    released_memo().insert((path, store_id), (len, is_it));
    Ok(is_it)
}

/// Takes the file of `len` bytes at `path` for the released segment of its name, unread, until the unlink reads it.
pub(crate) fn take_for_released(path: PathBuf, store_id: [u8; 16], len: u64) {
    released_memo().insert((path, store_id), (len, true));
}

/// Forgets the file at `path`, unlinked: another may be put there.
pub(crate) fn forget_released(path: PathBuf, store_id: [u8; 16]) {
    released_memo().remove(&(path, store_id));
}

/// By path and store: the length of a file under a released segment's name, and whether it is that segment.
type ReleasedMemo = BTreeMap<(PathBuf, [u8; 16]), (u64, bool)>;

fn released_memo() -> std::sync::MutexGuard<'static, ReleasedMemo> {
    static MEMO: std::sync::Mutex<ReleasedMemo> = std::sync::Mutex::new(BTreeMap::new());
    MEMO.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The segments the entries of a log directory name.
struct Names {
    /// The sealed ones in order, with their paths and lengths.
    sealed: Vec<(SegmentName, PathBuf, u64)>,
    unsealed: BTreeSet<(u32, u64)>,
}

impl Names {
    fn of(dir: &Path, entries: Vec<DirEntry>) -> Names {
        let log = dir.join(kvik_log::store::LOG_DIR);
        let (mut sealed, mut unsealed) = (Vec::new(), BTreeSet::new());
        for e in entries {
            match SegmentName::parse(&e.name) {
                // Length 0: gone when examined; a sealed segment is never empty (Q-7096).
                Some(n) if n.sealed && e.len > 0 => sealed.push((n, log.join(&e.name), e.len)),
                Some(n) if !n.sealed => {
                    unsealed.insert((n.generation, n.file_id));
                }
                _ => {}
            }
        }
        sealed.sort();
        Names { sealed, unsealed }
    }

    fn keys(&self) -> BTreeSet<(u32, u64)> {
        let key = |(n, _, _): &(SegmentName, _, _)| (n.generation, n.file_id);
        self.sealed.iter().map(key).collect()
    }
}

fn split(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    recorded: &Recorded,
    names: &Names,
) -> Result<Sealed, kvik_log::store::StoreError> {
    let listed = &recorded.listed;
    // With its length and whether its unsealed segment is there: a file beside that is a stray, whatever it holds.
    let unlisted: Vec<(SegmentName, u64, bool)> = names
        .sealed
        .iter()
        .map(|(n, _, len)| (*n, *len, (n.generation, n.file_id)))
        .filter(|(_, _, key)| !listed.contains(key))
        .map(|(n, len, key)| (n, len, names.unsealed.contains(&key)))
        .collect();
    let all = names.keys();
    let less = |strays: &BTreeSet<(u32, u64)>| {
        let named = strays | &not_the_released(fs, dir, store_id, recorded, names);
        Sealed {
            kept: &all - &named,
            strays: Strays {
                named,
                aside: BTreeSet::new(),
            },
        }
    };
    let log = dir.join(kvik_log::store::LOG_DIR);
    // Sealed files never change, so the same names and lengths give the same strays, but where a seal has moved the
    // stray aside: the segment that took its name may be as long (Q-13691).
    let still_stray = |&(generation, file_id): &(u32, u64)| {
        let n = SegmentName {
            generation,
            file_id,
            sealed: true,
        };
        !kvik_log::sealed_check::holds_own(fs, &store_id, &n, &log.join(n.to_string()))
    };
    let key = (dir.to_path_buf(), store_id, unlisted);
    let remembered = SEALED_MEMO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .filter(|(k, _)| *k == key)
        .map(|(_, strays)| strays.clone());
    if let Some(strays) = remembered.filter(|s| s.iter().all(still_stray)) {
        return Ok(less(&strays));
    }
    let named: Vec<(SegmentName, PathBuf)> = names
        .sealed
        .iter()
        .map(|(n, p, _)| (*n, p.clone()))
        .collect();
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

type SealedKey = (PathBuf, [u8; 16], Vec<(SegmentName, u64, bool)>);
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

/// Consecutive failed reads of the log's state, with nothing listed between, after which a settle gives up (Q-4282).
pub(crate) const READ_FAILURES: u32 = 64;

/// Why the last step listed nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    /// Asked again at the next idle check: the slot was held, the mark was below, or the directory unreadable.
    Retry,
    /// Until a new description arrives: a lower sealed segment in the same generation has none yet.
    Description,
}

/// The `Background` task that lists sealed segments; the chunk task takes it over (design 4.1 C1c1).
pub(crate) struct Lister {
    ctx: Handle,
    fs: Arc<dyn Fs>,
    log_dir: PathBuf,
    clock: Arc<dyn Clock>,
    pending: BTreeMap<u64, FileDescription>,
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
    strays: Option<Strays>,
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
            wait: None,
            stopped: false,
            appended: 0,
            store_id: None,
            en_route: false,
            failures: (0, None),
            strays: None,
        }
    }

    /// The strays the last good look at the log directory found, once.
    pub(crate) fn take_strays(&mut self) -> Option<Strays> {
        self.strays.take()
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
        let listed = |id| {
            catalogue
                .file(FileRef {
                    kind: kind::LOG_SEGMENT,
                    file_id: id,
                })
                .is_some()
        };
        let batch = appendable(&self.pending, &sealed, listed);
        if batch.is_empty() {
            return Some(Wait::Description);
        }
        let ids: Vec<u64> = batch.iter().map(|d| d.file_id).collect();
        match d.append(Body::Sealed(batch), self.clock.wall()) {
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
        if !new.is_empty() {
            self.wait = None;
        }
        self.pending
            .extend(new.iter().map(|f| (f.id.file_id, description(f))));
        if self.pending.is_empty() {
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
