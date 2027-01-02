//! The store's health reasons (`spec.md` §11 Health), built from parts that never hold the writer, so that
//! `Store::health` and the status file (`format.md` A.18) give the same ones.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, TryLockError};
use std::time::Duration;

use kvik_log::directory::status::{health, reason};
use kvik_log::fs::OpenMode;
use kvik_log::manifest::LONG_MANIFEST_FILE;
use kvik_log::writer::STATUS_INTERVAL;

use super::acks::Acks;
use super::manifest::unlisted::{Unlisted, Waiting};
use super::manifest::{DamagedSegments, Rebuilds};
use super::{Counters, backup, compact, lock, loss, pos, repair_copy, scrub, tree, waiting};
use crate::config::Limits;
use crate::disk::{Look, Watch as DiskWatch};
use crate::error::Wait;
use crate::health::{LossKind, PathStats, Reason, SetAsideReport};

/// How long the hook keeps the manifest's length.
const HOUR: Duration = Duration::from_secs(3_600);

/// What the reasons are built from. The writer owns every part too, and no part holds the writer.
#[derive(Debug)]
pub(crate) struct Sources {
    /// The loss reports, and with them the clock, the acknowledgements, the latch, the log and the hub.
    pub(crate) reports: Arc<loss::Reports>,
    pub(crate) counters: Arc<Mutex<Counters>>,
    /// `None` with no manifest writer.
    pub(crate) rebuilds: Option<Arc<Mutex<Rebuilds>>>,
    /// The damaged segments the catalogue names; `None` with no manifest writer.
    pub(crate) damaged: Option<Arc<Mutex<DamagedSegments>>>,
    /// `ManifestHeld`, fixed at the open.
    pub(crate) held: Option<Reason>,
    /// The manifest takes records, so the acknowledgements name every recorded loss.
    pub(crate) appends: bool,
    pub(crate) tree: Option<Arc<tree::Job>>,
    pub(crate) job: Option<compact::job::Reports>,
    pub(crate) scrub: Option<Arc<scrub::Handle>>,
    pub(crate) copy: Arc<repair_copy::Shared>,
    pub(crate) set_aside: Vec<SetAsideReport>,
    pub(crate) limits: Limits,
    pub(crate) disk: Mutex<DiskWatch>,
    pub(crate) backup: Arc<backup::Backup>,
    /// The calls that wait before they are queued.
    pub(crate) calls: Arc<waiting::Waiting>,
    pub(crate) last: Mutex<Last>,
}

/// The answers kept for the status file, which may neither wait nor read the log at each look.
#[derive(Debug, Default)]
pub(crate) struct Last {
    losses: Option<(Seen, Losses)>,
    filling: Option<Reason>,
    /// The manifest's length and when it was taken.
    manifest: Option<(Duration, u64)>,
}

/// What a loss answer was made from, and when.
#[derive(Clone, Debug)]
struct Seen {
    latch: (usize, usize, usize),
    acks: Acks,
    failed: bool,
    at: Duration,
}

/// The open losses, and why more may go unreported.
#[derive(Clone, Debug, Default)]
struct Losses {
    open: Vec<Reason>,
    error: Option<String>,
}

/// The deliverer's counts of decisions made without data and of regions nothing stands for (Q-750, Q-929), and a
/// window put off for long (Q-13583).
#[derive(Clone, Debug, Default)]
struct Unchecked {
    deliveries: u64,
    evaluations: u64,
    regions: u64,
    deferral: Option<Reason>,
}

/// Who asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    /// A caller: every answer is as of now, waited for and read.
    Caller,
    /// The seal hook, once a second on the maintenance thread: keeps an answer it cannot have at once, takes only
    /// locks held briefly and never across file work, and writes nothing but the hour's growth sample (Q-8650).
    Hook,
}

impl Sources {
    /// Every reason now, for a caller.
    pub(crate) fn now(&self) -> Vec<Reason> {
        let losses = self.losses_now();
        self.reasons(Ask::Caller, losses)
    }

    /// Every reason for the status file: losses as of the last change seen or the last [`STATUS_INTERVAL`] (Q-13228).
    /// `None` while the losses were never read. It can read the log and write the growth sample, so never after a fault.
    pub(crate) fn kept(&self) -> Option<Vec<Reason>> {
        let losses = self.losses_kept()?;
        Some(self.reasons(Ask::Hook, losses))
    }

    /// A hook takes the length once an hour.
    fn manifest_long(&self, ask: Ask, mono: Duration) -> Option<Reason> {
        let kept = lock(&self.last).manifest;
        let bytes = match (ask, kept) {
            (Ask::Hook, Some((at, bytes))) if mono.saturating_sub(at) < HOUR => bytes,
            _ => {
                let path = self.reports.dir.join(kvik_files::MANIFEST);
                let f = self.reports.env.fs.open(&path, OpenMode::Read);
                let bytes = f.and_then(|f| f.len()).unwrap_or(0);
                lock(&self.last).manifest = Some((mono, bytes));
                bytes
            }
        };
        (bytes >= LONG_MANIFEST_FILE).then_some(Reason::ManifestLong { bytes })
    }

    fn reasons(&self, ask: Ask, losses: Losses) -> Vec<Reason> {
        let r = &*self.reports;
        let mut out: Vec<Reason> = Vec::new();
        let rebuilt = self.rebuilds.as_ref().and_then(|b| lock(b).unacknowledged);
        out.extend(
            rebuilt.map(|(epoch, provisional)| Reason::ManifestRebuilt { epoch, provisional }),
        );
        out.extend(self.held.clone());
        let log = r.log.reasons();
        let unlisted = self.unlisted();
        out.extend(log.iter().cloned().map(super::status::health_reason));
        out.extend(unlisted.blocked(&log));
        // The file follows the log's own reasons for a wait (Q-13311).
        if ask == Ask::Caller {
            self.calls_wait(&mut out);
        }
        // Q-750, Q-755, Q-929: decisions made this run without data that could not be read, and damaged regions no
        // lost range and no report of the process stands for, from their own counts (not `duplicates_unchecked`,
        // which a fact on no local tier also raises).
        let (readings, start_regions, unreadable) = {
            let c = lock(&self.counters);
            (
                c.unchecked_readings,
                c.start_regions,
                c.start_unreadable.clone(),
            )
        };
        // Holes, until the records speak for them (Q-13018).
        for file_id in unreadable.into_iter().chain(r.latch.unreadable_holes()) {
            let u = Reason::SegmentUnreadable { file_id };
            if !out.contains(&u) {
                out.push(u);
            }
        }
        out.extend(r.latch.stray_reasons());
        out.extend(losses.open);
        out.extend(lock(&r.acks).suspect_reason(&r.repair, r.env.clock.wall().0));
        out.extend(losses.error.map(|error| Reason::LossesUnknown { error }));
        out.extend(self.set_aside.iter().cloned().map(Reason::SetAside));
        let d = self.unchecked();
        let regions = start_regions + d.regions;
        if readings + d.deliveries + d.evaluations + regions > 0 {
            out.push(Reason::LocalDataUnreadable {
                readings,
                deliveries: d.deliveries,
                evaluations: d.evaluations,
                regions,
            });
        }
        let slow = r.hub.upgrade().and_then(|h| h.slow_cursor_write());
        out.extend(slow.map(|(consumer, waited)| Reason::CursorWriteSlow { consumer, waited }));
        out.extend(d.deferral);
        let behind = self.tree.as_ref().and_then(|t| t.behind());
        out.extend(behind.map(|cause| Reason::TreeBehind { cause }));
        let wall = r.env.clock.wall().0;
        let behind = self.job.as_ref().and_then(|j| lock(j).behind(wall));
        out.extend(behind.map(|(lag, cause)| Reason::CompactionBehind { lag, cause }));
        let mark_held = out
            .iter()
            .any(|r| matches!(r, Reason::DiskLow { .. } | Reason::DiskCritical { .. }));
        out.extend(self.filling(ask, mark_held));
        let mono = self.mono();
        out.extend(self.manifest_long(ask, mono));
        let damaged = r.latch.damage_reasons();
        out.extend(damaged.into_iter().map(|r| self.copy.annotate(r, mono)));
        let attached = self.backup.gauge.attached.load(Ordering::SeqCst);
        let recorded = self.damaged.as_ref();
        let recorded = recorded.map(|d| lock(d).reasons(attached, &r.latch));
        let checked = self.scrub.as_ref().map(|s| s.reasons());
        let absent = Some(self.backup.absent());
        for r in recorded.into_iter().chain(checked).chain(absent).flatten() {
            if !out.contains(&r) {
                out.push(r);
            }
        }
        out.extend(self.backup.reason(&*r.env.clock, unlisted.count(&log)));
        out.extend(self.backup.restore_limit_near());
        out
    }

    /// A full queue is what calls wait for whatever holds the log; a reason of the log's own says more.
    fn calls_wait(&self, out: &mut Vec<Reason>) {
        let named = out.iter().any(|r| matches!(r, Reason::IngestWaiting(_)));
        for w in self.calls.now().reasons {
            let r = Reason::IngestWaiting(w);
            if !(out.contains(&r) || named && w == Wait::QueueFull) {
                out.push(r);
            }
        }
    }

    fn mono(&self) -> Duration {
        Duration::from_nanos(self.reports.env.clock.monotonic().0)
    }

    fn unlisted(&self) -> Arc<Unlisted> {
        self.job
            .as_ref()
            .map(|j| lock(j).unlisted.clone())
            .unwrap_or_default()
    }

    /// The sealed segments no record lists, with their bytes (Q-13029).
    pub(crate) fn waiting(&self) -> Waiting {
        let r = &*self.reports;
        self.unlisted().waiting(&r.log.reasons(), || {
            let log = r.dir.join(kvik_log::store::LOG_DIR);
            super::manifest::listing::sealed_lens(&*r.env.fs, &log)
        })
    }

    fn seen(&self) -> Seen {
        let r = &*self.reports;
        Seen {
            latch: r.latch.marks(),
            acks: lock(&r.acks).clone(),
            failed: false,
            at: self.mono(),
        }
    }

    fn keep(&self, mut seen: Seen, (reports, error): loss::Reported) -> Losses {
        // As this read left it: its own outcome is no change to read again for.
        seen.failed = error.is_some();
        let open = reports
            .into_iter()
            .filter(|l| l.kind == LossKind::DataLost && !l.acknowledged)
            .map(Reason::DataLost)
            .collect();
        let l = Losses { open, error };
        lock(&self.last).losses = Some((seen, l.clone()));
        l
    }

    fn losses_now(&self) -> Losses {
        let seen = self.seen();
        let reported = self.reports.loss_reports();
        self.keep(seen, reported)
    }

    /// No read while the process knows of no loss, once one found none where no acknowledgement names the recorded
    /// losses; otherwise one at a change, or once an interval.
    fn losses_kept(&self) -> Option<Losses> {
        let r = &*self.reports;
        let latch = r.latch.marks();
        let quiet = self.appends && r.start_losses.is_empty() && latch.0 == 0 && !r.failed();
        if quiet && !lock(&r.acks).any_open() {
            return Some(Losses::default());
        }
        let kept = {
            let last = lock(&self.last);
            last.losses.as_ref().map(|(s, l)| {
                let same = s.latch == latch && s.failed == r.failed() && s.acks == *lock(&r.acks);
                let some = !l.open.is_empty() || l.error.is_some();
                let due = some && self.mono() >= s.at.saturating_add(STATUS_INTERVAL);
                (l.clone(), same && !due)
            })
        };
        if let Some((l, true)) = kept {
            return Some(l);
        }
        let seen = self.seen();
        match r.try_loss_reports() {
            Some(reported) => Some(self.keep(seen, reported)),
            None => kept.map(|(l, _)| l),
        }
    }

    fn unchecked(&self) -> Unchecked {
        let Some(hub) = self.reports.hub.upgrade() else {
            return Unchecked::default();
        };
        let ((deliveries, evaluations), deferral) = hub.doubts();
        Unchecked {
            deferral,
            deliveries,
            evaluations,
            regions: hub.regions_unreported(&self.reports.latch),
        }
    }

    fn filling(&self, ask: Ask, mark_held: bool) -> Option<Reason> {
        if ask == Ask::Caller {
            return self.disk_look(mark_held).and_then(|(r, _)| r);
        }
        // Another thread may hold it while it writes a sample.
        let mut disk = match self.disk.try_lock() {
            Ok(d) => d,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return lock(&self.last).filling.clone().filter(|_| !mark_held);
            }
        };
        let r = self
            .look(mark_held)
            .and_then(|l| disk.look(&*self.reports.env.fs, &self.reports.dir, l).0);
        lock(&self.last).filling = r.clone();
        r
    }

    /// The hot path's disk ladder and statistics; `None` with no free-space source (§3).
    pub(crate) fn disk_look(&self, mark_held: bool) -> Option<(Option<Reason>, PathStats)> {
        let l = self.look(mark_held)?;
        let r = &*self.reports;
        Some(lock(&self.disk).look(&*r.env.fs, &r.dir, l))
    }

    /// The hot path's space now.
    fn look(&self, mark_held: bool) -> Option<Look> {
        let r = &*self.reports;
        let kvik_log::fs::Space { free, total } = r.env.fs.space(&r.dir).ok()?;
        let low = &self.limits.disk_low;
        let low_mark =
            kvik_log::fs::low_mark((total > 0).then_some(total), low.percent(), low.bytes);
        let s = r.log.stats();
        let mono = r.env.clock.monotonic().0 / 1_000_000_000;
        Some(Look {
            free,
            total,
            low_mark,
            store_bytes: s.bytes,
            device: r.env.fs.device(&r.dir).ok().flatten(),
            generation: pos(s.durable).generation,
            wall_secs: r.env.clock.wall().0.div_euclid(1_000_000_000),
            mono_secs: i64::try_from(mono).unwrap_or(i64::MAX),
            mark_held,
        })
    }
}

/// The status file's code of `r` (`format.md` A.18); `None` for a store that writes no file.
fn code(r: &Reason) -> Option<u16> {
    Some(match r {
        Reason::DataLost(_) => reason::DATA_LOST,
        Reason::StorageSuspect { .. } => reason::STORAGE_SUSPECT,
        Reason::IngestWaiting(_) => reason::INGEST_WAITING,
        Reason::DiskLow { .. } => reason::DISK_LOW,
        Reason::DiskCritical { .. } => reason::DISK_CRITICAL,
        Reason::FilesRefused { .. } => reason::FILES_REFUSED,
        Reason::ManifestLong { .. } => reason::MANIFEST_LONG,
        Reason::DiskFilling { .. } => reason::DISK_FILLING,
        Reason::SealBlocked { .. } => reason::SEAL_BLOCKED,
        Reason::SegmentDamaged { .. } => reason::SEGMENT_DAMAGED,
        Reason::SegmentUnreadable { .. } => reason::SEGMENT_UNREADABLE,
        Reason::ListingBlocked { .. } => reason::LISTING_BLOCKED,
        Reason::ManifestRebuilt { .. } => reason::MANIFEST_REBUILT,
        Reason::ManifestHeld { .. } => reason::MANIFEST_HELD,
        Reason::BackupStalled { .. } => reason::BACKUP_STALLED,
        Reason::BackupRefused(_) => reason::BACKUP_REFUSED,
        Reason::RestoreLimitNear { .. } => reason::RESTORE_LIMIT_NEAR,
        Reason::SetAside(_) => reason::SET_ASIDE,
        Reason::LossesUnknown { .. } => reason::LOSSES_UNKNOWN,
        Reason::LocalDataUnreadable { .. } => reason::LOCAL_DATA_UNREADABLE,
        Reason::TreeBehind { .. } => reason::TREE_BEHIND,
        Reason::CompactionBehind { .. } => reason::COMPACTION_BEHIND,
        Reason::CompactedFileDamaged { .. } => reason::COMPACTED_FILE_DAMAGED,
        Reason::StrayFile { .. } => reason::STRAY_FILE,
        Reason::CursorWriteSlow { .. } => reason::CURSOR_WRITE_SLOW,
        Reason::Superseded { .. } => return None,
        Reason::WindowDeferred { .. } | Reason::Other { .. } | Reason::ClockSkew(_) => {
            reason::OTHER
        }
    })
}

/// How long an ingest wait lasts before it raises the status file's level (Q-13678).
const WAIT_ATTENTION: Duration = Duration::from_secs(10);

/// The level and the ascending codes the status file carries for `reasons`, with ingest waiting for `waited`: a reason
/// that is information only (Q-13226), or an ingest wait shorter than [`WAIT_ATTENTION`], is a code and leaves the
/// level.
pub(crate) fn status(reasons: &[Reason], waited: Duration) -> (u8, Vec<u16>) {
    let mut codes: Vec<u16> = reasons.iter().filter_map(code).collect();
    codes.sort_unstable();
    codes.dedup();
    let raises = |r: &Reason| match r {
        Reason::IngestWaiting(_) => waited >= WAIT_ATTENTION,
        r => r.needs_attention(),
    };
    let critical = [reason::DISK_CRITICAL, reason::FILES_REFUSED];
    let level = if critical.iter().any(|c| codes.contains(c)) {
        health::CRITICAL
    } else if reasons.iter().any(raises) {
        health::DEGRADED
    } else {
        health::OK
    };
    (level, codes)
}

#[cfg(test)]
mod look_cost;
#[cfg(test)]
pub(crate) mod tests;
