//! `kvik health`, run as its own process on real directories, of a store that was shut down, killed, faulted or
//! superseded (Q-13227, Q-13673 to Q-13677).

mod ended;

use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use ended::*;
use kvik::{BackupConfig, CompactionConfig, Encryption, RestoreMode, Store, StoreConfig};
use kvik_backup::fake::{MemSink, block_on};
use kvik_log::directory::{Family, generations};
use kvik_log::fs::StdFs;

/// Where the child of [`a_killed_store_exits_zero_once_its_file_is_stale`] keeps its store.
const CHILD_DIR: &str = "KVIK_HEALTH_ENDED_CHILD";

fn is_free(dir: &std::path::Path) -> bool {
    kvik_log::store::lock_dir(&StdFs, dir).is_ok()
}

#[test]
fn a_store_shut_down_cleanly_exits_zero_once_its_file_is_stale() {
    let d = Dir::new("shut");
    let s = open(&d, Failing::new());
    await_status(&d);
    block_on(s.shutdown()).unwrap();
    let said = health(&d);
    assert_eq!(said.code, Some(0), "{}", said.all);
    age(&d);
    let said = health(&d);
    assert_eq!(said.code, Some(0), "{}", said.all);
    assert!(said.has(&["status", "health", "unknown", "(stale)"]));
}

#[test]
#[ignore = "the writer that a_killed_store_exits_zero_once_its_file_is_stale runs as a child and kills"]
fn child_writer() {
    let Some(dir) = std::env::var_os(CHILD_DIR) else {
        return;
    };
    let _s = open(&Dir::of(dir.into()), Failing::new());
    std::thread::sleep(Duration::from_secs(300));
}

#[test]
fn a_killed_store_exits_zero_once_its_file_is_stale() {
    let d = Dir::new("killed");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "child_writer"])
        .env(CHILD_DIR, &*d)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    await_status(&d);
    assert!(!is_free(&d), "the child holds the store");
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(is_free(&d));
    age(&d);
    let said = health(&d);
    assert_eq!(said.code, Some(0), "{}", said.all);
}

/// Exit 1 at once, with the file aged, and after the store has ended.
fn fails_for_ever(d: &Dir, s: Store) {
    let read_only = |h: &Said| {
        h.code == Some(1)
            && h.has(&["status", "health", "read_only"])
            && h.all.contains("needs attention: status read_only")
    };
    until("the tool never said that the store is read-only", || {
        let said = health(d);
        (read_only(&said), said.all)
    });
    let ids = generations(&StdFs, d, Family::Status);
    age(d);
    let said = health(d);
    assert!(read_only(&said), "{}", said.all);
    let _ = block_on(s.shutdown());
    assert!(is_free(d));
    let said = health(d);
    assert!(read_only(&said), "{}", said.all);
    assert_eq!(
        generations(&StdFs, d, Family::Status).len(),
        1,
        "{ids:?} and the aged one"
    );
}

#[test]
fn a_faulted_store_exits_one_and_says_read_only() {
    let d = Dir::new("faulted");
    let fs = Failing::new();
    let s = open(&d, fs.clone());
    await_status(&d);
    fs.log_sync.store(true, Ordering::SeqCst);
    emit(&s).unwrap_err();
    fails_for_ever(&d, s);
}

#[test]
fn a_faulted_store_that_cannot_write_a_last_file_exits_one_while_it_holds_the_lock() {
    let d = Dir::new("refused");
    let fs = Failing::new();
    let s = open(&d, fs.clone());
    await_status(&d);
    fs.writes.store(true, Ordering::SeqCst);
    emit(&s).unwrap_err();
    age(&d);
    let said = health(&d);
    assert_eq!(said.code, Some(1), "{}", said.all);
    assert!(said.has(&["status", "writer", "running"]), "{}", said.all);
    assert!(
        said.all.contains("a writer holds the store"),
        "{}",
        said.all
    );
    let _ = block_on(s.shutdown());
    let said = health(&d);
    assert_eq!(said.code, Some(0), "{}", said.all);
}

#[test]
fn a_superseded_store_exits_one() {
    let (d, to) = (Dir::new("superseded"), Dir::new("superseding"));
    let sink = Arc::new(MemSink::new());
    let key = || Encryption::Key([7; 32]);
    let config = |d: &Dir| {
        let c: StoreConfig = config(d, Failing::new());
        c.backup(BackupConfig::default())
            .compaction(CompactionConfig::default().enabled(true))
    };
    let s = block_on(Store::open(config(&d))).unwrap();
    block_on(s.attach_backup(sink.clone(), key())).unwrap();
    until("nothing was uploaded", || {
        emit(&s).unwrap();
        let b = s.stats().backup;
        (b.backed_up_through.is_some(), format!("{b:?}"))
    });
    std::fs::remove_dir_all(&*to).ok();
    block_on(Store::restore(&*to, sink.clone(), key(), RestoreMode::Full)).unwrap();
    let other = block_on(Store::open(config(&to))).unwrap();
    block_on(other.attach_backup(sink, key())).unwrap();
    until("the first store never met the claim", || {
        (emit(&s).is_err(), String::new())
    });
    fails_for_ever(&d, s);
    block_on(other.shutdown()).unwrap();
}
