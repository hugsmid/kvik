//! The `kvik-backup` thread: its turns, each with at most one step of the uploads, of a repair from a copy, of the
//! files asked for and of the check of the bucket. Each has its own times, so none waits behind another's back-off.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};

use kvik_backup::upload::{BackupDriver, Step, UploadError};

use super::check::Checker;
use super::{Shared, Tuning, mono, unmendable};
use crate::durable::manifest::Bell;
use crate::durable::repair_copy::{CopyStep, Repairer};
use crate::durable::{Superseder, lock};
use crate::env::Clock;

#[cfg(test)]
thread_local! {
    /// The next spawn on this thread fails.
    pub(super) static FAIL_SPAWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// See the module documentation.
pub(super) struct Run {
    pub(super) superseder: Superseder,
    pub(super) shared: Arc<Mutex<Shared>>,
    pub(super) stop: Arc<AtomicBool>,
    pub(super) bell: Arc<Bell>,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) tuning: Tuning,
    pub(super) checker: Option<Checker>,
    pub(super) repairer: Option<Repairer>,
}

/// What the last upload step left.
struct Uploads {
    /// No step before this. In real time, as the sink's.
    not_before: Option<Instant>,
    /// Whether the check may run: after a step that was idle (`true`) or stopped at one file (`false`), as the bucket
    /// is then known to be this store's.
    check: Option<bool>,
}

/// The thread is to end.
struct Ended;

impl Run {
    pub(super) fn spawn(self, driver: Box<dyn BackupDriver>) -> std::io::Result<JoinHandle<()>> {
        #[cfg(test)]
        if FAIL_SPAWN.take() {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        std::thread::Builder::new()
            .name("kvik-backup".into())
            .spawn(move || self.go(driver))
    }

    pub(super) fn go(mut self, mut driver: Box<dyn BackupDriver>) {
        let mut checker = self.checker.take();
        let r = catch_unwind(AssertUnwindSafe(|| {
            self.steps(&mut *driver, checker.as_mut());
        }));
        if let Err(p) = r {
            let text = text_of(&*p).unwrap_or_else(|| "the upload thread panicked".into());
            lock(&self.shared).stuck = Some((mono(&*self.clock), text));
        }
        if let Some(r) = &self.repairer {
            r.end();
        }
        let mut s = lock(&self.shared);
        s.step_since = None;
        s.ended = true;
    }

    /// Notes the start of a step, which counts as a stall once it has run for `stall_after`.
    fn begin(&self) -> Duration {
        let now = mono(&*self.clock);
        lock(&self.shared).step_since = Some(now);
        now
    }

    fn publish(&self, driver: &dyn BackupDriver, f: impl FnOnce(&mut Shared)) {
        let mut s = lock(&self.shared);
        // Q-11552: an at-once stall keeps its start until a step finds nothing to do.
        let held = s.stuck.as_ref().and(s.progress.failing_since);
        s.progress = driver.progress();
        if let Some(h) = held {
            s.progress.failing_since = Some(s.progress.failing_since.map_or(h, |f| f.min(h)));
        }
        s.steps += 1;
        s.step_since = None;
        f(&mut s);
    }

    /// Publishes the queue counted again, and nothing else of the driver's (Q-13029).
    fn recount(&self, driver: &mut dyn BackupDriver) {
        driver.recount();
        let p = driver.progress();
        let mut s = lock(&self.shared);
        s.progress.queued_files = p.queued_files;
        s.progress.queued_bytes = p.queued_bytes;
        s.progress.queued_records = p.queued_records;
        s.progress.restore_bytes = p.restore_bytes;
        s.progress.given_up_absent = p.given_up_absent;
    }

    fn steps(&self, driver: &mut dyn BackupDriver, mut checker: Option<&mut Checker>) {
        let mut uploads = Uploads {
            not_before: None,
            check: None,
        };
        let mut rung = false;
        loop {
            // The count before the flag: a stop or a mark rung after it ends the wait.
            let seen = self.bell.seen();
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            let Ok(wait) = self.turn(driver, checker.as_deref_mut(), &mut uploads, rung) else {
                break;
            };
            rung = self.bell.wait(seen, wait);
        }
    }

    /// One turn, `rung` where a ring of the bell began it; how long to wait for the next without a wake.
    fn turn(
        &self,
        driver: &mut dyn BackupDriver,
        mut checker: Option<&mut Checker>,
        uploads: &mut Uploads,
        rung: bool,
    ) -> Result<Duration, Ended> {
        let left = uploads.not_before.map_or(Duration::ZERO, |t| {
            t.saturating_duration_since(Instant::now())
        });
        let mut wait = if left.is_zero() {
            self.upload(driver, checker.as_deref_mut(), uploads)?
        } else {
            // A ring counts the queue again and does not shorten the uploads' wait.
            if rung {
                self.recount(driver);
            }
            left
        };
        wait = wait.min(self.repair()?.unwrap_or(Duration::MAX));
        if let Some(c) = checker {
            c.refresh();
            self.begin();
            wait = wait.min(
                c.ask(&*self.clock, &self.stop)
                    .ok_or(Ended)?
                    .unwrap_or(Duration::MAX),
            );
            if let Some(idle) = uploads.check {
                let next = c.step(&*self.clock, idle, &self.stop).ok_or(Ended)?;
                wait = wait.min(next.unwrap_or(Duration::MAX));
            }
            let mut s = lock(&self.shared);
            s.step_since = None;
            s.check = c.stats();
        }
        Ok(wait.min(self.tuning.idle_poll))
    }

    /// One upload step, published; how long until the next.
    fn upload(
        &self,
        driver: &mut dyn BackupDriver,
        checker: Option<&mut Checker>,
        uploads: &mut Uploads,
    ) -> Result<Duration, Ended> {
        *uploads = Uploads {
            not_before: None,
            check: None,
        };
        let now = self.begin();
        let step = block_on_until(driver.step(now), &self.stop).ok_or(Ended)?;
        if matches!(step, Step::Idle) {
            // An unmendable file in the queue never lets a step be idle (Q-11552).
            lock(&self.shared).stuck = None;
        }
        self.publish(driver, |s| s.idle = matches!(step, Step::Idle));
        if let Some(c) = &checker {
            // Also those the uploads go on without, which no step reports.
            driver.take_damaged().into_iter().for_each(|f| c.suspect(f));
        }
        let wait = match step {
            Step::Progress => return Ok(Duration::ZERO),
            Step::Idle => {
                uploads.check = Some(true);
                return Ok(self.tuning.idle_poll);
            }
            Step::Held => return Ok(self.tuning.idle_poll),
            Step::Retry { after, .. } => after,
            Step::Failed(UploadError::Superseded { by }) => {
                self.superseder.supersede(by);
                return Err(Ended);
            }
            Step::Failed(e) => {
                if unmendable(&e) {
                    lock(&self.shared)
                        .stuck
                        .get_or_insert_with(|| (now, e.to_string()));
                }
                // A file that stalls the uploads does not stop the check.
                if let Some(c) = checker {
                    uploads.check = c.one_file(&e).then_some(false);
                }
                self.tuning.fail_retry
            }
            _ => self.tuning.fail_retry,
        };
        uploads.not_before = Some(Instant::now() + wait);
        Ok(wait)
    }

    /// One step of a repair; how long until another is due, if one is. A panic in it is the file's, not the uploads'.
    fn repair(&self) -> Result<Option<Duration>, Ended> {
        let Some(r) = &self.repairer else {
            return Ok(None);
        };
        self.begin();
        let step = catch_unwind(AssertUnwindSafe(|| block_on_until(r.step(), &self.stop)));
        lock(&self.shared).step_since = None;
        match step {
            Ok(None) => Err(Ended),
            Ok(Some((CopyStep::Idle, next))) => Ok(next),
            Ok(Some(_)) => Ok(Some(Duration::ZERO)),
            Err(p) => {
                r.panicked(&text_of(&*p).unwrap_or_else(|| "it panicked".into()));
                Ok(Some(Duration::ZERO))
            }
        }
    }
}

fn text_of(panic: &(dyn Any + Send)) -> Option<String> {
    let s = panic.downcast_ref::<&str>().map(|s| (*s).to_owned());
    s.or_else(|| panic.downcast_ref::<String>().cloned())
}

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Polls `f` on this thread, parking between polls; `None` once `stop` is seen, dropping `f` (E22).
pub(super) fn block_on_until<F: std::future::Future>(f: F, stop: &AtomicBool) -> Option<F::Output> {
    let mut f = std::pin::pin!(f);
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return Some(v);
        }
        if stop.load(Ordering::SeqCst) {
            return None;
        }
        std::thread::park();
    }
}
