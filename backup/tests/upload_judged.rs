//! The upload queue around a copy judged lost or damaged in the bucket (Q-12777, Q-12778): what goes up again, what
//! never can, and that neither stops the rest.

mod upload_support;

use std::time::Duration;

use kvik_backup::keys::Keys;
use kvik_backup::upload::{BackupDriver, Step, UploadError};
use kvik_files::catalogue::Tier;
use kvik_files::desc::FileDescription;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::Body;
use kvik_files::residence::{RELEASED_DEEP, Residence};
use kvik_log::fs::Fs;
use kvik_log::name::SegmentName;
use upload_support::*;

fn judge(h: &Harness, d: &FileDescription, reason: Reason) {
    let q = Quarantine {
        file: d.clone(),
        reason,
        copy_tried: CopyTried::Deep,
    };
    lock(&h.app()).append(q.to_body(), T0).unwrap();
}

fn key(d: &FileDescription) -> String {
    Keys::new(ID).file(d, 0)
}

fn verified(h: &Harness, d: &FileDescription) -> bool {
    let app = h.app();
    let app = lock(&app);
    let e = app.catalogue().file(d.file_ref()).unwrap();
    e.verified.contains(&Tier::Deep)
}

/// Steps until idle; any failure is a stall.
fn idle(d: &mut Driver) {
    run_idle(d, &mut Duration::default());
    assert_eq!(d.progress().failing_since, None);
}

#[test]
fn a_file_judged_lost_goes_up_again_and_counts_as_backed_up_only_then() {
    let mut h = Harness::new();
    let s1 = h.seal(10);
    let s2 = h.seal(10);
    h.seal(10);
    let mut d = h.driver();
    idle(&mut d);
    let through = d.progress().backed_up_through;
    assert!(through >= Some((0, 20)), "{through:?}");
    h.sink.mem.remove(&key(&s2));
    judge(&h, &s2, Reason::LostInBucket);
    h.kill_sink_from(Some(0));
    let r = kvik_backup::fake::block_on(d.step(Duration::ZERO));
    assert!(matches!(r, Step::Retry { .. }), "{r:?}");
    h.heal();
    assert!(!verified(&h, &s2) && verified(&h, &s1));
    // The file goes up, its record not yet: nothing past the first segment counts.
    let r = kvik_backup::fake::block_on(d.step(Duration::ZERO));
    assert!(matches!(r, Step::Progress), "{r:?}");
    assert_eq!(d.progress().backed_up_through, Some((0, 10)));
    idle(&mut d);
    assert!(verified(&h, &s2));
    assert_eq!(h.puts_of(&key(&s2)), 2);
    assert_eq!(h.puts_of(&key(&s1)), 1);
    assert_eq!(d.progress().backed_up_through, through);
}

#[test]
fn a_file_whose_object_holds_other_content_stalls_no_other_upload() {
    let mut h = Harness::new();
    let s1 = h.seal(10);
    let mut d = h.driver();
    idle(&mut d);
    h.sink.mem.set(&key(&s1), b"something else");
    judge(&h, &s1, Reason::DamagedInDeep);
    let s2 = h.seal(10);
    idle(&mut d);
    assert!(verified(&h, &s2) && !verified(&h, &s1));
    assert_eq!(h.puts_of(&key(&s1)), 1);
    assert_eq!(d.progress().queued_files, 0);
    assert_eq!(d.progress().queued_records, 1, "the settled last record");
    // Once a person removed it and the check judged it absent, it goes up again.
    h.sink.mem.remove(&key(&s1));
    judge(&h, &s1, Reason::LostInBucket);
    idle(&mut d);
    assert!(verified(&h, &s1));
}

/// A record naming a file that can never be verified again does not hold the records after it.
#[test]
fn a_record_waiting_for_a_file_no_put_can_bring_goes_up() {
    let mut h = Harness::new();
    let s1 = h.seal(10);
    let mut d = h.driver();
    while !verified(&h, &s1) {
        let r = kvik_backup::fake::block_on(d.step(Duration::ZERO));
        assert!(matches!(r, Step::Progress), "{r:?}");
    }
    h.sink.mem.set(&key(&s1), b"something else");
    judge(&h, &s1, Reason::DamagedInDeep);
    let s2 = h.seal(10);
    idle(&mut d);
    assert!(verified(&h, &s2));
    assert!(in_bucket(&h.sink.mem).len() >= 4);
}

#[test]
fn a_released_segment_judged_lost_with_no_local_file_stalls_no_other_upload() {
    let mut h = Harness::new();
    let s1 = h.seal(10);
    let mut d = h.driver();
    idle(&mut d);
    let released = Residence {
        segments: vec![s1.clone()],
        residence: RELEASED_DEEP,
    };
    lock(&h.app()).append(released.to_body(), T0).unwrap();
    let name = SegmentName {
        generation: 0,
        file_id: s1.file_id,
        sealed: true,
    };
    h.fs.remove_file(&h.dir.join("log").join(name.to_string()))
        .unwrap();
    h.sink.mem.remove(&key(&s1));
    judge(&h, &s1, Reason::LostInBucket);
    let s2 = h.seal(10);
    idle(&mut d);
    assert!(verified(&h, &s2) && !verified(&h, &s1));
    assert_eq!(d.progress().queued_files, 0);
}

#[test]
fn a_file_judged_lost_whose_local_file_does_not_open_stays_owed() {
    let mut h = Harness::new();
    let s1 = h.seal(10);
    let mut d = h.driver();
    idle(&mut d);
    h.sink.mem.remove(&key(&s1));
    judge(&h, &s1, Reason::LostInBucket);
    let name = SegmentName {
        generation: 0,
        file_id: s1.file_id,
        sealed: true,
    };
    h.fs.fail_opens(Some(&name.to_string()));
    let failed = loop {
        match kvik_backup::fake::block_on(d.step(Duration::ZERO)) {
            Step::Progress => {}
            s => break s,
        }
    };
    assert!(
        matches!(failed, Step::Failed(UploadError::Io(_))),
        "{failed:?}"
    );
    h.fs.fail_opens(None);
    idle(&mut d);
    assert!(verified(&h, &s1));
}

/// Its copy record waits to go up when its object is judged lost: the record does not hold the new upload.
#[test]
fn a_copy_record_not_yet_uploaded_does_not_stall_on_an_object_judged_lost_since() {
    let mut h = Harness::new();
    let s1 = h.seal(10);
    let mut d = h.driver();
    while !verified(&h, &s1) {
        let r = kvik_backup::fake::block_on(d.step(Duration::ZERO));
        assert!(matches!(r, Step::Progress), "{r:?}");
    }
    drop(d);
    h.reopen();
    h.sink.mem.remove(&key(&s1));
    judge(&h, &s1, Reason::LostInBucket);
    let mut d = h.driver();
    idle(&mut d);
    assert!(verified(&h, &s1));
    assert_eq!(h.puts_of(&key(&s1)), 2);
    let copies = h
        .records()
        .iter()
        .filter(|r| matches!(r.body, Body::Other { .. }))
        .count();
    assert_eq!(copies, 3, "two copy records and the finding");
}
