//! Sealed-segment records (`0x22`) from the running store (chunk track design 4.1 C1b; `format.md` A.14): the log's
//! own descriptions of segments it sealed, and of sealed segments no record listed at the start, appended on
//! `kvik-maint` through the store's manifest so that the listed segments of each generation stay a prefix of its
//! sealed segments (invariant L-1).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::record::Body;
use kvik_log::fs::Fs;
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
        }
    }

    /// Records appended in this process: a change means a segment newly listed.
    pub(crate) fn appended(&self) -> u64 {
        self.appended
    }

    fn sealed(&self) -> std::io::Result<BTreeSet<(u32, u64)>> {
        Ok(self
            .fs
            .read_dir(&self.log_dir)?
            .into_iter()
            .filter_map(|e| SegmentName::parse(&e.name).filter(|n| n.sealed))
            .map(|n| (n.generation, n.file_id))
            .collect())
    }

    fn list(&mut self, ctx: &Ctx) -> Option<Wait> {
        let Ok(sealed) = self.sealed() else {
            return Some(Wait::Retry);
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
