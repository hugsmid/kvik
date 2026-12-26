//! Repair of a damaged compacted file from its verified copy (restore-83 2.4 and A.4): the three-phase swap, the
//! start's roll-forward by identity and the removal of the kept file.
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_backup::fetch::FetchState;
use kvik_backup::repair::{DeepSource, Fetched};
use kvik_files::catalogue::Catalogue;
use kvik_files::corruption::Corruption;
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{Acknowledgement, Body, OUTCOME_FROM_COPY, OUTCOME_READS_CLEAN};
use kvik_files::restore::RestoredFile;
use kvik_log::fs::{FileIdentity, Fs, OpenMode};
use kvik_log::name::SegmentName;
use kvik_log::store::LOG_DIR;

use super::compact::publish::final_path;
use super::compact::run::DATA_DIR;
use super::loss::{Latch, Newest};
use super::manifest::StoreManifest;
use super::release::DeviceReadBack;
use super::repair::driver::RepairDriver;
use super::side_names::{copy_tmp, kept, kept_may_go, parse_kept};
use super::*;
use kvik_files::name::parse_compacted as parse_final;

mod clock;
#[cfg(test)]
pub(crate) mod fake;
mod lost;
mod run;
mod swap;

pub(crate) use lost::{MadeWithout, StillLost};
pub(crate) use run::Repairer;

/// `repair.copy_wait`'s default.
#[cfg(test)]
pub(crate) const COPY_WAIT: Duration = Duration::from_secs(3_600);

/// Bytes one read-back piece reads.
const PIECE: usize = 1 << 20;

/// Health text for a file system that refuses `hard_link` (Q-10862).
pub(crate) const NO_LINKS: &str =
    "the file system makes no second names; on another file system the copy would replace the file";
/// Health text for a file system whose files give no identity (Q-10862, Q-8210).
pub(crate) const NO_IDENTITY: &str = "the file system gives files no identity; on another file system the copy would replace the file";
/// Health text for a file whose copy is judged lost or damaged.
const NO_COPY: &str = "no verified copy could be fetched";

/// What one repair step did (restore-83 2.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopyStep {
    /// Nothing to do now.
    Idle,
    /// Phase 2 wrote and read back `N.copy.tmp`; the next step swaps it in.
    Fetched { file: FileRef },
    /// The copy replaced the file under outcome 5 at manifest epoch `epoch`.
    Swapped { file: FileRef, epoch: u64 },
    /// The bucket did not answer, or the copy failed under the thresholds; the file stays quarantined (Q-8127).
    Waiting { file: FileRef, reason: String },
    /// The copy is lost or corrupted by Q-82's thresholds: the file is handed back to `recompact`.
    NoCopy { file: FileRef },
    /// This store cannot swap the file; handed back to `recompact`.
    Refused { file: FileRef, reason: String },
}

/// One file's tries in this run (Q-82).
#[derive(Debug, Default)]
struct Tries {
    fetch: FetchState,
    /// The last answer about the file, or try to swap in a kept copy that still serves (Q-13022).
    heard: Option<Duration>,
    /// Whether the bucket answered the last try, whatever it said (Q-12877); `None` before any.
    answered: Option<bool>,
    /// The copy is in place under a name whose sync failed: a read of it proves nothing until the next start.
    unsynced: bool,
    /// When this run judged the copy lost or damaged by Q-82's thresholds (Q-10377).
    judged: Option<i64>,
    /// Handed back for this run: `NoCopy`, or the reason the store refuses.
    out: Option<Option<String>>,
    /// The last step's reason, for health.
    status: Option<String>,
    /// Phase 2's result, kept until it is swapped in.
    copy: Option<Pending>,
    /// Local failures of the phase the file is in.
    failures: u32,
    /// No lookup before this, beside the judge's own.
    look_at: Duration,
    /// No download before this.
    get_at: Duration,
    /// No try of the swap before this.
    swap_at: Duration,
}

/// A copy written and read back.
#[derive(Clone, Debug)]
struct Pending {
    file: FileRef,
    epoch: u64,
    path: std::path::PathBuf,
    tmp: FileIdentity,
    /// The greatest `t` of each of its series, none where its index is not valid: kept, as a swap reads no compacted
    /// file under the job's lock (Q-13257).
    newest: Option<Arc<Newest>>,
}

struct State {
    source: Option<Arc<dyn DeepSource>>,
    copy_wait: Duration,
    files: BTreeMap<FileRef, Tries>,
    /// The file the step in hand works on.
    at: Option<FileRef>,
    attaches: clock::Attaches,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("source", &self.source.is_some())
            .field("files", &self.files)
            .finish()
    }
}

/// The repair's state for this process run, shared by the writer and the chunk job.
#[derive(Debug)]
pub(crate) struct Shared {
    state: Mutex<State>,
    driver: Arc<RepairDriver>,
    latch: Arc<Latch>,
}

impl Shared {
    /// A state with no source: it fetches nothing until one is set.
    pub(crate) fn new(copy_wait: Duration, driver: Arc<RepairDriver>, latch: Arc<Latch>) -> Self {
        Self {
            state: Mutex::new(State {
                source: None,
                copy_wait,
                files: BTreeMap::new(),
                at: None,
                attaches: Default::default(),
            }),
            driver,
            latch,
        }
    }

    /// [`Shared::new`] with [`COPY_WAIT`], for a job built without a store.
    #[cfg(test)]
    pub(crate) fn unset() -> Arc<Self> {
        let gauge = Arc::new(super::backup::Gauge::new(Duration::MAX));
        let driver = Arc::new(RepairDriver::new(gauge));
        Arc::new(Self::new(COPY_WAIT, driver, Default::default()))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// From here on damaged files wait for their copies.
    pub(crate) fn set_source(&self, source: Arc<dyn DeepSource>) {
        self.lock().source = Some(source);
    }

    /// Nothing is fetched any more: damaged files are the chunk job's again.
    pub(crate) fn clear_source(&self) {
        self.lock().source = None;
    }

    #[cfg(test)]
    pub(crate) fn has_source(&self) -> bool {
        self.lock().source.is_some()
    }

    /// Whether `f`, taken as damaged, is a candidate: a source is set, `f` is a compacted file with a verified copy,
    /// live or retired under an open loss (Q-12876), and this run has not handed it back.
    pub(crate) fn candidate(&self, c: &Catalogue, f: FileRef) -> bool {
        let s = self.lock();
        s.source.is_some()
            && copyable(c, f).is_some()
            && s.files.get(&f).is_none_or(|t| t.out.is_none())
    }

    /// Whether the chunk job leaves `f` to its copy: a candidate not yet tried, or whose last try the bucket answered
    /// (Q-13025).
    pub(crate) fn awaits(&self, c: &Catalogue, f: FileRef) -> bool {
        self.candidate(c, f) && self.lock().files.get(&f).and_then(|t| t.answered) != Some(false)
    }

    /// Whether the copy of `f` is in place under a name whose sync failed.
    pub(crate) fn unsynced(&self, f: FileRef) -> bool {
        self.lock().files.get(&f).is_some_and(|t| t.unsynced)
    }

    /// The files whose copy this run judged lost or damaged (`NoCopy`).
    pub(crate) fn no_copies(&self) -> Vec<FileRef> {
        let s = self.lock();
        let judged = s.files.iter().filter(|(_, t)| t.out == Some(None));
        judged.map(|(f, _)| *f).collect()
    }

    /// What the tries for `f` in this run have counted.
    #[cfg(test)]
    pub(crate) fn tries_for_test(&self, f: FileRef) -> String {
        let s = self.lock();
        format!("{:?}", s.files.get(&f).map(|t| &t.fetch))
    }

    #[cfg(test)]
    pub(crate) fn heard_for_test(&self, f: FileRef) -> Option<Duration> {
        self.lock().files.get(&f)?.heard
    }

    #[cfg(test)]
    pub(crate) fn hand_back_for_test(&self, f: FileRef) {
        self.lock().files.entry(f).or_default().out = Some(None);
    }

    /// `r` with the repair's state of its file appended, for a damaged compacted file's health reason.
    pub(crate) fn annotate(
        &self,
        r: crate::health::Reason,
        now: Duration,
    ) -> crate::health::Reason {
        use crate::health::Reason::CompactedFileDamaged;
        match r {
            CompactedFileDamaged {
                generation,
                file_id,
                error,
            } => {
                let f = FileRef {
                    kind: kind::COMPACTED,
                    file_id,
                };
                let error = match self.status(f, now) {
                    Some(s) => format!("{error}; {s}"),
                    None => error,
                };
                CompactedFileDamaged {
                    generation,
                    file_id,
                    error,
                }
            }
            r => r,
        }
    }
}

/// The compacted file `f`, live or lost and [`Catalogue::restorable`], and its verified copy, if it has one no finding
/// says the bucket lost or damaged.
fn copyable(c: &Catalogue, f: FileRef) -> Option<RestoredFile> {
    let e = c
        .file(f)
        .filter(|e| f.kind == kind::COMPACTED && (e.is_live() || c.restorable(f).is_some()))
        .filter(|_| c.bucket_finding(f).is_none())?;
    Some(RestoredFile {
        description: e.description.clone(),
        tier: e.tier,
        copy: e.deep.clone()?,
    })
}

impl Writer {
    /// Sets the source and the wait as an attach that passes now, without its thread.
    #[cfg(test)]
    pub(crate) fn set_copy_source(&self, source: Arc<dyn DeepSource>, copy_wait: Duration) {
        self.copy.lock().copy_wait = copy_wait;
        self.copy.attach_tried(self.mono());
        self.copy.attach_passed(Some(self.mono()));
        self.backup.gauge.attached.store(true, Ordering::SeqCst);
        self.copy.set_source(source);
    }

    pub(super) fn mono(&self) -> Duration {
        Duration::from_nanos(self.env.clock.monotonic().0)
    }

    pub(crate) fn copy_shared(&self) -> &Arc<Shared> {
        &self.copy
    }

    /// [`Repairer::step`], without the thread that drives it.
    #[cfg(test)]
    pub(crate) async fn repair_step(&self) -> CopyStep {
        self.repairer().step().await.0
    }
}

/// Reads `path` back from the device against `hash`: whether it matched, or the error that stopped the read.
fn reads_back(fs: &dyn Fs, path: &Path, hash: [u8; 32], wall: i64) -> io::Result<bool> {
    let mut rb = DeviceReadBack::start(fs, path, hash, wall)?;
    loop {
        if let Some(r) = rb.step(PIECE)? {
            return Ok(r.matched);
        }
    }
}

fn identity(fs: &dyn Fs, path: &Path) -> io::Result<Option<FileIdentity>> {
    fs.open(path, OpenMode::Read)?.identity()
}

/// The acknowledgement that clears finding `epoch` of `file` with `outcome`.
fn clearing(file: FileRef, epoch: u64, outcome: u8) -> Body {
    Body::Acknowledgement(Acknowledgement {
        restated: None,
        losses: Vec::new(),
        rebuild: None,
        outcome: Some(outcome),
        restored: None,
        seen: vec![Corruption::File { file, epoch }],
    })
}

/// The start's roll-forward (A.4 S3, I-9, I-10): removes every left `N.copy.tmp`, then settles each kept
/// `N.damaged-<e>` whose finding is still uncleared by comparing `N` with it. Runs before anything plans.
pub(crate) fn roll_forward(
    m: &mut StoreManifest,
    fs: &dyn Fs,
    dir: &Path,
    latch: &Latch,
    made: &MadeWithout,
    wall: i64,
) -> io::Result<()> {
    super::side_names::remove_copies(fs, dir)?;
    settle_log(m.appender().catalogue(), fs, dir)?;
    let data = dir.join(DATA_DIR);
    let entries = match fs.read_dir(&data) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for e in entries {
        let Some((name, epoch)) = parse_kept(&e.name) else {
            continue;
        };
        let Some((g, file_id)) = parse_final(name) else {
            continue;
        };
        let file = FileRef {
            kind: kind::COMPACTED,
            file_id,
        };
        let c = m.appender().catalogue();
        let Some(desc) = c
            .file(file)
            .filter(|x| x.description.generation == g)
            .map(|x| x.description.clone())
        else {
            continue;
        };
        let lost = c.is_lost_file(file);
        if !lost && c.hot_finding(file) != Some(epoch) {
            continue;
        }
        let n = final_path(dir, g, file_id);
        let link = data.join(&e.name);
        // A.4 S3: `N` absent cannot come from the swap; it is a damaged file found missing, as without a copy.
        let Ok(n_id) = identity(fs, &n) else {
            continue;
        };
        let k_id = identity(fs, &link)?;
        // Q-8210: an unknown identity is never read as "different", so it never gives outcome 5.
        let swapped = n_id.is_some() && k_id.is_some() && n_id != k_id;
        let clean = reads_back(fs, &n, desc.hash, wall).is_ok_and(|m| m);
        if lost {
            lost::roll_forward(m, latch, made, &desc, epoch, (swapped, clean), wall)?;
            continue;
        }
        match (swapped, clean) {
            (true, true) => {
                m.append(clearing(file, epoch, OUTCOME_FROM_COPY), wall)
                    .map_err(io::Error::other)?;
                latch.unmark_damaged((g, file_id));
            }
            (false, true) => {
                fs.remove_file(&link)?;
                fs.sync_dir(&data)?;
                m.append(clearing(file, epoch, OUTCOME_READS_CLEAN), wall)
                    .map_err(io::Error::other)?;
                latch.unmark_damaged((g, file_id));
            }
            _ => {}
        }
    }
    Ok(())
}

/// The kept names of log segments at the start: a segment is rebuilt, never copied, so outcomes 4 and 5 are not
/// asked of it. A name that cannot be judged now stays for the next start.
fn settle_log(c: &Catalogue, fs: &dyn Fs, dir: &Path) -> io::Result<()> {
    let log = dir.join(LOG_DIR);
    for e in kvik_log::fs::read_dir_or_absent(fs, &log)?.unwrap_or_default() {
        if let Some((name, epoch)) = parse_kept(&e.name)
            && let Some(f) = segment_of(name)
        {
            let _ = super::repair::rebuild::settle_kept(fs, c, &log.join(name), (f, epoch));
        }
    }
    Ok(())
}

/// The sealed log segment a file name in `log/` gives.
fn segment_of(name: &str) -> Option<FileRef> {
    SegmentName::parse(name)
        .filter(|n| n.sealed)
        .map(|n| FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: n.file_id,
        })
}

/// Removes every kept `N.damaged-<e>` in `data/` and `log/` that [`kept_may_go`] allows, whatever became of its file (I-9,
/// Q-11301); the count removed and whether any kept file is left.
pub(crate) fn remove_kept(
    fs: &dyn Fs,
    dir: &Path,
    c: &Catalogue,
    since_start: Duration,
) -> io::Result<(usize, bool)> {
    let go = |f: FileRef, epoch| kept_may_go(c, f, epoch, since_start);
    let compacted = |name: &str| {
        parse_final(name).map(|(_, file_id)| FileRef {
            kind: kind::COMPACTED,
            file_id,
        })
    };
    let (d, left_d) = super::side_names::remove_kept(fs, &dir.join(DATA_DIR), |n, e| {
        compacted(n).is_some_and(|f| go(f, e))
    })?;
    let (l, left_l) = super::side_names::remove_kept(fs, &dir.join(LOG_DIR), |n, e| {
        segment_of(n).is_some_and(|f| go(f, e))
    })?;
    Ok((d + l, left_d || left_l))
}

/// Removes the kept files that may go and says when to look again while one is left (Q-11114): at the grace
/// hour's end, then hourly. A kept name has a finding and findings are never forgotten, so a store without one
/// lists nothing.
pub(crate) fn sweep_kept(
    fs: &dyn Fs,
    dir: &Path,
    c: &Catalogue,
    since_start: Duration,
) -> Option<Duration> {
    let any = c.findings().any(|f| matches!(f, Corruption::File { .. }));
    let left = any && remove_kept(fs, dir, c, since_start).is_ok_and(|(_, left)| left);
    let grace = super::compact::job::GRACE;
    left.then(|| {
        if since_start < grace {
            grace - since_start
        } else {
            grace
        }
    })
}

/// The kept file of finding `epoch` of `desc` relative to the store directory, for `attention()` (Q-11113).
pub(crate) fn kept_name(desc: &FileDescription, epoch: u64) -> Option<std::path::PathBuf> {
    let root = Path::new("");
    let n = match desc.kind {
        kind::COMPACTED => final_path(root, desc.generation, desc.file_id),
        kind::LOG_SEGMENT => {
            super::release_executor::segment_path(root, desc.generation, desc.file_id)
        }
        _ => return None,
    };
    Some(kept(&n, epoch))
}

fn quarantine_of(desc: &FileDescription) -> Body {
    Quarantine {
        file: desc.clone(),
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::Deep,
    }
    .to_body()
}

fn tmp_path(dir: &Path, desc: &FileDescription) -> std::path::PathBuf {
    copy_tmp(&final_path(dir, desc.generation, desc.file_id))
}
