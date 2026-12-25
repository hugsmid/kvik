//! How often the directory of the log is listed to say what waits for the listing (Q-13029).

use std::cell::Cell;
use std::io;
use std::path::Path;

use kvik_log::fs::{DirEntry, FsFile, OpenMode, Space};

use super::*;

thread_local! {
    /// Listings of the log's directory by this thread.
    static LISTED: Cell<u64> = const { Cell::new(0) };
}

#[derive(Debug)]
struct Counting(MemFs);

impl Fs for Counting {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        self.0.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.0.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        if path.ends_with(LOG_DIR) {
            LISTED.set(LISTED.get() + 1);
        }
        self.0.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.0.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.0.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.0.sync_dir(path)
    }
    fn space(&self, path: &Path) -> io::Result<Space> {
        self.0.space(path)
    }
}

fn listings<T>(f: impl FnOnce() -> T) -> (T, u64) {
    let before = LISTED.get();
    let out = f();
    (out, LISTED.get() - before)
}

/// The store of `r` on the counting file system, listing and with no check.
fn counted(r: &Rig) -> Arc<Writer> {
    let scrub = ScrubConfig { period: None };
    Writer::open(&r.config(true, scrub, Arc::new(Counting(r.fs.clone())))).unwrap()
}

#[test]
fn what_waits_is_measured_with_one_listing_and_with_none_while_nothing_does() {
    let r = rig("listed-once");
    let w = counted(&r);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    r.until("all listed", || {
        r.listed(&w.store_id).len() == r.sealed_files().len()
            && lock(w.job.as_ref().unwrap()).unlisted.files.is_empty()
    });
    assert_eq!(listings(|| w.sources.waiting()), (Default::default(), 0));
    w.shutdown().unwrap();

    let r = rig("listed-once-damaged");
    let w = r.open(false);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    w.shutdown().unwrap();
    drop(w);
    let (g, last) = *r.sealed_files().last().unwrap();
    damage(&r, g, last);
    let w = counted(&r);
    r.until("the start's description fails", || damaged(&w, last));
    r.until("something waits", || w.sources.waiting().files > 0);
    let (waiting, n) = listings(|| w.sources.waiting());
    assert!(waiting.files > 0 && waiting.bytes > 0, "{waiting:?}");
    assert_eq!(n, 1);
    w.shutdown().unwrap();
}

#[test]
fn a_look_of_the_lister_lists_the_directory_once() {
    LISTS.set(false);
    let r = rig("look-lists-once");
    let w = r.open(true);
    let id = define(&w);
    emit(&w, id, 0, "R-0000");
    r.seal(&w, id, 1);
    let mut l = by_hand(&r, &w);
    l.fs = Arc::new(Counting(r.fs.clone()));
    let report = Reports::default();
    l.report_to(report.clone());
    r.until("a description", || l.next() == Next::Device(0));
    // Held back by a segment of its generation below it, so the look leaves something unlisted.
    let missing = l.pending.pop_first().unwrap();
    l.pending.insert(u64::MAX, missing.1);
    assert_eq!(listings(|| l.step()).1, 1);
    assert_eq!(l.wait, Some(Wait::Description));
    assert!(!lock(&report).unlisted.files.is_empty());
    w.shutdown().unwrap();
    LISTS.set(true);
}
