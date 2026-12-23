//! Repair of a damaged compacted file from its verified copy (restore-83 2.4 and A.4): the three-phase swap, the
//! start's roll-forward by identity and the removal of the kept file.
// Backup attach (roadmap 8.1d) sets the source and drives `repair_step`; until then only tests do.
#![cfg_attr(not(test), allow(dead_code))]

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
use super::loss::Latch;
use super::manifest::StoreManifest;
use super::release::DeviceReadBack;
use super::side_names::{copy_tmp, kept, kept_may_go, parse_kept};
use super::*;
use kvik_files::name::parse_compacted as parse_final;

mod swap;

/// `repair.copy_wait`'s default (A.4 S4).
pub(crate) const COPY_WAIT: Duration = Duration::from_secs(3_600);

/// Bytes one read-back piece reads.
const PIECE: usize = 1 << 20;

/// Health text for a file system that refuses `hard_link` (Q-10862).
pub(crate) const NO_LINKS: &str = "the file system makes no second names";
/// Health text for a file system whose files give no identity (Q-10862, Q-8210).
pub(crate) const NO_IDENTITY: &str = "the file system gives files no identity";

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

/// One file's tries in this run (Q-82, Q-8174).
#[derive(Debug, Default)]
struct Tries {
    fetch: FetchState,
    /// Since when the bucket has not answered; any answer clears it (Q-10860).
    unanswered_since: Option<Duration>,
    /// Handed back for this run: `NoCopy`, or the reason the store refuses.
    out: Option<Option<String>>,
    /// The last step's reason, for health.
    status: Option<String>,
}

/// Phase 2's result, swapped in by the next step (A.4 S3c).
#[derive(Debug)]
struct Pending {
    file: FileRef,
    epoch: u64,
    path: std::path::PathBuf,
    tmp: Option<FileIdentity>,
}

#[derive(Default)]
struct State {
    source: Option<Arc<dyn DeepSource>>,
    copy_wait: Duration,
    files: BTreeMap<FileRef, Tries>,
    pending: Option<Pending>,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("source", &self.source.is_some())
            .field("files", &self.files)
            .field("pending", &self.pending)
            .finish()
    }
}

/// The repair's state for this process run, shared by the writer and the chunk job.
#[derive(Debug, Default)]
pub(crate) struct Shared(Mutex<State>);

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        lock(&self.0)
    }

    /// Whether `f`, taken as damaged, is a candidate: a source is set, `f` is a live compacted file with a verified
    /// copy, and this run has not handed it back (restore-83 2.4 Which files).
    pub(crate) fn candidate(&self, c: &Catalogue, f: FileRef) -> bool {
        let s = self.lock();
        s.source.is_some()
            && copyable(c, f).is_some()
            && s.files.get(&f).is_none_or(|t| t.out.is_none())
    }

    /// `LostRefusal::Backup` (A.4 S4): a candidate the bucket has not left unanswered for `copy_wait` in a row.
    pub(crate) fn refuses_loss(&self, c: &Catalogue, f: FileRef, now: Duration) -> bool {
        if !self.candidate(c, f) {
            return false;
        }
        let s = self.lock();
        let waited = s
            .files
            .get(&f)
            .and_then(|t| t.unanswered_since)
            .is_some_and(|t| now.saturating_sub(t) >= s.copy_wait);
        !waited
    }

    /// The files whose copy this run judged lost or damaged (`NoCopy`).
    pub(crate) fn no_copies(&self) -> Vec<FileRef> {
        let s = self.lock();
        let judged = s.files.iter().filter(|(_, t)| t.out == Some(None));
        judged.map(|(f, _)| *f).collect()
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

    /// The repair's state of `f` for health (Q-10862): why it waits or was refused, and what is left of the wait.
    pub(crate) fn status(&self, f: FileRef, now: Duration) -> Option<String> {
        let s = self.lock();
        s.source.as_ref()?;
        let t = s.files.get(&f)?;
        let why = t.status.clone()?;
        Some(match t.unanswered_since {
            Some(since) => {
                let left = s.copy_wait.saturating_sub(now.saturating_sub(since));
                if left.is_zero() {
                    format!("{why}; the copy wait has passed, so the file may be recorded lost")
                } else {
                    format!(
                        "{why}; recording the file lost is refused for {}s more",
                        left.as_secs()
                    )
                }
            }
            None => why,
        })
    }
}

/// The live compacted file `f` and its verified copy, if it has one no finding says the bucket lost or damaged.
fn copyable(c: &Catalogue, f: FileRef) -> Option<RestoredFile> {
    let e = c
        .file(f)
        .filter(|e| e.is_live() && f.kind == kind::COMPACTED)
        .filter(|_| c.bucket_finding(f).is_none())?;
    Some(RestoredFile {
        description: e.description.clone(),
        tier: e.tier,
        copy: e.deep.clone()?,
    })
}

impl Writer {
    /// Sets the source of verified copies and `repair.copy_wait` (until backup attach, 8.1d, sets them).
    pub(crate) fn set_copy_source(&self, source: Arc<dyn DeepSource>, copy_wait: Duration) {
        {
            let mut s = self.copy.lock();
            s.source = Some(source);
            s.copy_wait = copy_wait;
        }
        if let Some(j) = &self.job_task {
            lock(j).copy = Some(self.copy.clone());
        }
    }

    pub(crate) fn copy_shared(&self) -> &Arc<Shared> {
        &self.copy
    }

    pub(super) fn mono(&self) -> Duration {
        Duration::from_nanos(self.env.clock.monotonic().0)
    }

    /// The candidates now: damaged by the latch or a reason 1 record, and [`Shared::candidate`].
    fn copy_candidates(&self, c: &Catalogue) -> Vec<FileRef> {
        let marks = self.marks(c);
        Damaged::of(marks.iter().copied(), c)
            .iter()
            .copied()
            .filter(|f| marks.contains(f) || c.damaged_on_hot(*f))
            .filter(|f| self.copy.candidate(c, *f))
            .collect()
    }

    /// One step of the repair from a copy (A.4): phase 3 for a file phase 2 fetched, else phases 1 and 2 for the
    /// first candidate whose next try is due. Nothing runs while the store cannot write.
    pub(crate) async fn repair_step(&self) -> CopyStep {
        if self.writable().is_err() {
            return CopyStep::Idle;
        }
        let pending = self.copy.lock().pending.take();
        if let Some(p) = pending {
            let step = self.swap_in(p);
            self.note(&step);
            return step;
        }
        let now = self.mono();
        let Some((file, source)) = self.next_candidate(now) else {
            return CopyStep::Idle;
        };
        let step = self.fetch_copy(file, &*source, now).await;
        self.note(&step);
        step
    }

    fn next_candidate(&self, now: Duration) -> Option<(RestoredFile, Arc<dyn DeepSource>)> {
        let slot = self.manifest.as_ref()?.slot.clone()?;
        let d = slot.wait().ok()?;
        let c = d.appender().catalogue();
        let s = self.copy.lock();
        let source = s.source.clone()?;
        drop(s);
        let cands = self.copy_candidates(c);
        let s = self.copy.lock();
        let f = cands
            .into_iter()
            .find(|f| s.files.get(f).is_none_or(|t| t.fetch.not_before() <= now))?;
        Some((copyable(c, f)?, source))
    }

    /// Records what a step found for its file.
    fn note(&self, step: &CopyStep) {
        let mut s = self.copy.lock();
        let (file, status) = match step {
            CopyStep::Idle | CopyStep::Swapped { .. } => return,
            CopyStep::Fetched { file } => (*file, None),
            CopyStep::Waiting { file, reason } => {
                (*file, Some(format!("repair from a copy waits: {reason}")))
            }
            CopyStep::NoCopy { file } => {
                (*file, Some("no verified copy could be fetched".to_string()))
            }
            CopyStep::Refused { file, reason } => {
                (*file, Some(format!("no repair from a copy: {reason}")))
            }
        };
        let t = s.files.entry(file).or_default();
        t.status = status;
        match step {
            CopyStep::NoCopy { .. } => t.out = Some(None),
            CopyStep::Refused { reason, .. } => t.out = Some(Some(reason.clone())),
            _ => {}
        }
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
        if c.hot_finding(file) != Some(epoch) {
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
