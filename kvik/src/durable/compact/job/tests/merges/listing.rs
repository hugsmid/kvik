//! Retirement and release against lease listings that fail (RC-16, Q-7210).

use super::*;
use crate::durable::read::source::{Pass, Read, Source};

/// Arms `n` lease listings that alternate success and `NotFound`, as a lease file removed between the directory
/// read and its metadata did on `StdFs` before RC-16: never two failures in a row, so never an absent directory.
/// The first listing fails, so the outcome does not depend on the parity of the listings already made.
fn alternate_lease_listings(r: &Rig, n: usize) {
    r.fs.fail_nth(FaultOp::ReadDir, "leases", 0, std::io::ErrorKind::NotFound);
    for _ in 0..n {
        r.fs.fail_nth(FaultOp::ReadDir, "leases", 1, std::io::ErrorKind::NotFound);
    }
}

#[test]
fn retirement_under_lease_listings_that_fail_with_not_found_unlinks_nothing_a_held_cut_reads() {
    let r = three_runs("listing-not-found");
    let w = open_on_clock(&r).unwrap();
    let id = w.store_id;
    let job = w.job.clone().unwrap();
    let series: Vec<u32> = (0..64).collect();
    let reader = w.reader().unwrap();
    // Q-7586: a cut lives `cut_max_age` from the last check that found its epoch current, and the epoch moves at
    // every announce; the cut held is the last one taken before the merge, renewed at every tick after it, and the
    // window after the merge stays inside its age. Only a live cut holds the lease (L-1).
    let mut v = reader.snapshot().unwrap();
    r.until("merged", || {
        tick(&r);
        if lock(&job).merges >= 1 {
            return true;
        }
        v = reader.snapshot().unwrap();
        false
    });
    let rows = || {
        let pass = Pass {
            series: &series,
            from: i64::MIN,
            to: i64::MAX,
            above: None,
            upto: v.cut().durable,
            revisions: false,
        };
        match reader.chunk_source(&v, false).read(&pass, u64::MAX / 4, 0) {
            Ok(Read::Rows(rows)) => Ok(rows.len()),
            Ok(Read::TooMany) => panic!("within the budget"),
            Err(e) => Err(e),
        }
    };
    let before = rows().unwrap();
    let held = || {
        tick(&r);
        reader.check(&v).unwrap();
    };
    for _ in 0..3 {
        held();
    }
    let on_disk = retired_on_disk(&r, &id);
    assert!(on_disk > 0, "control: the held lease keeps the inputs");
    alternate_lease_listings(&r, 400_000);
    for _ in 0..20 {
        held();
        std::thread::sleep(Duration::from_millis(8));
    }
    assert_eq!(lock(&job).removed, 0);
    assert_eq!(retired_on_disk(&r, &id), on_disk);
    assert_eq!(rows().unwrap(), before);
    drop(reader);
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
    r.fs.fail_nth(
        FaultOp::ReadDir,
        "log",
        0,
        std::io::ErrorKind::PermissionDenied,
    );
    assert!(job.local_segments().is_err());
    assert!(
        job.local_segments().is_ok(),
        "control: the fault fires once"
    );
    w.shutdown().unwrap();
}
