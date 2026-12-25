//! A manual clock advanced while the maintenance thread is inside a step: the advance is no work of the step.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use kvik_log::fs::{DirEntry, FsFile, OpenMode, Space};

use super::*;

/// Runs `act` inside the first open of a file under `data/`, so inside a step of the job.
pub(super) struct InAStep {
    pub(super) fs: MemFs,
    pub(super) done: Arc<AtomicBool>,
    pub(super) act: Box<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for InAStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InAStep").finish_non_exhaustive()
    }
}

impl Fs for InAStep {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        if path.parent().is_some_and(|p| p.ends_with(DATA_DIR))
            && !self.done.swap(true, Ordering::SeqCst)
        {
            (self.act)();
        }
        self.fs.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.fs.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        self.fs.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.fs.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        self.fs.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        self.fs.sync_dir(path)
    }
    fn space(&self, path: &Path) -> std::io::Result<Space> {
        self.fs.space(path)
    }
}

/// A listed store whose job runs on its clock at `share` and sees the clock move on by `by` inside a step.
fn jumping(name: &str, by: Duration, share: Option<f64>) -> (Rig, Arc<Writer>, Arc<AtomicBool>) {
    let r = listed_store(name);
    let jumped = Arc::new(AtomicBool::new(false));
    let clock = r.clock.clone();
    let fs = Arc::new(InAStep {
        fs: r.fs.clone(),
        done: jumped.clone(),
        act: Box::new(move || {
            clock.advance(by);
        }),
    });
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r
        .try_open_with_share(fs, Job::On, crate::config::Limits::default(), share)
        .unwrap();
    super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    (r, w, jumped)
}

#[test]
fn a_clock_advance_inside_a_step_is_not_charged_to_the_job_as_work() {
    let (r, w, jumped) = jumping("clock-jump", Duration::from_secs(30 * 86_400), None);
    let id = w.store_id;
    r.until("caught up after the advance", || {
        r.clock.advance(Duration::from_secs(60));
        jumped.load(Ordering::SeqCst) && r.caught_up(&id)
    });
    w.shutdown().unwrap();
}
#[test]
fn a_job_at_a_quarter_share_compacts_again_within_a_minute_of_a_one_hour_jump_in_a_step() {
    let (r, w, jumped) = jumping("clock-jump-hour", Duration::from_secs(3_600), Some(0.25));
    let id = w.store_id;
    r.until("the jump", || {
        r.clock.advance(Duration::from_millis(10));
        jumped.load(Ordering::SeqCst)
    });
    // The steps left rest three times their length on a clock that moves only here, at a tenth of a second a look.
    let mut since = Duration::ZERO;
    r.until("caught up after the jump", || {
        since += Duration::from_millis(100);
        r.clock.advance(Duration::from_millis(100));
        r.caught_up(&id)
    });
    assert!(since < Duration::from_secs(60), "{since:?} after the jump");
    w.shutdown().unwrap();
}
