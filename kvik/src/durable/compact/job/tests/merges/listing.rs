//! Retirement and release against lease listings that fail (RC-16, Q-7210).

use super::*;
use crate::env::OpenMode;

/// Arms `n` lease listings that alternate success and `NotFound`, as a lease file removed between the directory
/// read and its metadata did on `StdFs` before RC-16: never two failures in a row, so never an absent directory.
/// The first listing fails, so the outcome does not depend on the parity of the listings already made.
fn alternate_lease_listings(r: &Rig, n: usize) {
    r.fs.fail_nth(FaultOp::ReadDir, "leases", 0, std::io::ErrorKind::NotFound);
    for _ in 0..n {
        r.fs.fail_nth(FaultOp::ReadDir, "leases", 1, std::io::ErrorKind::NotFound);
    }
}

/// A lease of another reader holding a cut at epoch 1, renewed with `counter`: a cut of the writer's process cannot
/// stand for it, as it lives `cut_max_age` from the last check that found its epoch current and retirement runs
/// hours after the announces that end it (Q-7586).
fn renew_foreign_lease(r: &Rig, store_id: &[u8; 16], counter: u64) {
    let slot = kvik_log::lease::LeaseSlot {
        epoch: 1,
        refresh_counter: counter,
        boot_id: [0; 16],
        created_at: 0,
        highest_read: 1,
    };
    let path = r
        .dir
        .join(kvik_log::store::LEASES_DIR)
        .join(kvik_log::lease::lease_name(&[0x51; 16]));
    let f = match r.fs.open(&path, OpenMode::ReadWrite) {
        Ok(f) => f,
        Err(_) => r.fs.open(&path, OpenMode::CreateNew).unwrap(),
    };
    f.write_at(&slot.encode_file(*store_id, 0), 0).unwrap();
}

#[test]
fn retirement_under_lease_listings_that_fail_with_not_found_unlinks_nothing_a_live_lease_holds() {
    let r = three_runs("listing-not-found");
    let w = open_on_clock(&r).unwrap();
    let id = w.store_id;
    let job = w.job.clone().unwrap();
    let mut counter = 0;
    let mut held = || {
        counter += 1;
        renew_foreign_lease(&r, &id, counter);
        tick(&r);
    };
    held();
    r.until("merged", || {
        held();
        lock(&job).merges >= 1
    });
    for _ in 0..90 {
        held();
    }
    let on_disk = retired_on_disk(&r, &id);
    assert!(on_disk > 0, "control: the held lease keeps the inputs");
    alternate_lease_listings(&r, 400_000);
    for _ in 0..300 {
        held();
        std::thread::sleep(Duration::from_millis(8));
    }
    assert_eq!(lock(&job).removed, 0);
    assert_eq!(retired_on_disk(&r, &id), on_disk);
    w.shutdown().unwrap();
}

/// Q-7586: once the writer announces an epoch above a held cut, the cut lives `cut_max_age` from its last current
/// check and then stops holding the lease, so retirement unlinks the inputs it read.
#[test]
fn a_cut_held_past_cut_max_age_stops_holding_the_lease() {
    let r = three_runs("listing-expired-cut");
    let w = open_on_clock(&r).unwrap();
    let id = w.store_id;
    let job = w.job.clone().unwrap();
    let reader = w.reader().unwrap();
    let v = reader.snapshot().unwrap();
    r.until("removed", || {
        tick(&r);
        lock(&job).removed > 0
    });
    assert_eq!(retired_on_disk(&r, &id), 0);
    assert!(matches!(
        reader.check(&v),
        Err(crate::error::QueryError::CutExpired)
    ));
    drop(reader);
    w.shutdown().unwrap();
}

/// Review S8: every lease listing answers `NotFound`, the second look included, as for a store with no `leases/`.
#[test]
fn a_store_without_a_leases_directory_still_retires() {
    let (r, w, mut job) = side_job("side-no-lease-dir");
    drive(&r, &mut job, 55);
    for _ in 0..50_000 {
        r.fs.fail_nth(FaultOp::ReadDir, "leases", 0, std::io::ErrorKind::NotFound);
    }
    drive(&r, &mut job, 30);
    assert_eq!(retired_on_disk(&r, &w.store_id), 0);
    w.shutdown().unwrap();
}

#[test]
fn a_log_listing_that_fails_otherwise_retires_nothing() {
    let (r, w, mut job) = side_job("side-unlistable");
    drive(&r, &mut job, 55);
    for _ in 0..50_000 {
        r.fs.fail_nth(
            FaultOp::ReadDir,
            "log",
            0,
            std::io::ErrorKind::PermissionDenied,
        );
    }
    drive(&r, &mut job, 30);
    assert_eq!(lock(&job.report()).removed, 0);
    assert!(retired_on_disk(&r, &w.store_id) > 0);
    w.shutdown().unwrap();
}

#[test]
fn a_log_listing_that_fails_is_an_error_from_the_local_segments_not_none() {
    let (r, w, job) = side_job("side-local-segments");
    // The writer's maintenance and scan threads list `log/` too and could take the one-shot fault.
    w.shutdown().unwrap();
    r.fs.fail_nth(
        FaultOp::ReadDir,
        "log",
        0,
        std::io::ErrorKind::PermissionDenied,
    );
    let none = kvik_files::catalogue::Catalogue::new();
    assert!(job.local_segments(&none).is_err());
    assert!(
        job.local_segments(&none).is_ok(),
        "control: the fault fires once"
    );
}
