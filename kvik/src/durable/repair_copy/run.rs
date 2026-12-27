//! What steps the repair from a copy, and the times between its tries. It holds the store's shared parts and never the
//! [`Writer`]: the store's last handle ends the store on its owner's thread (`docs/api.md` Handles and life cycle).

use super::super::compact::job::Compactor;
use super::super::deliver::Hub;
use super::super::lost_file;
use super::super::manifest::{Bell, Rebuilds, Slot};
use super::super::repair::driver::RepairDriver;
use super::*;

/// The wait between lookups of an object that is there while its download is put off (Q-11302).
pub(super) const LOOK_AGAIN: Duration = Duration::from_secs(300);
/// The first and the longest wait for a download after a copy could not be written, synced or read here.
const GET_AGAIN: (Duration, Duration) = (Duration::from_secs(60), Duration::from_secs(3_600));
/// The first and the longest wait for the swap of a kept copy.
const SWAP_AGAIN: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(300));

/// `first`, doubled for each failure after the first, up to `most`.
fn back_off((first, most): (Duration, Duration), failures: u32) -> Duration {
    let factor = 1u32
        .checked_shl(failures.saturating_sub(1))
        .unwrap_or(u32::MAX);
    first.saturating_mul(factor).min(most)
}

impl Tries {
    /// A download could not be kept here: lookups go on, so that the bucket's answers are heard.
    pub(super) fn get_failed(&mut self, now: Duration) {
        self.failures = self.failures.saturating_add(1);
        self.get_at = now.saturating_add(back_off(GET_AGAIN, self.failures));
        self.look_at = self.get_at.min(now.saturating_add(LOOK_AGAIN));
    }

    /// The object is there and its download is put off.
    pub(super) fn put_off(&mut self, now: Duration) {
        let next = now.saturating_add(LOOK_AGAIN);
        self.look_at = if self.get_at > now {
            next.min(self.get_at)
        } else {
            next
        };
    }

    pub(super) fn swap_failed(&mut self, now: Duration) {
        self.failures = self.failures.saturating_add(1);
        self.swap_at = now.saturating_add(back_off(SWAP_AGAIN, self.failures));
    }

    /// When the file's next try is due.
    fn due(&self) -> Duration {
        match self.copy {
            Some(_) => self.swap_at,
            None => self.fetch.not_before().max(self.look_at),
        }
    }
}

/// See the module documentation.
pub(crate) struct Repairer {
    pub(super) fs: Arc<dyn Fs>,
    pub(super) dir: std::path::PathBuf,
    pub(super) clock: Arc<dyn crate::env::Clock>,
    pub(super) slot: Option<Arc<Slot>>,
    rebuilds: Option<Arc<Mutex<Rebuilds>>>,
    pub(super) job: Option<Arc<Mutex<Compactor>>>,
    pub(super) latch: Arc<Latch>,
    pub(super) copy: Arc<Shared>,
    reports: Arc<super::super::loss::Reports>,
    pub(super) driver: Arc<RepairDriver>,
    pub(super) made: MadeWithout,
    /// Free space a download leaves.
    pub(super) disk_critical: u64,
    closed: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
    superseded: Arc<Mutex<Option<u32>>>,
    own_fault: Arc<Mutex<Option<LogFault>>>,
    hub: Option<Arc<Hub>>,
    log: Option<kvik_log::writer::Watch>,
}

impl std::fmt::Debug for Repairer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Repairer")
            .field("copy", &self.copy)
            .finish_non_exhaustive()
    }
}

impl Writer {
    pub(crate) fn repairer(&self) -> Repairer {
        Repairer {
            fs: self.env.fs.clone(),
            dir: self.dir.clone(),
            clock: self.env.clock.clone(),
            slot: self.manifest.as_ref().and_then(|m| m.slot.clone()),
            rebuilds: self.manifest.as_ref().map(|m| m.rebuilds.clone()),
            job: self.job_task.clone(),
            latch: self.latch.clone(),
            copy: self.copy.clone(),
            reports: self.reports.clone(),
            driver: self.driver.clone(),
            made: self.made.clone(),
            disk_critical: self.limits.disk_critical,
            closed: self.closed.clone(),
            dropped: self.dropped.clone(),
            superseded: self.backup.superseded_cell(),
            own_fault: self.own_fault.clone(),
            hub: self.hub.clone(),
            log: self.log().as_ref().map(Log::watch),
        }
    }
}

/// What a step works on.
enum Due {
    Swap(Pending),
    Fetch(Box<RestoredFile>, Arc<dyn DeepSource>),
    /// Nothing before this, or nothing at all.
    Later(Option<Duration>),
}

impl Repairer {
    pub(super) fn now(&self) -> Duration {
        Duration::from_nanos(self.clock.monotonic().0)
    }

    pub(super) fn writable(&self) -> bool {
        !self.closed.load(Ordering::SeqCst)
            && !self.dropped.load(Ordering::SeqCst)
            && lock(&self.superseded).is_none()
            && lock(&self.own_fault).is_none()
            && self.hub.as_ref().is_none_or(|h| lock(&h.fault).is_none())
            && self.log.as_ref().is_none_or(|l| l.fault().is_none())
    }

    fn held(&self) -> bool {
        self.rebuilds.as_ref().is_some_and(|r| lock(r).holds)
    }

    pub(super) fn marks(&self, c: &Catalogue) -> Vec<FileRef> {
        lost_file::marks(&self.latch, c)
    }

    /// The candidates now: damaged by the latch or a reason 1 record, and [`Shared::candidate`].
    pub(super) fn copy_candidates(&self, c: &Catalogue) -> Vec<FileRef> {
        let marks = self.marks(c);
        Damaged::of(marks.iter().copied(), c)
            .iter()
            .copied()
            .filter(|f| marks.contains(f) || c.damaged_on_hot(*f))
            .filter(|f| self.copy.candidate(c, *f))
            .collect()
    }

    /// One step: one swap of a copy written before, or one lookup and at most one download, for the first file due;
    /// and how long until another is, if one is known. Nothing while the store cannot write or its manifest is held.
    pub(crate) async fn step(&self) -> (CopyStep, Option<Duration>) {
        let (now, held) = (self.now(), self.held());
        self.copy.turn(held, now);
        if !self.writable() || held {
            return (CopyStep::Idle, None);
        }
        let step = match self.next_due(now) {
            Due::Later(at) => return (CopyStep::Idle, at.map(|t| t.saturating_sub(now))),
            Due::Swap(p) => {
                self.copy.lock().at = Some(p.file);
                self.swap(p, now)
            }
            Due::Fetch(file, source) => {
                self.copy.lock().at = Some(file.description.file_ref());
                self.fetch_copy(*file, &*source, now).await
            }
        };
        self.note(&step);
        if matches!(step, CopyStep::Swapped { .. }) && self.writable() {
            // One refused here is given again by the driver's step.
            let slot = self.slot.as_ref();
            let _ = slot.map(|s| self.reports.close_restored(|| s.wait()));
        }
        self.copy.lock().at = None;
        (step, Some(Duration::ZERO))
    }

    fn next_due(&self, now: Duration) -> Due {
        let kept = {
            let s = self.copy.lock();
            if s.source.is_none() {
                return Due::Later(None);
            }
            let mut kept = s.files.values().filter(|t| t.swap_at <= now);
            kept.find_map(|t| t.copy.clone())
        };
        if let Some(p) = kept {
            return Due::Swap(p);
        }
        let Some(Ok(d)) = self.slot.as_ref().map(Slot::wait) else {
            return Due::Later(None);
        };
        let c = d.appender().catalogue();
        let cands = self.copy_candidates(c);
        let s = self.copy.lock();
        let due = |f: &FileRef| s.files.get(f).map_or(Duration::ZERO, Tries::due);
        let Some(f) = cands.into_iter().min_by_key(|f| (due(f), *f)) else {
            return Due::Later(None);
        };
        if due(&f) > now {
            return Due::Later(Some(due(&f)));
        }
        match (copyable(c, f), s.source.clone()) {
            (Some(file), Some(source)) => Due::Fetch(Box::new(file), source),
            _ => Due::Later(None),
        }
    }

    /// Records what a step found for its file.
    fn note(&self, step: &CopyStep) {
        let (file, status) = match step {
            CopyStep::Idle | CopyStep::Swapped { .. } => return,
            CopyStep::Fetched { file } => (*file, None),
            CopyStep::Waiting { file, reason } => {
                (*file, Some(format!("repair from a copy waits: {reason}")))
            }
            CopyStep::NoCopy { file } => (*file, Some(NO_COPY.to_string())),
            CopyStep::Refused { file, reason } => {
                (*file, Some(format!("no repair from a copy: {reason}")))
            }
        };
        let mut s = self.copy.lock();
        let t = s.files.entry(file).or_default();
        t.status = status;
        match step {
            CopyStep::NoCopy { .. } => {
                t.out = Some(None);
                t.judged = Some(self.clock.wall().0);
            }
            CopyStep::Refused { reason, .. } => t.out = Some(Some(reason.clone())),
            _ => return,
        }
        drop(s);
        if matches!(step, CopyStep::NoCopy { .. })
            && let Some(Ok(d)) = self.slot.as_ref().map(Slot::wait)
        {
            self.driver.refresh(d.appender().catalogue(), vec![file]);
        }
        if let Some(j) = &self.job {
            lock(j).replan();
        }
    }

    /// A step panicked with `text`: the file it was at is handed back; with none, repairs end for this run.
    pub(crate) fn panicked(&self, text: &str) {
        let at = self.copy.lock().at.take();
        match at {
            Some(file) => {
                self.drop_copy(file);
                self.note(&CopyStep::Refused {
                    file,
                    reason: format!("the repair stopped: {text}"),
                });
            }
            None => self.end(),
        }
    }

    /// From here on damaged files wait for `source`, and each new mark rings `bell`.
    pub(crate) fn begin(&self, source: Arc<dyn DeepSource>, bell: Arc<Bell>) {
        self.copy.set_source(source);
        self.latch.ring_at_marks(Some(bell));
    }

    /// Ends the repairs of this run: no source is left, nor a copy not swapped in.
    pub(crate) fn end(&self) {
        self.latch.ring_at_marks(None);
        self.copy.clear_source();
        let kept: Vec<FileRef> = self.copy.lock().files.keys().copied().collect();
        kept.into_iter().for_each(|f| self.drop_copy(f));
        // Damaged files are the chunk job's from here on.
        if let Some(j) = self
            .job
            .as_ref()
            .filter(|_| !self.latch.damaged().is_empty())
        {
            lock(j).replan();
        }
    }

    /// Removes the copy kept for `f`, if one is.
    pub(super) fn drop_copy(&self, f: FileRef) {
        let kept = self
            .copy
            .lock()
            .files
            .get_mut(&f)
            .and_then(|t| t.copy.take());
        if let Some(p) = kept {
            let _ = self.fs.remove_file(&p.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_doubles_from_its_first_to_its_longest() {
        let m = |n| back_off(GET_AGAIN, n).as_secs() / 60;
        assert_eq!(
            (1..=8).map(m).collect::<Vec<_>>(),
            [1, 2, 4, 8, 16, 32, 60, 60]
        );
        assert_eq!(back_off(SWAP_AGAIN, u32::MAX), SWAP_AGAIN.1);
    }
}
