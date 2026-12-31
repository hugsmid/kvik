//! The writer's loss reports and the driver's closing step, over what they read and nothing else, so that the
//! maintenance thread runs them without holding the writer (Q-12045).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError, Weak};

use super::{Latch, Watch, identities, merge, unserved};
use crate::config::{RepairAcknowledge, RepairConfig};
use crate::durable::acks::Acks;
use crate::durable::manifest::{Busy, DriveError, Driver};
use crate::durable::repair::driver::RepairDriver;
use crate::durable::{ReaderSlot, deliver, lock, read, reader, repair, repair_copy, start};
use crate::env::Env;
use crate::health::{LossKind, LossReport};
use kvik_log::writer::Fault as LogFault;

#[cfg(test)]
thread_local! {
    /// Set by tests: run once by this thread's next repair step, between its read of the losses and its append, or by
    /// its next `repair_done`, between its read of them and its note.
    pub(crate) static LOSSES_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// See the module documentation. The writer owns every part too; the hub is only watched, so no thread of the log
/// can be its last owner.
#[derive(Debug)]
pub(crate) struct Reports {
    pub(crate) dir: PathBuf,
    pub(crate) env: Env,
    pub(crate) store_id: [u8; 16],
    pub(crate) watch: Arc<Mutex<Watch>>,
    pub(crate) reader: ReaderSlot,
    /// The losses the start found and could not record (`spec.md` §3 Order of a start, step 3).
    pub(crate) start_losses: Vec<LossReport>,
    pub(crate) latch: Arc<Latch>,
    pub(crate) acks: Arc<Mutex<Acks>>,
    pub(crate) repair: RepairConfig,
    pub(crate) driver: Arc<RepairDriver>,
    pub(crate) copy: Arc<repair_copy::Shared>,
    pub(crate) closed: Arc<AtomicBool>,
    pub(crate) dropped: Arc<AtomicBool>,
    pub(crate) own_fault: Arc<Mutex<Option<LogFault>>>,
    pub(crate) log: kvik_log::writer::Watch,
    pub(crate) hub: Weak<deliver::Hub>,
    /// Whether the files could not be read when the reports were last asked for.
    pub(crate) failed: AtomicBool,
}

/// The loss reports, and why the files could not be read, if they could not.
pub(crate) type Reported = (Vec<LossReport>, Option<String>);

type Held = (
    Vec<LossReport>,
    Option<String>,
    Option<Arc<read::chunks::Chunks>>,
);

/// `m` taken, or `None` while another thread holds it.
fn try_lock<T>(m: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match m.try_lock() {
        Ok(g) => Some(g),
        Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// Why the closing step wrote less than was due.
#[derive(Debug)]
pub(crate) enum StepError {
    /// The manifest could not be taken.
    Busy(Busy),
    /// A closing record was refused or failed.
    Refused(DriveError),
}

impl Reports {
    /// Whether the store writes nothing more: closed, dropped or faulted.
    pub(crate) fn stopped(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
            || self.dropped.load(Ordering::SeqCst)
            || lock(&self.own_fault).is_some()
            || self.hub.upgrade().is_some_and(|h| lock(&h.fault).is_some())
            || self.log.fault().is_some()
    }

    /// Every loss report this process holds, and why the files could not be read, if they could not: the reports
    /// the files hold, then those of the start that could not record them, then those of this process's reads,
    /// less the positions live compacted files serve (Q-10445). The files' reports come from the loss watch after
    /// it caught up (Q-926, Q-927).
    pub(crate) fn loss_reports(&self) -> Reported {
        self.less_served(self.held_reports())
    }

    /// [`Reports::loss_reports`] without waiting for another thread; `None` while one reads the log for them.
    pub(crate) fn try_loss_reports(&self) -> Option<Reported> {
        let reader = try_lock(&self.reader).and_then(|r| r.clone());
        let watch = try_lock(&self.watch)?;
        Some(self.less_served(self.held_from(watch, || reader)))
    }

    /// Whether the last answer named an error.
    pub(crate) fn failed(&self) -> bool {
        self.failed.load(Ordering::SeqCst)
    }

    fn less_served(&self, (mut out, error, chunks): Held) -> Reported {
        if out.iter().any(|l| l.kind == LossKind::DataLost)
            && let Some(chunks) = chunks.or_else(|| {
                read::chunks::Chunks::try_read(&*self.env.fs, &self.dir, &self.store_id, u64::MAX)
                    .ok()
                    .map(Arc::new)
            })
        {
            unserved(&mut out, &chunks, &|f| self.latch.serves(f));
        }
        (out, error)
    }

    /// The reports of [`Reports::loss_reports`] with served positions kept, and the watch's catalogue view.
    pub(crate) fn held_reports(&self) -> Held {
        self.held_from(lock(&self.watch), || lock(&self.reader).clone())
    }

    fn held_from(
        &self,
        mut w: MutexGuard<'_, Watch>,
        reader: impl FnOnce() -> Option<Arc<reader::DurableReader>>,
    ) -> Held {
        let (read, records, latched, chunks) = {
            let read = match self.catch_up(&mut w) {
                Ok(()) => Ok(w.reports()),
                Err(e) => Err(reader::query_error(&self.dir, e)),
            };
            let chunks = w.chunks(&*self.env.fs, &self.dir, &self.store_id);
            let latched = self.latch.found_unrecorded(w.recorded());
            let records = identities(w.recorded());
            drop(w);
            (read, records, latched, chunks)
        };
        let (read, error) = match read {
            Ok(v) => (v, None),
            Err(e) => (Vec::new(), Some(e.to_string())),
        };
        // Q-11596: the watch passes over a removed segment the compacted files serve; the process's reader does not.
        let error = error.or_else(|| {
            let r = reader()?;
            r.missing().map(|e| e.to_string())
        });
        self.failed.store(error.is_some(), Ordering::SeqCst);
        let (mut out, found): (Vec<_>, Vec<_>) = read.into_iter().partition(|l| l.recorded);
        merge(&mut out, self.start_losses.iter().cloned(), &records);
        merge(&mut out, found, &records);
        merge(&mut out, latched, &records);
        lock(&self.acks).mark_with(
            &mut out,
            &self.repair,
            self.env.clock.wall().0,
            &|l, lost| self.knows(l, lost),
        );
        (out, error, chunks)
    }

    /// Catches the loss watch up, passing over missing segments that lie wholly at or below C(g) as the key lookups
    /// pass over damage there (Q-11333).
    fn catch_up(&self, w: &mut Watch) -> Result<(), kvik_log::reader::ReaderError> {
        loop {
            let missing = match w.catch_up(&self.latch) {
                Err(kvik_log::reader::ReaderError::SegmentMissing { file_id }) => file_id,
                r => return r,
            };
            let chunks = w.chunks(&*self.env.fs, &self.dir, &self.store_id);
            let chunks = chunks.unwrap_or_default();
            let reader = start::log_reader(&self.dir, &self.env)?;
            if !w.pass_over(reader, missing, &chunks, &self.latch)? {
                return Err(kvik_log::reader::ReaderError::SegmentMissing { file_id: missing });
            }
        }
    }

    /// The losses the driver closes now, each with its whole range: a record over the part no live file serves would
    /// not cover the loss (Q-11331).
    fn due(&self, wall: i64) -> Vec<LossReport> {
        let held = self.held_reports();
        let mut whole = held.0.clone();
        let due = repair::driver::due(&self.less_served(held).0, wall, &self.driver);
        whole.retain(|w| {
            let is = |d: &LossReport| (d.kind, d.identity) == (w.kind, w.identity);
            due.iter().any(is)
        });
        whole
    }

    /// The driver's step in a store that can write, taking the manifest with `hold`: closes each loss restored from its
    /// copies (Q-249), then, under `Automatic`, each loss whose stage 2 ended. Returns how many records were written.
    pub(crate) fn close_step(
        &self,
        hold: impl Fn() -> Result<Driver, Busy>,
    ) -> Result<usize, StepError> {
        let back = self.close_restored(&hold)?;
        if self.repair.acknowledge == RepairAcknowledge::Manual {
            return Ok(back);
        }
        let wall = self.env.clock.wall().0;
        if self.due(wall).is_empty() {
            return Ok(back);
        }
        let before = {
            let d = hold().map_err(StepError::Busy)?;
            self.driver.note_catalogue(d.appender().catalogue());
            repair::driver::closed(d.appender().catalogue())
        };
        let due = self.due(wall);
        if due.is_empty() {
            return Ok(back);
        }
        #[cfg(test)]
        if let Some(f) = LOSSES_READ.take() {
            f();
        }
        // S4: a closing another writer added after `before` was read decides; the step writes only what is left.
        let mut d = hold().map_err(StepError::Busy)?;
        let now = repair::driver::closed(d.appender().catalogue());
        let mut n = back;
        for l in &due {
            let left = repair::driver::standing(d.appender().catalogue(), l);
            n += repair::driver::close(&mut d, l, repair::driver::RESEND_ENDED, wall, |id| {
                now.get(&id) > before.get(&id) || left.contains(&id)
            })
            .map_err(StepError::Refused)?;
            self.driver.forget(l);
        }
        Ok(n)
    }
}
