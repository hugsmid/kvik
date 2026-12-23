//! The writer's loss reports and the driver's closing step, over what they read and nothing else, so that the
//! maintenance thread runs them without holding the writer (Q-12045).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use super::{Latch, Watch, identities, merge, unserved};
use crate::config::{RepairAcknowledge, RepairConfig};
use crate::durable::acks::Acks;
use crate::durable::manifest::{Busy, DriveError, Driver};
use crate::durable::repair::driver::RepairDriver;
use crate::durable::{ReaderSlot, deliver, lock, read, reader, repair, start};
use crate::env::Env;
use crate::health::{LossKind, LossReport};
use kvik_log::writer::Fault as LogFault;

#[cfg(test)]
thread_local! {
    /// Set by tests: run once by this thread's next repair step, between its read of the losses and its append.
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
    pub(crate) closed: Arc<AtomicBool>,
    pub(crate) dropped: Arc<AtomicBool>,
    pub(crate) own_fault: Arc<Mutex<Option<LogFault>>>,
    pub(crate) log: kvik_log::writer::Watch,
    pub(crate) hub: Weak<deliver::Hub>,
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

    fn losses(&self) -> Vec<LossReport> {
        self.loss_reports().0
    }

    /// Every loss report this process holds, and why the files could not be read, if they could not: the reports
    /// the files hold, then those of the start that could not record them, then those of this process's reads,
    /// less the positions live compacted files serve (Q-10445). The files' reports come from the loss watch after
    /// it caught up (Q-926, Q-927).
    pub(crate) fn loss_reports(&self) -> (Vec<LossReport>, Option<String>) {
        let (mut out, error, chunks) = self.held_reports();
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
    pub(crate) fn held_reports(
        &self,
    ) -> (
        Vec<LossReport>,
        Option<String>,
        Option<Arc<read::chunks::Chunks>>,
    ) {
        let (read, records, latched, chunks) = {
            let mut w = lock(&self.watch);
            let read = match self.catch_up(&mut w) {
                Ok(()) => Ok(w.reports()),
                Err(e) => Err(reader::query_error(&self.dir, e)),
            };
            let chunks = w.chunks(&*self.env.fs, &self.dir, &self.store_id);
            let latched = self.latch.found_unrecorded(w.recorded());
            (read, identities(w.recorded()), latched, chunks)
        };
        let (read, error) = match read {
            Ok(v) => (v, None),
            Err(e) => (Vec::new(), Some(e.to_string())),
        };
        // Q-11596: the watch passes over a removed segment the compacted files serve; the process's reader does not.
        let error = error.or_else(|| {
            let r = lock(&self.reader).clone()?;
            r.missing().map(|e| e.to_string())
        });
        let (mut out, found): (Vec<_>, Vec<_>) = read.into_iter().partition(|l| l.recorded);
        merge(&mut out, self.start_losses.iter().cloned(), &records);
        merge(&mut out, found, &records);
        merge(&mut out, latched, &records);
        lock(&self.acks).mark_with(&mut out, &self.repair, self.env.clock.wall().0, &|l| {
            self.driver.held(l)
        });
        (out, error, chunks)
    }

    /// Catches the loss watch up, passing over a missing segment that lies wholly at or below C(g) as the key lookups
    /// pass over damage there (Q-11333).
    fn catch_up(&self, w: &mut Watch) -> Result<(), kvik_log::reader::ReaderError> {
        loop {
            let missing = match w.catch_up(&self.latch) {
                Err(kvik_log::reader::ReaderError::SegmentMissing { file_id }) => file_id,
                r => return r,
            };
            let gone = kvik_log::reader::ReaderError::SegmentMissing { file_id: missing };
            let Some(g) = w
                .chunks(&*self.env.fs, &self.dir, &self.store_id)
                .and_then(|c| c.below_in(missing))
            else {
                return Err(gone);
            };
            if !w.pass_over(start::log_reader(&self.dir, &self.env)?, g, missing)? {
                return Err(gone);
            }
        }
    }

    /// The driver's step (repair-85c 2.4) in a store that can write, taking the manifest with `hold`: under
    /// `Automatic`, closes each loss whose stage 2 ended. Returns how many records were written.
    pub(crate) fn close_step(
        &self,
        hold: impl Fn() -> Result<Driver, Busy>,
    ) -> Result<usize, StepError> {
        if self.repair.acknowledge == RepairAcknowledge::Manual {
            return Ok(0);
        }
        let wall = self.env.clock.wall().0;
        if repair::driver::due(&self.losses(), wall, &self.driver).is_empty() {
            return Ok(0);
        }
        let before = {
            let d = hold().map_err(StepError::Busy)?;
            self.driver.note_catalogue(d.appender().catalogue());
            repair::driver::closed(d.appender().catalogue())
        };
        let due = repair::driver::due(&self.losses(), wall, &self.driver);
        if due.is_empty() {
            return Ok(0);
        }
        #[cfg(test)]
        if let Some(f) = LOSSES_READ.take() {
            f();
        }
        // S4: a closing another writer added after `before` was read decides; the step writes only what is left.
        let mut d = hold().map_err(StepError::Busy)?;
        let now = repair::driver::closed(d.appender().catalogue());
        let mut n = 0;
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
