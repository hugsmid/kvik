//! A manual clock advanced while the maintenance thread is inside a step: the advance is no work of the step.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use kvik_log::fs::{DirEntry, FsFile, OpenMode, Space};

use super::*;

/// Advances the clock by thirty days inside the first open of a file under `data/`, so inside a step of the job.
#[derive(Debug)]
struct JumpsInAStep {
    fs: MemFs,
    clock: ManualClock,
    jumped: Arc<AtomicBool>,
}

impl Fs for JumpsInAStep {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        if path.parent().is_some_and(|p| p.ends_with(DATA_DIR))
            && !self.jumped.swap(true, Ordering::SeqCst)
        {
            self.clock.advance(Duration::from_secs(30 * 86_400));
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

#[test]
fn a_clock_advance_inside_a_step_is_not_charged_to_the_job_as_work() {
    let r = listed_store("clock-jump");
    let jumped = Arc::new(AtomicBool::new(false));
    let fs = Arc::new(JumpsInAStep {
        fs: r.fs.clone(),
        clock: r.clock.clone(),
        jumped: jumped.clone(),
    });
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r
        .try_open_on(fs, Job::On, crate::config::Limits::default())
        .unwrap();
    super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    let id = w.store_id;
    r.until("caught up after the advance", || {
        r.clock.advance(Duration::from_secs(60));
        jumped.load(Ordering::SeqCst) && r.caught_up(&id)
    });
    w.shutdown().unwrap();
}
