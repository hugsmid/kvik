//! What a store opens, creates and refuses on the operating system's file system (`docs/format.md` A.13).
#![cfg(unix)]

mod common;

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::block_on;
use common::durable::{gauge, history, num};
use kvik::{Fact, OpenError, Reader, ReaderConfig, SeriesId, Store, StoreConfig};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("store-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn store(&self) -> PathBuf {
        self.0.join("store")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config(dir: &Path) -> StoreConfig {
    StoreConfig::new(dir, "Etc/UTC").create_if_missing(true)
}

/// [`Store::open`] on a thread of its own, so a wait fails the test.
fn open(c: StoreConfig) -> Result<Store, OpenError> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(block_on(Store::open(c))));
    rx.recv_timeout(Duration::from_secs(60))
        .expect("the open waits")
}

fn shut(s: Store) {
    block_on(s.shutdown()).unwrap();
}

fn emit(s: &Store, secs: i64) -> SeriesId {
    let id = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    block_on(s.emit(&[num(id, secs, 1.5)])).unwrap();
    id
}

/// A store holding one reading, shut.
fn filled(dir: &Path) -> SeriesId {
    let s = open(config(dir)).unwrap();
    let id = emit(&s, 1);
    shut(s);
    id
}

fn facts(dir: &Path, id: SeriesId) -> Vec<Fact> {
    history(&Reader::open(ReaderConfig::new(dir)).unwrap(), id)
}

#[track_caller]
fn refused_as_irregular<T>(r: Result<T, OpenError>) {
    let e = r.err().expect("the open is refused").to_string();
    assert!(e.contains("not a regular file"), "{e}");
}

#[test]
fn opening_a_store_whose_mark_is_a_link_is_refused_and_the_target_is_unchanged() {
    let d = Dir::new("mark-link");
    shut(open(config(&d.store())).unwrap());
    let log = d.store().join("log");
    for e in std::fs::read_dir(&log).unwrap() {
        std::fs::remove_file(e.unwrap().path()).unwrap();
    }
    let target = d.0.join("target");
    std::fs::write(&target, vec![b'V'; 10_000]).unwrap();
    symlink(&target, log.join("MARK")).unwrap();
    refused_as_irregular(open(config(&d.store())));
    assert_eq!(std::fs::read(&target).unwrap(), vec![b'V'; 10_000]);
}

#[test]
fn opening_a_store_whose_descriptor_is_a_pipe_returns_an_error() {
    let d = Dir::new("pipe");
    shut(open(config(&d.store())).unwrap());
    let descriptor = d.store().join("STORE");
    std::fs::remove_file(&descriptor).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(&descriptor)
        .status();
    assert!(made.unwrap().success());
    refused_as_irregular(open(config(&d.store())));
}

#[test]
fn a_store_directory_that_is_a_link_opens_writes_and_reopens() {
    let d = Dir::new("dir-link");
    std::fs::create_dir(d.0.join("elsewhere")).unwrap();
    symlink(d.0.join("elsewhere"), d.store()).unwrap();
    let id = filled(&d.store());
    let s = open(config(&d.store())).unwrap();
    emit(&s, 2);
    shut(s);
    assert_eq!(facts(&d.store(), id).len(), 2);
}
