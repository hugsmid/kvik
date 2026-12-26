//! What `kvik health` makes of the mark of a clean stop (`format.md` A.18, Q-13677), on status files written by hand.

mod common;

use std::io;
use std::path::Path;
use std::sync::Arc;

use common::{Fixture, S, T0};
use kvik::env::{DirEntry, Fs, FsFile, OpenMode};
use kvik_log::directory::status::{StatusFile, health, stop};
use kvik_log::directory::{self, Family, Frame};

const MINUTE: Option<u64> = Some(60 * S as u64);

fn shut() -> Fixture {
    let mut f = Fixture::new();
    f.shut();
    directory::remove_family(&f.fs, &f.dir, Family::Status).unwrap();
    f
}

fn write(
    fs: &dyn Fs,
    f: &Fixture,
    file_id: u64,
    interval_ns: Option<u64>,
    stop: u8,
    age: i64,
) -> io::Result<()> {
    let st = StatusFile {
        interval_ns,
        stop,
        health: health::OK,
        ..StatusFile::default()
    };
    let frame = Frame {
        generation: 0,
        file_id,
        written_at: T0 - age,
    };
    let bytes = st.encode(frame, f.store_id()).unwrap();
    directory::write_file(fs, &f.dir, Family::Status, file_id, &bytes)
}

fn reasons(f: &Fixture) -> Option<String> {
    f.run_both("health", f.env.clone())
        .1
        .err()
        .map(|e| e.to_string())
}

#[test]
fn only_a_file_out_of_date_that_says_the_writer_runs_fails_with_the_lock_free() {
    for (interval, mark, age, fails) in [
        (MINUTE, stop::RUNNING, 121 * S, true),
        (MINUTE, stop::RUNNING, 120 * S, false),
        (MINUTE, stop::CLEAN, 121 * S, false),
        // A build from before the mark, and a value of a later one.
        (MINUTE, stop::UNMARKED, 121 * S, false),
        (MINUTE, 9, 121 * S, false),
        (None, stop::RUNNING, 121 * S, false),
    ] {
        let f = shut();
        write(&f.fs, &f, 40, interval, mark, age).unwrap();
        let said = reasons(&f);
        assert_eq!(said.is_some(), fails, "{interval:?} {mark} {age}: {said:?}");
        if let Some(e) = said {
            assert!(
                e.contains("the store stopped without a shutdown and last wrote its status at 20"),
                "{e}"
            );
        }
    }
}

/// The lock tells more than the mark: a writer that holds the store has not stopped.
#[test]
fn a_held_store_is_not_said_to_have_stopped() {
    let f = shut();
    write(&f.fs, &f, 40, MINUTE, stop::RUNNING, 121 * S).unwrap();
    let _held = kvik_log::store::lock_dir(&f.fs, &f.dir).unwrap();
    let e = reasons(&f).unwrap();
    assert!(e.contains("has written no status for 121 s"), "{e}");
    assert!(!e.contains("stopped"), "{e}");
    let (_, path) = directory::generations(&f.fs, &f.dir, Family::Status).remove(0);
    tear(&f, &path);
    let e = reasons(&f).unwrap();
    assert!(e.contains("has written no status file"), "{e}");
    assert!(!e.contains("stopped"), "{e}");
}

fn tear(f: &Fixture, path: &Path) {
    f.fs.remove_file(path).unwrap();
    f.fs.open(path, OpenMode::CreateNew).unwrap();
}

/// Q-13828: the older file is not the writer's last word, whatever it says.
#[test]
fn a_torn_newest_file_fails_beside_a_valid_older_one() {
    let f = shut();
    write(&f.fs, &f, 40, MINUTE, stop::CLEAN, 5 * S).unwrap();
    assert_eq!(reasons(&f), None);
    let path = directory::generations(&f.fs, &f.dir, Family::Status)[0]
        .1
        .with_file_name(Family::Status.file_name(41));
    f.fs.open(&path, OpenMode::CreateNew).unwrap();
    let e = reasons(&f).unwrap();
    assert!(e.contains("its last status file does not read"), "{e}");
}

#[test]
fn a_file_under_another_ones_name_does_not_read() {
    let f = shut();
    write(&f.fs, &f, 40, MINUTE, stop::CLEAN, 5 * S).unwrap();
    let (_, path) = directory::generations(&f.fs, &f.dir, Family::Status).remove(0);
    f.fs.rename(&path, &path.with_file_name(Family::Status.file_name(41)))
        .unwrap();
    let e = reasons(&f).unwrap();
    assert!(e.contains("its last status file does not read"), "{e}");
}

/// A writer that shuts down as the lock is looked at: its last file is there once the lock is free.
#[derive(Debug)]
struct StopsAtTheLook {
    inner: Arc<dyn Fs>,
    last: Vec<u8>,
    dir: std::path::PathBuf,
}

impl Fs for StopsAtTheLook {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        if path.file_name().is_some_and(|n| n == "LOCK") {
            directory::write_file(&*self.inner, &self.dir, Family::Status, 41, &self.last)?;
        }
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.inner.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> io::Result<kvik_log::fs::Space> {
        self.inner.space(path)
    }
}

#[test]
fn a_writer_that_shuts_down_during_the_look_is_not_said_to_have_stopped_without_one() {
    let f = shut();
    let st = StatusFile {
        interval_ns: MINUTE,
        stop: stop::CLEAN,
        ..StatusFile::default()
    };
    let frame = Frame {
        generation: 0,
        file_id: 41,
        written_at: T0,
    };
    write(&f.fs, &f, 40, MINUTE, stop::RUNNING, 121 * S).unwrap();
    let mut env = f.env.clone();
    env.fs = Arc::new(StopsAtTheLook {
        inner: f.env.fs.clone(),
        last: st.encode(frame, f.store_id()).unwrap(),
        dir: f.dir.clone(),
    });
    let done = f.run_both("health", env).1;
    assert!(done.is_ok(), "{done:?}");
}
