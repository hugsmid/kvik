//! Planned faults of the in-memory file system.

use std::io;
use std::path::Path;

use kvik_log::fs::{FaultOp, Fs, MemFs, OpenMode};

#[test]
fn a_fault_filter_with_forward_slashes_matches_a_path_built_with_backslashes() {
    let fs = MemFs::new();
    fs.fail_nth(FaultOp::Create, "/tree/", 0, io::ErrorKind::Other);
    let made = fs.open(Path::new("store\\tree\\root-1"), OpenMode::CreateNew);
    assert!(made.is_err(), "the planned creation fault fired");
}

#[test]
fn a_fault_filter_with_forward_slashes_matches_a_joined_path() {
    let fs = MemFs::new();
    fs.fail_nth(FaultOp::Create, "/tree/", 0, io::ErrorKind::Other);
    let path = Path::new("store").join("tree").join("root-1");
    assert!(fs.open(&path, OpenMode::CreateNew).is_err());
    assert!(
        fs.open(&path, OpenMode::CreateNew).is_ok(),
        "a fault fires once"
    );
}

#[test]
fn a_fault_filter_built_from_a_path_with_backslashes_matches_that_path() {
    let fs = MemFs::new();
    let path = Path::new("store\\log\\00000001.open");
    fs.fail_nth(
        FaultOp::Create,
        &path.to_string_lossy(),
        0,
        io::ErrorKind::Other,
    );
    assert!(
        fs.open(path, OpenMode::CreateNew).is_err(),
        "the planned creation fault fired"
    );
}

#[test]
fn a_countdown_in_directories_counts_their_operations_alone_and_then_stops_every_one() {
    let fs = MemFs::new();
    let create = |p: &str| fs.open(Path::new(p), OpenMode::CreateNew).is_ok();
    fs.crash_after_in(&["s/log".into(), "s/cursors".into()], 2);
    assert!(create("s/tree/a") && create("s/logs") && create("s/log/a") && create("s/tree/b"));
    assert!(!fs.crashed());
    assert!(create("s/cursors/a"));
    assert!(fs.crashed() && !create("s/tree/c") && !create("s/log/b"));
    fs.restart();
    fs.crash_after(1);
    assert!(
        create("s/tree/c") && !create("s/tree/d"),
        "all counted again"
    );
}
