//! Voided series directories (Q-952, Q-2870): the marker that keeps them untrusted until their removal is durable.

mod dirs_rig;

use dirs_rig::*;
use kvik_log::directory::DERIVED_DIR;
use kvik_log::fs::FaultOp;

/// Two durable series directories, so that a crash can fall between their removals.
fn two_series() -> MemFs {
    let fs = MemFs::new();
    for id in 1..=2 {
        directory::write_file(&fs, &dir(), Family::Series, id, b"series").unwrap();
    }
    fs.sync_dir(&dir().join(DERIVED_DIR)).unwrap();
    fs
}

fn series_left(fs: &MemFs) -> usize {
    directory::generations(fs, &dir(), Family::Series).len()
}

fn started_on(fs: &MemFs) -> Directories {
    let start = DirectoryStart {
        generation: 0,
        stamp: None,
        reset_after: None,
        prior_stamp: None,
        segment_size: 1 << 20,
        disk_critical: 0,
        series_bytes: 1,
        series_positions: SERIES_POSITIONS,
        restored: Vec::new(),
    };
    let opts = DirectoryOptions {
        hook: None,
        status_interval: None,
    };
    let mut d = Directories::new(Arc::new(fs.clone()), &dir(), STORE_ID, start, opts);
    while !d.started() {
        d.run(Position::default(), Duration::from_secs(1), 0);
    }
    d
}

#[test]
fn a_crash_at_any_step_of_a_void_leaves_the_series_directories_untouched_or_marked_void() {
    let mut finished = false;
    for n in 0..64 {
        for seed in 0..8 {
            let fs = two_series();
            fs.crash_after(n);
            let done = directory::void_series(&fs, &dir()).is_ok();
            fs.power_loss_partial(seed);
            let left = series_left(&fs);
            assert!(
                directory::series_voided(&fs, &dir()) || left == 0 || left == 2,
                "crash after {n}, seed {seed}: {left} left unmarked"
            );
            if done {
                assert_eq!(left, 0);
                finished = true;
            }
        }
    }
    assert!(finished);
}

#[test]
fn a_start_finishes_a_void_the_last_run_left() {
    let fs = two_series();
    fs.fail_nth(FaultOp::Remove, "series-", 1, std::io::ErrorKind::Other);
    assert!(directory::void_series(&fs, &dir()).is_err());
    assert!(directory::series_voided(&fs, &dir()));
    assert_eq!(series_left(&fs), 1);
    started_on(&fs);
    assert_eq!(series_left(&fs), 0);
    assert!(!directory::series_voided(&fs, &dir()));
}

#[test]
fn a_start_whose_void_fails_again_keeps_the_marker() {
    let fs = two_series();
    for _ in 0..4 {
        fs.fail_nth(FaultOp::Remove, "series-", 0, std::io::ErrorKind::Other);
    }
    assert!(directory::void_series(&fs, &dir()).is_err());
    started_on(&fs);
    assert_eq!(series_left(&fs), 2);
    assert!(directory::series_voided(&fs, &dir()));
}

#[test]
fn a_retry_after_a_failed_marker_sync_syncs_the_marker_so_no_crash_leaves_a_series_directory_unmarked()
 {
    let mut finished = false;
    for n in 0..64 {
        for seed in 0..64 {
            let fs = two_series();
            fs.fail_nth(FaultOp::Sync, "series.void", 0, std::io::ErrorKind::Other);
            assert!(directory::void_series(&fs, &dir()).is_err());
            fs.crash_after(n);
            let done = directory::void_series(&fs, &dir()).is_ok();
            fs.power_loss_partial(seed);
            let left = series_left(&fs);
            assert!(
                directory::series_voided(&fs, &dir()) || left == 0 || left == 2,
                "crash after {n}, seed {seed}: {left} left unmarked"
            );
            finished |= done;
        }
    }
    assert!(finished);
}

#[test]
fn a_completed_void_stays_completed_after_a_power_loss() {
    let fs = two_series();
    directory::void_series(&fs, &dir()).unwrap();
    fs.power_loss();
    assert!(!directory::series_voided(&fs, &dir()));
    assert_eq!(series_left(&fs), 0);
}

#[test]
fn a_mark_is_durable_and_removes_nothing() {
    let fs = two_series();
    directory::mark_series_void(&fs, &dir()).unwrap();
    fs.power_loss();
    assert!(directory::series_voided(&fs, &dir()));
    assert_eq!(series_left(&fs), 2);
}

/// Two threads may void at once: one that finds the marker made between its look and its own try uses that one.
#[test]
fn a_marker_another_thread_makes_first_is_no_failure() {
    let fs = two_series();
    let exists = std::io::ErrorKind::AlreadyExists;
    fs.fail_nth(FaultOp::Create, directory::SERIES_VOID, 0, exists);
    directory::mark_series_void(&fs, &dir()).unwrap();
    assert!(directory::series_voided(&fs, &dir()));
}
