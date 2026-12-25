//! Full restore and drill into a store directory (restore-83 §2.1 and Amendment 1).

use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use kvik_backup::LocalStore;
use kvik_backup::envelope::ChunkedXChaCha;
use kvik_backup::plan::{self, PlanError, PlanMode};
use kvik_backup::restore::{
    LocalRestore, RestoreConfig, RestoreDriver, RestoreError, RestoreStep, Restorer, foreign_files,
    local_restore,
};
use kvik_backup::upload::Refused;
use kvik_files::desc::FileRef;
use kvik_log::directory::catalogue::read_trailer;
use kvik_log::mark::read_mark;
use kvik_log::name::SegmentName;
use kvik_log::store::{LOG_DIR, MARK, STORE, StoreError, lock_dir};
use kvik_log::writer::{GenerationStart, init_generation_in};
use kvik_sink_api::BackupSink;

use crate::BackupRefusal;
use crate::backup::{
    Encryption, MarkerFallback, RestoreLoss, RestoreMode, RestoreOptions, RestoreReport,
};
use crate::env::{Env, Fs, OpenMode};
use crate::error::{BackupError, OpenError};
use crate::time::Timestamp;
use crate::types::Position;

/// Waits between a restore's retries.
pub(crate) trait Pause: Send + Sync {
    /// Resolves once `d` has passed.
    fn pause(&self, d: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

/// Sleeps on a thread of its own, so a restore needs no runtime.
pub(crate) struct ThreadPause;

#[derive(Default)]
struct Slept {
    done: bool,
    waker: Option<Waker>,
}

struct Sleep(Arc<Mutex<Slept>>);

impl Future for Sleep {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut s = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if s.done {
            return Poll::Ready(());
        }
        s.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl Pause for ThreadPause {
    fn pause(&self, d: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let shared = Arc::new(Mutex::new(Slept::default()));
        let theirs = shared.clone();
        std::thread::spawn(move || {
            std::thread::sleep(d);
            let mut s = theirs.lock().unwrap_or_else(PoisonError::into_inner);
            s.done = true;
            if let Some(w) = s.waker.take() {
                w.wake();
            }
        });
        Box::pin(Sleep(shared))
    }
}

/// A restore's driver over `sink`, the planner and the store's envelope.
pub(crate) fn restorer<S: BackupSink + 'static>(
    dir: PathBuf,
    sink: S,
    key: &Encryption,
    options: &RestoreOptions,
    env: &Env,
) -> Result<Box<dyn RestoreDriver>, BackupError> {
    let Encryption::Key(key) = key.clone();
    let mode = match options.mode {
        RestoreMode::Full => PlanMode::Full,
        RestoreMode::Drill => PlanMode::Drill,
        #[cfg(feature = "unstable")]
        RestoreMode::Partial(_) => {
            return Err(BackupError::NotSupportedYet {
                what: "partial restore",
            });
        }
    };
    let entropy = env.entropy.clone();
    Ok(Box::new(Restorer::new(
        sink,
        Box::new(move |id| ChunkedXChaCha::new(key, id)),
        LocalStore {
            fs: env.fs.clone(),
            dir,
        },
        plan::plan,
        Box::new(move || {
            let mut b = [0u8; 8];
            entropy.fill(&mut b);
            u64::from_le_bytes(b)
        }),
        config(mode, options.store_id),
    )))
}

/// Q-82's thresholds and the retry delays; not configurable yet (Q-8275).
fn config(mode: PlanMode, store_id: Option<[u8; 16]>) -> RestoreConfig {
    RestoreConfig {
        mode,
        store_id,
        lost_tries: 3,
        lost_over: Duration::from_secs(600),
        retry_first: Duration::from_secs(1),
        retry_max: Duration::from_secs(60),
        accept_unmarked: false,
        accept_earlier_state: false,
    }
}

/// Runs `driver` to `Done`, then writes the generation's first mark in every mode (A.1); returns what it restored.
pub(crate) async fn run(
    mut driver: Box<dyn RestoreDriver>,
    local: &LocalStore,
    env: &Env,
    pause: &dyn Pause,
) -> Result<RestoreReport, BackupError> {
    let wall = env.clock.wall().as_nanos();
    let p = driver
        .prepare(wall)
        .await
        .map_err(|e| mapped(e, &local.dir))?;
    loop {
        let now = Duration::from_nanos(env.clock.monotonic().0);
        match driver.step(now).await {
            RestoreStep::Installed { .. } | RestoreStep::Lost { .. } => {}
            RestoreStep::Retry { after, .. } => pause.pause(after).await,
            RestoreStep::Done => break,
            RestoreStep::Failed(e) => return Err(mapped(e, &local.dir)),
            _ => return Err(failed("an unknown restore step")),
        }
    }
    init_generation_in(
        &local.fs,
        &local.dir,
        p.store_id,
        &p.record.generation_start(),
        wall,
    )
    .map_err(|e| stored(e, &local.dir))?;
    let found = local_restore(local)
        .map_err(|e| mapped(e, &local.dir))?
        .ok_or_else(|| failed("the directory holds no restore record"))?;
    report(&*local.fs, &local.dir, &found).map_err(|e| io_error("restore", &local.dir, &e))
}

/// What the restore in `dir` restored: its record, and the last of its log segments still in the directory.
fn report(fs: &dyn Fs, dir: &Path, found: &LocalRestore) -> io::Result<RestoreReport> {
    let r = &found.record;
    let log = dir.join(LOG_DIR);
    let present: BTreeSet<String> = kvik_log::fs::read_dir_or_absent(fs, &log)?
        .unwrap_or_default()
        .into_iter()
        .map(|e| e.name)
        .collect();
    let aside = r.set_aside();
    let last_commit = r
        .files
        .iter()
        .map(|f| &f.description)
        .filter(|d| d.kind == kvik_files::desc::kind::LOG_SEGMENT)
        .filter_map(|d| {
            let (_, last) = d.range.filter(|(_, last)| !aside.holds(*last))?;
            let name = SegmentName {
                generation: d.generation,
                file_id: d.file_id,
                sealed: true,
            }
            .to_string();
            Some((last, name))
        })
        .filter(|(_, name)| present.contains(name))
        .max()
        .and_then(|(_, name)| read_trailer(fs, &log.join(name)))
        .map(|(_, t)| Timestamp(t.last_commit_time));
    Ok(RestoreReport {
        store_id: found.store_id,
        drill: r.drill,
        generation: r.generation,
        source_generation: r.source_generation,
        restored_end: position(r.restored_end),
        last_commit,
        // `RestoreRecord::check`: the source generation lies below the restore's.
        claims_passed_over: r.generation - r.source_generation - 1,
        marker_fallback: found.findings.marker_fallback.map(|m| MarkerFallback {
            generation: m.generation,
            used: m.used,
            passed_over: m.passed_over,
        }),
        unnamed_files: found.findings.unnamed,
        // The planner's own losses, of segments the source gave up (Q-13889), then those of the fetches.
        lost: r
            .losses
            .iter()
            .filter(|l| l.stamp == Some(r.stamp))
            .chain(&found.lost)
            .map(|l| RestoreLoss {
                file_id: l.file_id,
                first: position(l.first),
                last: position(l.last),
            })
            .collect(),
    })
}

fn position((generation, sequence): (u32, u64)) -> Position {
    Position {
        generation,
        sequence,
    }
}

/// `path` with each `name/..` and `.` taken out.
fn without_undone(path: &Path) -> PathBuf {
    let mut short = PathBuf::new();
    for part in path.components() {
        match (short.components().next_back(), part) {
            (_, Component::CurDir) | (Some(Component::RootDir), Component::ParentDir) => {}
            (Some(Component::Normal(_)), Component::ParentDir) => {
                short.pop();
            }
            _ => short.push(part),
        }
    }
    short
}

/// The nearest directory above `dir`, by its path as given, that holds a `STORE` file (Q-13560).
fn store_above(fs: &dyn Fs, dir: &Path) -> Option<PathBuf> {
    // Opening a directory can succeed, reading one does not.
    let holds = |d: &Path| {
        fs.open(&d.join(STORE), OpenMode::Read)
            .and_then(|f| f.read_at(&mut [0], 0))
            .is_ok()
    };
    let mut parts = dir.components();
    // From the end: the `..` with no name before them yet, and the names no `..` undoes.
    let (mut pending, mut standing) = (0_usize, 0_usize);
    loop {
        match parts.next_back()? {
            Component::Normal(_) if pending > 0 => pending -= 1,
            Component::Normal(_) => standing += 1,
            Component::ParentDir => pending += 1,
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return None,
        }
        let store = parts.as_path();
        if pending > 0 || standing == 0 {
            continue;
        }
        // `new/..` opens nothing while `new` is missing, and the restore would create it.
        let found = [store.to_path_buf(), without_undone(store)]
            .into_iter()
            .find(|d| holds(d));
        if let Some(store) = found {
            let here = store.as_os_str().is_empty();
            return Some(if here { PathBuf::from(".") } else { store });
        }
    }
}

/// `Store::restore` for `Full` and `Drill`: the directory is created and its `LOCK` held for the whole call.
pub(crate) async fn restore<S: BackupSink + 'static>(
    dir: PathBuf,
    sink: S,
    key: &Encryption,
    options: &RestoreOptions,
    env: &Env,
    pause: &dyn Pause,
) -> Result<RestoreReport, BackupError> {
    let driver = restorer(dir.clone(), sink, key, options, env)?;
    restore_with(driver, dir, env, pause).await
}

/// [`restore`] with a driver made for `dir`.
pub(crate) async fn restore_with(
    driver: Box<dyn RestoreDriver>,
    dir: PathBuf,
    env: &Env,
    pause: &dyn Pause,
) -> Result<RestoreReport, BackupError> {
    if let Some(store) = store_above(&*env.fs, &dir) {
        return Err(BackupError::InsideStore { store });
    }
    let local = LocalStore {
        fs: env.fs.clone(),
        dir,
    };
    let dir = &local.dir;
    // Before the lock, which would leave a `LOCK` among another's files.
    if foreign_files(&local).map_err(|e| mapped(e, dir))? {
        return Err(BackupError::NotEmpty);
    }
    env.fs
        .create_dir_all(dir)
        .map_err(|e| io_error("create", dir, &e))?;
    let _lock = lock_dir(&*env.fs, dir).map_err(|e| stored(e, dir))?;
    run(driver, &local, env, pause).await
}

/// What a restored directory holds (A.1): read by `Store::open` before the log writer opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Restored {
    /// The generation the restore starts.
    pub start: GenerationStart,
    /// A drill's directory.
    pub drill: bool,
    /// Files of the record's fetch set neither installed nor named by a lost-range record.
    pub unfinished: Vec<FileRef>,
    /// A mark of the record's generation or later is present.
    pub mark: bool,
    /// The generation of the records the restore read.
    pub source: u32,
}

/// What a restore's directory starts with and what it restored, or the open's refusal (Q-8170).
pub(crate) fn opening(
    fs: &Arc<dyn Fs>,
    dir: &Path,
) -> Result<Option<(Restored, RestoreReport)>, OpenError> {
    let Some(found) = found(fs, dir)? else {
        return Ok(None);
    };
    let r = restored(&**fs, dir, &found)?;
    // Q-9180: a segment of the restore's generation means the writer has run, so a lost mark is the log's own
    // mark recovery, not an unfinished restore.
    if !r.unfinished.is_empty() || !(r.mark || used(&**fs, dir, r.start.generation)?) {
        return Err(OpenError::RestoreUnfinished {
            files_left: r.unfinished.len() as u64,
        });
    }
    let report = report(&**fs, dir, &found).map_err(|source| OpenError::Io {
        path: dir.join(LOG_DIR),
        source,
    })?;
    Ok(Some((r, report)))
}

fn used(fs: &dyn Fs, dir: &Path, generation: u32) -> Result<bool, OpenError> {
    let log = dir.join(LOG_DIR);
    let names = kvik_log::fs::read_dir_or_absent(fs, &log)
        .map_err(|source| OpenError::Io { path: log, source })?
        .unwrap_or_default();
    Ok(names
        .iter()
        .any(|e| SegmentName::parse(&e.name).is_some_and(|n| n.generation >= generation)))
}

/// Whether `dir` holds a drill's restore; a directory that cannot be read is left to the writer's open to report.
pub(crate) fn is_drill(fs: &Arc<dyn Fs>, dir: &Path) -> bool {
    state(fs, dir).ok().flatten().is_some_and(|r| r.drill)
}

/// A drill's manifest must read whole: a corrupt record ends the drill, which is run again (spec §7 Manifest).
pub(crate) fn manifest_intact(
    fs: &dyn Fs,
    dir: &Path,
    store_id: &[u8; 16],
) -> Result<(), OpenError> {
    let path = dir.join(kvik_files::MANIFEST);
    let bytes = kvik_log::manifest::read_path(fs, &path).map_err(|source| OpenError::Io {
        path: path.clone(),
        source,
    })?;
    match kvik_log::manifest::read_manifest(&bytes, store_id) {
        Err(kvik_log::manifest::ManifestError::Corrupt(_)) => {
            Err(OpenError::Corrupt { file: path })
        }
        _ => Ok(()),
    }
}

/// The restore in `dir`, if it holds one.
pub(crate) fn state(fs: &Arc<dyn Fs>, dir: &Path) -> Result<Option<Restored>, OpenError> {
    found(fs, dir)?
        .map(|f| restored(&**fs, dir, &f))
        .transpose()
}

fn found(fs: &Arc<dyn Fs>, dir: &Path) -> Result<Option<LocalRestore>, OpenError> {
    let local = LocalStore {
        fs: fs.clone(),
        dir: dir.to_path_buf(),
    };
    local_restore(&local).map_err(|e| match e {
        RestoreError::Io(source) => OpenError::Io {
            path: dir.to_path_buf(),
            source,
        },
        _ => OpenError::Corrupt {
            file: dir.join(kvik_files::MANIFEST),
        },
    })
}

fn restored(fs: &dyn Fs, dir: &Path, found: &LocalRestore) -> Result<Restored, OpenError> {
    let mark =
        mark_generation(fs, dir, &found.store_id)?.is_some_and(|g| g >= found.record.generation);
    Ok(Restored {
        start: GenerationStart {
            first_file_id: found.next_file_id,
            ..found.record.generation_start()
        },
        drill: found.record.drill,
        unfinished: found.unfinished.clone(),
        mark,
        source: found.record.source_generation,
    })
}

/// The generation of the mark in `dir`; `None` without a mark or with neither slot valid.
pub(crate) fn mark_generation(
    fs: &dyn Fs,
    dir: &Path,
    store_id: &[u8; 16],
) -> Result<Option<u32>, OpenError> {
    let path = dir.join(LOG_DIR).join(MARK);
    let bytes = match kvik_log::mark::read_file(fs, &path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(OpenError::Io { path, source }),
    };
    match read_mark(&bytes, store_id) {
        Ok(m) => Ok(m.map(|(_, m)| m.generation)),
        Err(e) => Err(OpenError::unsupported(path, &e)),
    }
}

fn failed(reason: impl Into<String>) -> BackupError {
    BackupError::RestoreFailed {
        file_id: 0,
        reason: reason.into(),
    }
}

fn io_error(op: &'static str, path: &Path, e: &io::Error) -> BackupError {
    BackupError::Io {
        op,
        path: path.to_path_buf(),
        kind: e.kind(),
    }
}

fn stored(e: StoreError, dir: &Path) -> BackupError {
    match e {
        StoreError::Locked => BackupError::Locked,
        StoreError::Io(e) => io_error("restore", dir, &e),
        e => failed(e.to_string()),
    }
}

/// `RestoreError` to `BackupError` (`docs/api.md` Restore; restore-83 §2.1, A.5 N1, Q-8175).
pub(crate) fn mapped(e: RestoreError, dir: &Path) -> BackupError {
    match e {
        RestoreError::WrongKey => BackupError::WrongKey,
        RestoreError::NotEmpty => BackupError::NotEmpty,
        RestoreError::InService { generation } => BackupError::InService { generation },
        RestoreError::NoStore | RestoreError::Plan(PlanError::NoRecords) => BackupError::NoStore,
        RestoreError::SeveralStores(store_ids) => BackupError::SeveralStores { store_ids },
        RestoreError::Superseded { by } => BackupError::Superseded { generation: by },
        RestoreError::BrokenChain {
            generation, epoch, ..
        } => BackupError::BrokenChain { generation, epoch },
        e @ (RestoreError::MarkerMissing { generation }
        | RestoreError::MarkerUnreadable { generation, .. }
        | RestoreError::MarkerUnreached { generation, .. }
        | RestoreError::MarkerMismatch { generation, .. }
        | RestoreError::MarkerNotListed { generation, .. }) => BackupError::Marker {
            generation,
            reason: e.to_string(),
        },
        e @ RestoreError::ListingIncomplete { .. } => {
            BackupError::Sink(crate::SinkError::Transient {
                reason: e.to_string(),
            })
        }
        RestoreError::Refused(r) => BackupError::Refused(match r {
            Refused::NoConditionalWrites => BackupRefusal::NoConditionalWrites,
            Refused::NoChecksums => BackupRefusal::NoChecksums,
            Refused::OtherStore { .. } => BackupRefusal::OtherStore,
            Refused::WrongKey => BackupRefusal::WrongKey,
            Refused::Sink(e) => return BackupError::Sink(e),
            r => return failed(r.to_string()),
        }),
        RestoreError::Sink(e) => BackupError::Sink(e),
        RestoreError::Io(e) if e.kind() == io::ErrorKind::InvalidData => failed(e.to_string()),
        RestoreError::Io(e) => io_error("restore", dir, &e),
        e => failed(e.to_string()),
    }
}

#[cfg(test)]
#[path = "restore_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "restore_open_tests.rs"]
pub(crate) mod open_tests;
