use super::parts_and_lookup::{reader, store};
use crate::fs::FaultOp;

#[test]
fn a_log_listing_that_fails_other_than_by_absence_is_an_error_not_an_empty_log() {
    let (fs, log) = store(10);
    let r = reader(&fs, 11);
    fs.fail_nth(
        FaultOp::ReadDir,
        "log",
        0,
        std::io::ErrorKind::PermissionDenied,
    );
    assert!(r.segments().is_err(), "row 3: the listing's error");
    let mut r = reader(&fs, 12);
    fs.fail_nth(
        FaultOp::ReadDir,
        "log",
        0,
        std::io::ErrorKind::PermissionDenied,
    );
    assert!(r.position_at(i64::MAX, &|_, _, _| false).is_err());
    let mut r = reader(&fs, 13);
    fs.fail_nth(
        FaultOp::ReadDir,
        "log",
        0,
        std::io::ErrorKind::PermissionDenied,
    );
    assert!(r.refresh().is_err(), "a first pass is never Ok and empty");
    log.shutdown().unwrap();
}
