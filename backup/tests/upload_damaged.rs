//! A log segment whose local file is damaged or absent (`spec.md` §8 Continuous backup): the files above it go up, it
//! stays queued and named, and it is given up only where other files or recorded losses hold every position of it.

mod upload_support;

use std::collections::BTreeSet;
use std::io;
use std::time::Duration;

use kvik_backup::fake::{SinkFault, block_on};
use kvik_backup::keys::Keys;
use kvik_backup::upload::{BackupDriver, Step, UploadError};
use kvik_files::corruption::Corruption;
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{Acknowledgement, Body, OUTCOME_FROM_COPY};
use kvik_files::residence::{RELEASED_NO_COPY, Residence};
use kvik_files::withdrawn::SegmentWithdrawn;
use kvik_log::manifest::{LossCause, LostRange, RecordPosition};
use upload_support::*;

const NOW: Duration = Duration::from_secs(50);

fn key(d: &FileDescription) -> String {
    Keys::new(ID).file(d, 0)
}

fn seals<const N: usize>(h: &mut Harness) -> [FileDescription; N] {
    std::array::from_fn(|_| h.seal(10))
}

fn last(d: &FileDescription) -> Option<RecordPosition> {
    d.range.map(|r| r.1)
}

/// Steps to the failure the step reports once the whole queue was tried.
fn failure(d: &mut Driver) -> UploadError {
    match run_to_fault(d, NOW) {
        Step::Failed(e) => e,
        s => panic!("{s:?}"),
    }
}

fn hash_of(e: &UploadError) -> Option<FileRef> {
    match e {
        UploadError::LocalHash { file } => Some(*file),
        _ => None,
    }
}

fn idle(d: &mut Driver) {
    let s = run_to_fault(d, NOW);
    assert!(matches!(s, Step::Idle), "{s:?}");
    assert_eq!(d.progress().failing_since, None);
    assert_eq!(d.progress().queued_files, 0);
}

fn lose(h: &Harness, first: RecordPosition, last: RecordPosition) {
    let l = LostRange {
        positions: None,
        identity: first,
        first,
        last,
        file_id: 0,
        offset: 0,
        length: 0,
        cause: LossCause::Corruption,
        boot_id: [2; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    };
    lock(&h.app()).append(Body::LostRange(l), T0).unwrap();
}

/// The part of `d`'s range from its position `skip` on.
fn from(d: &FileDescription, skip: u64) -> (RecordPosition, RecordPosition) {
    let (a, b) = d.range.unwrap();
    ((a.0, a.1 + skip), b)
}

fn quarantine(h: &Harness, d: &FileDescription) {
    let q = Quarantine {
        file: d.clone(),
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    lock(&h.app()).append(q.to_body(), T0).unwrap();
}

/// The finding of `d` is cleared, its file whole again.
fn mended(h: &Harness, d: &FileDescription) {
    let epoch = lock(&h.app()).catalogue().hot_finding(d.file_ref());
    let a = Acknowledgement {
        losses: Vec::new(),
        outcome: Some(OUTCOME_FROM_COPY),
        restored: None,
        seen: vec![Corruption::File {
            file: d.file_ref(),
            epoch: epoch.unwrap(),
        }],
        rebuild: None,
        restated: None,
    };
    lock(&h.app()).append(Body::Acknowledgement(a), T0).unwrap();
}

/// Whether a record with a body `of` is in the bucket.
fn sent(h: &Harness, of: impl Fn(&Body) -> bool) -> bool {
    in_bucket(&h.sink.mem).iter().any(|u| of(&u.record.body))
}

#[test]
fn segments_above_a_damaged_one_go_up_and_it_stays_queued_and_named() {
    let mut h = Harness::new();
    let s1 = h.seal(10);
    let mut d = h.driver();
    idle(&mut d);
    let [s2, s3, s4] = seals(&mut h);
    h.put_local(&s2, Some(b"damaged"));
    for _ in 0..3 {
        let e = failure(&mut d);
        assert_eq!(hash_of(&e), Some(s2.file_ref()), "{e:?}");
        let p = d.progress();
        assert_eq!((p.queued_files, p.failing_since), (1, Some(NOW)));
        assert_eq!(p.last_error, Some(e.to_string()));
        assert_eq!(p.backed_up_through, last(&s1));
    }
    assert_eq!(
        [&s1, &s2, &s3, &s4].map(|s| h.puts_of(&key(s))),
        [1, 0, 1, 1]
    );
    assert_eq!(d.take_damaged(), [s2.file_ref(); 3]);
    // The record that lists it waits, and every later one behind it.
    let sealed = |s: &FileDescription| {
        let listed = |b: &Body| matches!(b, Body::Sealed(v) if v[0] == *s);
        in_bucket(&h.sink.mem)
            .iter()
            .any(|u| listed(&u.record.body))
    };
    assert!(sealed(&s1) && !sealed(&s2) && !sealed(&s3));
}

#[test]
fn segments_above_a_missing_one_go_up_and_the_error_names_its_file() {
    let mut h = Harness::new();
    let [s1, s2, s3] = seals(&mut h);
    h.put_local(&s2, None);
    let mut d = h.driver();
    match failure(&mut d) {
        UploadError::Unreadable { file, source } => {
            assert_eq!(
                (file, source.kind()),
                (s2.file_ref(), io::ErrorKind::NotFound)
            );
        }
        e => panic!("{e:?}"),
    }
    assert_eq!([&s1, &s2, &s3].map(|s| h.puts_of(&key(s))), [1, 0, 1]);
    assert_eq!(d.progress().queued_files, 1);
    // Back in place, it goes up.
    let bytes = h.segments[1].1.clone();
    h.put_local(&s2, Some(&bytes));
    idle(&mut d);
    h.check_done();
}

#[test]
fn a_damaged_segment_leaves_the_queue_once_live_compacted_files_hold_it() {
    for bytes in [Some(b"damaged".as_slice()), None] {
        let mut h = Harness::new();
        let [_, s2, s3] = seals(&mut h);
        h.put_local(&s2, bytes);
        let mut d = h.driver();
        failure(&mut d);
        let s1 = h.segments[0].0.clone();
        h.publish(30, &s1);
        failure(&mut d);
        let c = h.publish(30, &s2);
        if bytes.is_some() {
            assert_eq!(hash_of(&failure(&mut d)), Some(s2.file_ref()));
            quarantine(&h, &s2);
        }
        idle(&mut d);
        assert_eq!(
            d.progress().given_up_absent,
            if bytes.is_none() {
                vec![s2.file_ref()]
            } else {
                vec![]
            }
        );
        let given_up = BTreeSet::from([s2.file_ref()]);
        h.check_done_but(&given_up);
        assert_eq!(d.progress().backed_up_through, last(&s3));
        assert_eq!((h.puts_of(&key(&s2)), h.puts_of(&key(&c))), (0, 1));
        // After a restart it is tried once more and given up in the same step.
        drop(d);
        h.reopen();
        let mut d = h.driver();
        idle(&mut d);
        assert_eq!(d.progress().backed_up_through, last(&s3));
        h.check_done_but(&given_up);
    }
}

/// The figure waits for the holder's own copy.
#[test]
fn a_given_up_segment_counts_as_backed_up_only_once_its_holder_is_sent() {
    let mut h = Harness::new();
    let [s1, s2, s3] = seals(&mut h);
    h.put_local(&s2, Some(b"damaged"));
    h.publish(30, &s1);
    let c = h.publish(30, &s2);
    quarantine(&h, &s2);
    let mut d = h.driver();
    let mut up = false;
    loop {
        let step = block_on(d.step(NOW));
        let copy = |b: &Body| {
            kvik_files::tier::CopyVerified::from_body(b)
                .is_some_and(|x| x.unwrap().file.file_ref() == c.file_ref())
        };
        up |= sent(&h, copy);
        let past = d.progress().backed_up_through > last(&s1);
        assert!(up || !past, "{:?}", d.progress());
        match step {
            Step::Progress => {}
            Step::Idle => break,
            s => panic!("{s:?}"),
        }
    }
    assert_eq!(d.progress().backed_up_through, last(&s3));
}

#[test]
fn a_damaged_segment_leaves_the_queue_once_a_recorded_loss_covers_it() {
    let mut h = Harness::new();
    let [_, s2, s3] = seals(&mut h);
    h.put_local(&s2, Some(b"damaged"));
    let mut d = h.driver();
    failure(&mut d);
    let (first, end) = s2.range.unwrap();
    lose(&h, first, (0, first.1 + 4));
    failure(&mut d);
    lose(&h, (0, first.1 + 5), end);
    quarantine(&h, &s2);
    idle(&mut d);
    h.check_done_but(&BTreeSet::from([s2.file_ref()]));
    assert_eq!(d.progress().backed_up_through, last(&s3));
}

/// The figure waits for the record of the loss.
#[test]
fn a_given_up_segment_counts_as_backed_up_only_once_its_loss_is_sent() {
    let mut h = Harness::new();
    let s1 = h.seal(10);
    let mut d = h.driver();
    idle(&mut d);
    let [s2, s3] = seals(&mut h);
    h.put_local(&s2, Some(b"damaged"));
    quarantine(&h, &s2);
    failure(&mut d);
    assert_eq!(d.progress().backed_up_through, last(&s1));
    let (first, end) = s2.range.unwrap();
    lose(&h, first, end);
    loop {
        let step = block_on(d.step(NOW));
        let up = sent(&h, |b| matches!(b, Body::LostRange(_)));
        let past = d.progress().backed_up_through > last(&s1);
        assert!(up || !past, "{:?}", d.progress());
        match step {
            Step::Progress => {}
            Step::Idle => break,
            s => panic!("{s:?}"),
        }
    }
    assert_eq!(d.progress().backed_up_through, last(&s3));
}

/// A sent holder has a part of the segment and a recorded loss the rest, be it one position at either end.
#[test]
fn a_given_up_segment_held_in_part_counts_as_backed_up_only_once_its_loss_is_sent() {
    for (held, lost) in [((5, 9), (0, 4)), ((1, 9), (0, 0)), ((0, 8), (9, 9))] {
        let mut h = Harness::new();
        let s1 = h.seal(10);
        let mut d = h.driver();
        idle(&mut d);
        let [s2, _s3] = seals(&mut h);
        h.put_local(&s2, Some(b"damaged"));
        quarantine(&h, &s2);
        let (first, end) = s2.range.unwrap();
        assert_eq!(end.1, first.1 + 9);
        let at = |(a, z): (u64, u64)| ((first.0, first.1 + a), (first.0, first.1 + z));
        h.publish(30, &s1);
        h.publish_run(30, &s2, &[at(held)]);
        failure(&mut d);
        let (from, to) = at(lost);
        lose(&h, from, to);
        let mut waited = false;
        loop {
            let step = block_on(d.step(NOW));
            let through = d.progress().backed_up_through;
            if !sent(&h, |b| matches!(b, Body::LostRange(_))) {
                assert_eq!(through, last(&s1), "{lost:?}: {step:?}");
                waited = true;
            }
            match step {
                Step::Progress => {}
                Step::Idle => break,
                s => panic!("{s:?}"),
            }
        }
        assert!(waited);
        assert!(d.progress().backed_up_through >= Some(end));
    }
}

/// One read that does not match is no finding (Q-10256): the segment stays owed, though compacted files hold it.
#[test]
fn a_held_segment_read_wrong_once_goes_up() {
    let mut h = Harness::new();
    let [s1, s2, s3] = seals(&mut h);
    h.publish(30, &s1);
    h.publish(30, &s2);
    let good = h.segments[1].1.clone();
    h.put_local(&s2, Some(b"damaged"));
    let mut d = h.driver();
    while d.take_damaged().is_empty() {
        let s = block_on(d.step(NOW));
        assert!(matches!(s, Step::Progress | Step::Failed(_)), "{s:?}");
        assert!(d.progress().backed_up_through <= last(&s1));
    }
    assert_eq!(hash_of(&failure(&mut d)), Some(s2.file_ref()));
    assert_eq!(d.progress().failing_since, Some(NOW));
    assert!(d.progress().backed_up_through <= last(&s1));
    h.put_local(&s2, Some(&good));
    idle(&mut d);
    assert_eq!(h.puts_of(&key(&s2)), 1);
    assert_eq!(d.progress().backed_up_through, last(&s3));
    h.check_done();
}

#[test]
fn a_given_up_segment_whose_finding_is_cleared_goes_up() {
    let mut h = Harness::new();
    let [s1, s2, _] = seals(&mut h);
    h.publish(30, &s1);
    h.publish(30, &s2);
    let good = h.segments[1].1.clone();
    h.put_local(&s2, Some(b"damaged"));
    quarantine(&h, &s2);
    let mut d = h.driver();
    idle(&mut d);
    assert_eq!(h.puts_of(&key(&s2)), 0);
    h.put_local(&s2, Some(&good));
    mended(&h, &s2);
    idle(&mut d);
    assert_eq!(h.puts_of(&key(&s2)), 1);
}

#[test]
fn a_given_up_segment_that_comes_back_goes_up() {
    let mut h = Harness::new();
    let [s1, s2, _] = seals(&mut h);
    h.publish(30, &s1);
    h.publish(30, &s2);
    let good = h.segments[1].1.clone();
    h.put_local(&s2, None);
    let mut d = h.driver();
    idle(&mut d);
    assert_eq!(d.progress().given_up_absent, [s2.file_ref()]);
    h.put_local(&s2, Some(&good));
    idle(&mut d);
    assert_eq!(d.progress().given_up_absent, []);
    assert_eq!(h.puts_of(&key(&s2)), 1);
}

#[test]
fn a_damaged_segment_covered_in_part_stays_queued() {
    let mut h = Harness::new();
    let s1 = h.seal(10);
    let mut d = h.driver();
    idle(&mut d);
    let [s2, _] = seals(&mut h);
    h.put_local(&s2, Some(b"damaged"));
    failure(&mut d);
    lose(&h, s2.range.unwrap().0, (0, s2.range.unwrap().0.1 + 3));
    assert_eq!(hash_of(&failure(&mut d)), Some(s2.file_ref()));
    h.publish(30, &s1);
    h.publish_run(30, &s2, &[from(&s2, 5)]);
    assert_eq!(hash_of(&failure(&mut d)), Some(s2.file_ref()));
    assert_eq!(d.progress().queued_files, 1);
    assert_eq!(d.progress().backed_up_through, last(&s1));
}

/// Files of one run hold different series over one range, so one damaged leaves the segment's facts uncovered.
#[test]
fn a_damaged_holder_covers_nothing() {
    let mut h = Harness::new();
    let [s1, s2, _] = seals(&mut h);
    h.put_local(&s2, Some(b"damaged"));
    h.publish(30, &s1);
    let run = h.publish_run(30, &s2, &[s2.range.unwrap()]);
    quarantine(&h, &run[0]);
    let mut d = h.driver();
    assert_eq!(hash_of(&failure(&mut d)), Some(s2.file_ref()));
    assert_eq!(d.progress().queued_files, 1);
}

#[test]
fn a_damaged_segment_restated_since_goes_up() {
    let mut h = Harness::new();
    let [_, s2, s3] = seals(&mut h);
    h.put_local(&s2, Some(b"damaged"));
    let mut d = h.driver();
    failure(&mut d);
    let again = h.restate(1, 1);
    idle(&mut d);
    assert_eq!(h.puts_of(&Keys::new(ID).file(&again, 1)), 1);
    assert_eq!(h.puts_of(&key(&s2)), 0);
    assert_eq!(d.progress().backed_up_through, last(&s3));
    h.check_done();
}

#[test]
fn a_damaged_segment_mended_in_place_goes_up() {
    let mut h = Harness::new();
    let [_, s2, s3] = seals(&mut h);
    h.put_local(&s2, Some(b"damaged"));
    let mut d = h.driver();
    failure(&mut d);
    let bytes = h.segments[1].1.clone();
    h.put_local(&s2, Some(&bytes));
    idle(&mut d);
    assert_eq!(d.progress().backed_up_through, last(&s3));
    h.check_done();
}

/// Found gone, then back damaged: owed until an upload has read it, then given up as damaged.
#[test]
fn a_held_segment_back_damaged_is_given_up_by_its_finding() {
    let mut h = Harness::new();
    let [s1, s2, s3] = seals(&mut h);
    h.put_local(&s2, None);
    let mut d = h.driver();
    failure(&mut d);
    h.publish(30, &s1);
    h.publish(30, &s2);
    idle(&mut d);
    h.put_local(&s2, Some(b"damaged"));
    assert_eq!(hash_of(&failure(&mut d)), Some(s2.file_ref()));
    assert_eq!(d.progress().given_up_absent, []);
    quarantine(&h, &s2);
    idle(&mut d);
    assert_eq!(h.puts_of(&key(&s2)), 0);
    assert_eq!(d.progress().backed_up_through, last(&s3));
}

#[test]
fn a_sink_failure_still_ends_the_step_at_its_file() {
    let mut h = Harness::new();
    let [s1, s2, s3] = seals(&mut h);
    h.put_local(&s1, Some(b"damaged"));
    let mut d = h.driver();
    // Reported missing after its `put`, the second segment is awaited; nothing else goes up meanwhile.
    h.sink.mem.fault(&key(&s2), Some(SinkFault::Absent));
    for _ in 0..3 {
        let s = run_to_fault(&mut d, NOW);
        assert!(matches!(s, Step::Retry { .. }), "{s:?}");
        assert_eq!([&s2, &s3].map(|s| h.puts_of(&key(s))), [1, 0]);
    }
    h.sink.mem.fault(&key(&s2), None);
    assert_eq!(hash_of(&failure(&mut d)), Some(s1.file_ref()));
    assert_eq!([&s2, &s3].map(|s| h.puts_of(&key(s))), [1, 1]);
}

#[test]
fn progress_does_not_end_the_failure_while_a_segment_is_left_behind() {
    let mut h = Harness::new();
    let [_, s2, _] = seals(&mut h);
    h.put_local(&s2, Some(b"damaged"));
    let mut d = h.driver();
    let error = failure(&mut d).to_string();
    let later = NOW * 2;
    h.seal(10);
    for step in 0.. {
        let r = block_on(d.step(later));
        let p = d.progress();
        assert_eq!(p.failing_since, Some(NOW), "step {step}: {r:?}");
        assert_eq!(p.last_error.as_ref(), Some(&error));
        match r {
            Step::Progress => {}
            Step::Failed(_) => {
                assert!(step > 0, "the new segment went up first");
                break;
            }
            r => panic!("{r:?}"),
        }
    }
}

/// Two files behind: each is tried once a round, and each is owed.
#[test]
fn every_file_left_behind_is_tried_again_each_round() {
    let mut h = Harness::new();
    let [s1, s2, s3] = seals(&mut h);
    h.put_local(&s1, Some(b"damaged"));
    h.put_local(&s3, None);
    let mut d = h.driver();
    failure(&mut d);
    assert_eq!(d.progress().queued_files, 2);
    assert_eq!(h.puts_of(&key(&s2)), 1);
    let bytes = h.segments[2].1.clone();
    h.put_local(&s3, Some(&bytes));
    assert_eq!(hash_of(&failure(&mut d)), Some(s1.file_ref()));
    assert_eq!(h.puts_of(&key(&s3)), 1);
    assert_eq!(d.progress().queued_files, 1);
    assert_eq!(s1.kind, kind::LOG_SEGMENT);
}

#[test]
fn a_given_up_segment_once_released_is_neither_named_absent_nor_queued_again() {
    let mut h = Harness::new();
    let [s1, s2, _] = seals(&mut h);
    h.publish(30, &s1);
    h.publish(30, &s2);
    h.put_local(&s2, None);
    let mut d = h.driver();
    idle(&mut d);
    assert_eq!(d.progress().given_up_absent, [s2.file_ref()]);
    let released = Residence {
        segments: vec![s2.clone()],
        residence: RELEASED_NO_COPY,
    };
    lock(&h.app()).append(released.to_body(), T0).unwrap();
    idle(&mut d);
    assert_eq!(d.progress().given_up_absent, []);
}

#[test]
fn a_given_up_segment_is_not_named_absent_once_it_is_withdrawn() {
    let mut h = Harness::new();
    let [_, s2, _] = seals(&mut h);
    let (first, end) = s2.range.unwrap();
    lose(&h, first, end);
    h.put_local(&s2, None);
    let mut d = h.driver();
    idle(&mut d);
    assert_eq!(d.progress().given_up_absent, [s2.file_ref()]);
    let withdrawn = SegmentWithdrawn {
        file: s2,
        finding: None,
    };
    lock(&h.app()).append(withdrawn.to_body(), T0).unwrap();
    idle(&mut d);
    assert_eq!(d.progress().given_up_absent, []);
}
