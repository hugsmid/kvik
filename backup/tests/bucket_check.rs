//! The scheduled check of the bucket (Q-82, Q-10257, Q-12776 to Q-12783): which lookups count, what
//! is recorded, and what a pass asks of the bucket.

mod check_support;
mod upload_support;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use check_support::*;
use kvik_backup::check::CheckStep;
use kvik_backup::envelope::Envelope;
use kvik_backup::fake::{SinkFault, TestEnvelope, block_on};
use kvik_backup::fetch::Judge;
use kvik_backup::keys::Keys;
use kvik_backup::port::{ManifestPort, PortError};
use kvik_files::appender::Settled;
use kvik_files::catalogue::Catalogue;
use kvik_files::desc::FileRef;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{Body, Record};
use kvik_files::residence::{RELEASED_DEEP, Residence};
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::manifest::LossCause;
use upload_support::*;

#[test]
fn an_object_is_lost_at_its_third_lookup_ten_minutes_after_the_first() {
    let mut r = Run::new(2, every(5 * MIN));
    r.h.sink.mem.remove(&r.key(0));
    r.until(10 * MIN - Duration::from_nanos(1));
    assert_eq!(r.stats(&r.key(0)), [Duration::ZERO, 5 * MIN]);
    assert_eq!(r.findings(), []);
    r.pass();
    assert_eq!(r.stats(&r.key(0)), [Duration::ZERO, 5 * MIN, 10 * MIN]);
    assert_eq!(r.findings(), r.lost(0));
    assert_eq!(r.now, 10 * MIN);
    assert!(!r.verified(0) && r.verified(1));
}

#[test]
fn three_lookups_inside_ten_minutes_judge_nothing() {
    let mut r = Run::new(2, every(MIN));
    r.h.sink.mem.remove(&r.key(0));
    r.until(10 * MIN - Duration::from_nanos(1));
    assert_eq!(r.stats(&r.key(0)), [Duration::ZERO, MIN, 2 * MIN]);
    assert_eq!(r.findings(), []);
    r.pass();
    assert_eq!(r.stats(&r.key(0)).last(), Some(&(10 * MIN)));
    assert_eq!(r.findings(), r.lost(0));
}

#[test]
fn two_lookups_over_ten_minutes_judge_nothing() {
    let mut r = Run::new(2, every(11 * MIN));
    r.h.sink.mem.remove(&r.key(0));
    r.until(21 * MIN);
    assert_eq!(r.stats(&r.key(0)), [Duration::ZERO, 11 * MIN]);
    assert_eq!(r.findings(), []);
    r.pass();
    assert_eq!(r.now, 22 * MIN);
    assert_eq!(r.findings(), r.lost(0));
}

#[test]
fn an_absent_store_descriptor_counts_no_lookup() {
    let mut r = Run::new(1, every(5 * MIN));
    let store = Keys::new(ID).store();
    let descriptor = r.h.sink.mem.objects()[&store].clone();
    r.h.sink.mem.remove(&r.key(0));
    r.h.sink.mem.remove(&store);
    r.until(60 * MIN);
    assert_eq!(r.stats(&r.key(0)).len(), 13);
    assert_eq!(r.findings(), []);
    r.h.sink.mem.set(&store, &descriptor);
    r.now = 65 * MIN;
    r.until(75 * MIN - Duration::from_nanos(1));
    assert_eq!(r.findings(), []);
    r.pass();
    assert_eq!(r.now, 75 * MIN, "three lookups from the first answered");
    assert_eq!(r.findings(), r.lost(0));
}

#[test]
fn an_unreachable_bucket_counts_no_lookup() {
    let mut r = Run::new(1, every(5 * MIN));
    r.h.sink.mem.remove(&r.key(0));
    while r.stats(&r.key(0)).is_empty() {
        r.step();
    }
    r.h.kill_sink_from(Some(0));
    r.until(60 * MIN);
    assert_eq!(r.findings(), []);
    r.h.heal();
    r.now = 65 * MIN;
    r.until(70 * MIN - Duration::from_nanos(1));
    assert_eq!(r.findings(), [], "two answered lookups an hour apart");
    r.pass();
    assert_eq!(r.findings(), r.lost(0));
}

#[test]
fn a_restart_starts_the_lookups_of_an_absent_object_again() {
    let mut r = Run::new(1, every(5 * MIN));
    r.h.sink.mem.remove(&r.key(0));
    r.until(9 * MIN);
    r.restart();
    r.now = 10 * MIN;
    r.until(20 * MIN - Duration::from_nanos(1));
    assert_eq!(r.findings(), []);
    r.pass();
    assert_eq!(r.findings(), r.lost(0));
}

#[test]
fn a_key_missing_from_a_listing_and_found_by_stat_is_not_absent() {
    let mut r = Run::new(3, every(5 * MIN));
    r.h.sink.mem.fault(&r.key(1), Some(SinkFault::Lagging));
    r.cfg.sample = false;
    r.restart();
    r.pass();
    assert_eq!(r.now, Duration::ZERO);
    assert_eq!(r.stats(&r.key(1)).len(), 1);
    assert_eq!(r.findings(), []);
}

/// Matrix row 22.
#[test]
fn an_object_absent_on_two_lookups_then_present_records_nothing() {
    let mut r = Run::new(2, every(5 * MIN));
    let before = r.h.records().len();
    r.h.sink.mem.fault(&r.key(0), Some(SinkFault::Absent));
    r.until(5 * MIN);
    assert_eq!(r.stats(&r.key(0)).len(), 2);
    r.h.sink.mem.fault(&r.key(0), None);
    r.pass();
    assert_eq!(r.now, 10 * MIN);
    assert_eq!(r.h.records().len(), before);
    assert!(r.verified(0));
}

/// Matrix row 23.
#[test]
fn a_lost_object_with_a_clean_local_copy_is_uploaded_again() {
    let mut r = Run::new(2, every(5 * MIN));
    r.h.sink.mem.remove(&r.key(0));
    r.pass();
    assert_eq!(r.findings(), r.lost(0));
    r.upload();
    assert!(r.verified(0));
    assert_eq!(r.h.puts_of(&r.key(0)), 2);
    assert_eq!(r.losses(), []);
    let c = r.snapshot();
    assert!(c.quarantined().is_empty());
    assert_eq!(c.corruptions().filter(|(_, seen)| !seen).count(), 1);
    r.now += 30 * DAY;
    r.pass();
    assert_eq!(r.findings(), r.lost(0), "judged once");
}

#[test]
fn an_object_with_other_content_is_a_deep_finding_and_stalls_no_other_upload() {
    for listed in [true, false] {
        let mut r = Run::new(1, every(5 * MIN));
        r.h.sink.mem.set(&r.key(0), b"another writer's bytes");
        if !listed {
            r.h.sink.mem.fault(&r.key(0), Some(SinkFault::Lagging));
        }
        r.pass();
        let deep = vec![(r.file(0).file_ref(), Reason::DamagedInDeep)];
        assert_eq!(r.findings(), deep, "listed {listed}");
        r.h.seal(50);
        r.upload();
        assert!(r.verified(1) && !r.verified(0));
        r.now += 30 * DAY;
        r.pass();
        assert_eq!(r.findings(), deep, "found once");
        // Removed by hand, it is judged absent and goes up again.
        r.h.sink.mem.remove(&r.key(0));
        r.now += 30 * DAY;
        r.pass();
        assert_eq!(r.findings()[1..], r.lost(0));
        r.upload();
        assert!(r.verified(0));
    }
}

/// The other order of the events above (Q-12777).
#[test]
fn other_content_under_the_key_of_a_file_judged_lost_is_a_deep_finding_and_stalls_no_other_upload()
{
    let mut r = Run::new(2, every(5 * MIN));
    r.h.sink.mem.remove(&r.key(0));
    r.pass();
    assert_eq!(r.findings(), r.lost(0));
    r.h.sink.mem.set(&r.key(0), b"another writer's bytes");
    r.now += 30 * DAY;
    r.pass();
    let deep = (r.file(0).file_ref(), Reason::DamagedInDeep);
    assert_eq!(r.findings()[1..], [deep]);
    r.h.seal(50);
    r.upload();
    assert!(r.verified(2) && !r.verified(0));
    r.now += 30 * DAY;
    r.pass();
    assert_eq!(r.findings().len(), 2, "found once");
}

#[test]
fn three_downloads_that_do_not_verify_are_a_deep_finding() {
    let mut r = Run::new(1, every(5 * MIN));
    r.h.sink.mem.fault(&r.key(0), Some(SinkFault::Corrupt));
    r.until(5 * MIN);
    assert_eq!((r.downloads().len(), r.findings().len()), (2, 0));
    r.pass();
    assert_eq!(r.downloads().len(), 3);
    let deep = vec![(r.file(0).file_ref(), Reason::DamagedInDeep)];
    assert_eq!(r.findings(), deep);
}

#[test]
fn a_pass_downloads_one_object_and_the_next_pass_another() {
    let mut r = Run::new(3, every(5 * MIN));
    for n in 1..=4 {
        let steps = r.pass();
        let sampled = |s: &&CheckStep| matches!(s, CheckStep::Sampled { .. });
        assert_eq!(steps.iter().filter(sampled).count(), 1);
        assert_eq!(r.downloads().len(), n);
        let CheckStep::Idle { next: Some(next) } = r.step() else {
            panic!("a pass has just ended")
        };
        assert_eq!(next, T0 + (r.now + 30 * DAY).as_nanos() as i64);
        r.now += 30 * DAY;
    }
    let want = [r.key(0), r.key(1), r.key(2), r.key(0)];
    assert_eq!(r.downloads(), want);
}

#[test]
fn a_superseded_object_is_never_looked_up_or_sampled() {
    let mut h = Harness::new();
    h.seal(20);
    h.seal(20);
    let mut r = Run::of(h, every(5 * MIN));
    let old = r.key(0);
    r.h.restate(0, 1);
    r.upload();
    let new = Keys::new(ID).file(&r.file(0), 1);
    // A restatement no record gives: a record lost in a rebuild, or another store.
    let ahead = Keys::new(ID).file(&r.file(1), 7);
    r.h.sink.mem.set(&ahead, b"ahead");
    r.h.sink.mem.set(&format!("{old}.bak"), b"unknown");
    for _ in 0..4 {
        r.pass();
        let l = r.check.as_ref().unwrap().listing();
        assert_eq!((l.current, l.superseded, l.ahead), (2, 1, 1));
        assert_eq!((l.pending, l.unknown), (0, 1));
        r.now += 30 * DAY;
    }
    r.h.sink.mem.remove(&old);
    r.pass();
    let asked: BTreeSet<String> = lock(&r.sink.calls).iter().map(|c| c.2.clone()).collect();
    assert!(
        !asked.contains(&old) && !asked.contains(&ahead),
        "{asked:?}"
    );
    assert!(asked.contains(&new));
    assert_eq!(r.findings(), []);
}

#[test]
fn a_pass_lists_one_page_per_thousand_objects_and_stats_no_listed_object() {
    let mut r = Run::new(5, every(5 * MIN));
    for i in 0..1_995u64 {
        let other = format!("{}files/7f/00000000-{i:016x}", &r.key(0)[..33]);
        r.h.sink.mem.set(&other, b"unknown");
    }
    r.cfg.sample = false;
    r.restart();
    let ops = r.h.sink.mem.ops();
    r.pass();
    assert_eq!(r.h.sink.mem.ops() - ops, 1 + 2, "the log, then two pages");
    let l = r.check.as_ref().unwrap().listing();
    assert_eq!((l.current, l.unknown), (5, 1_995));
    r.cfg.sample = true;
    r.now += 30 * DAY;
    r.restart();
    let ops = r.h.sink.mem.ops();
    r.pass();
    assert_eq!(r.h.sink.mem.ops() - ops, 3 + 2, "and the sampled object's");
}

#[test]
fn a_bucket_with_no_copy_recorded_starts_no_pass() {
    let mut r = Run::of(Harness::new(), every(5 * MIN));
    assert!(matches!(r.step(), CheckStep::Idle { next: None }));
    r.h.seal(10);
    assert!(matches!(r.step(), CheckStep::Idle { next: None }));
    r.upload();
    assert!(matches!(r.step(), CheckStep::Listed), "at once");
}

/// Three segments; the second is on no local disk and its object is gone.
fn evicted(judge: Judge) -> Run {
    let mut r = Run::new(3, judge);
    r.evict(1);
    r.h.sink.mem.remove(&r.key(1));
    r
}

#[test]
fn an_evicted_file_lost_in_the_bucket_is_a_lost_range_of_cause_3() {
    let mut r = evicted(every(5 * MIN));
    r.pass();
    assert_eq!(r.findings(), r.lost(1));
    let l = r.losses();
    assert_eq!(l.len(), 1, "{l:?}");
    assert_eq!((l[0].first, l[0].last), ((0, 11), (0, 20)));
    assert_eq!((l[0].identity, l[0].extends), ((0, 11), false));
    assert_eq!((l[0].cause, l[0].file_id), (LossCause::LostInBucket, 2));
    r.now += 30 * DAY;
    r.pass();
    assert_eq!((r.losses().len(), r.findings().len()), (1, 1));
}

/// Its positions are held by a compacted file: by its local file, or by its copy in the bucket, which a restore reads.
#[test]
fn positions_a_live_compacted_file_holds_are_no_lost_range() {
    for holder_local in [true, false] {
        let mut h = Harness::new();
        let s = h.seal(20);
        h.publish(30, &s);
        let mut r = Run::of(h, every(5 * MIN));
        r.evict(0);
        if !holder_local {
            r.evict(1);
        }
        r.h.sink.mem.remove(&r.key(0));
        r.pass();
        assert_eq!((r.findings(), r.losses()), (r.lost(0), vec![]));
        if !holder_local {
            r.h.sink.mem.remove(&r.key(1));
            r.now += 30 * DAY;
            r.pass();
            assert_eq!(r.losses().len(), 1, "lost with its last holder");
        }
    }
}

#[test]
fn a_released_segment_judged_lost_is_no_lost_range_and_comes_back_when_it_answers() {
    let mut r = evicted(every(5 * MIN));
    let released = Residence {
        segments: vec![r.file(1)],
        residence: RELEASED_DEEP,
    };
    let bytes = {
        let env = TestEnvelope::new(KEY);
        env.seal(&r.key(1), &r.h.segments[1].1).unwrap()
    };
    lock(&r.h.app()).append(released.to_body(), T0).unwrap();
    r.pass();
    assert_eq!((r.findings(), r.losses()), (r.lost(1), vec![]));
    r.h.sink.mem.set(&r.key(1), &bytes);
    r.now += 30 * DAY;
    r.pass();
    assert!(r.verified(1));
    assert!(r.snapshot().quarantined().is_empty());
}

/// Q-600: the copy that answers after its positions were recorded lost is not taken back here.
#[test]
fn an_object_that_answers_after_its_loss_was_recorded_gets_no_copy_record() {
    let mut r = evicted(every(5 * MIN));
    r.pass();
    assert_eq!(r.losses().len(), 1);
    let back = TestEnvelope::new(KEY)
        .seal(&r.key(1), &r.h.segments[1].1)
        .unwrap();
    r.h.sink.mem.set(&r.key(1), &back);
    r.now += 30 * DAY;
    r.pass();
    assert!(!r.verified(1));
    assert_eq!((r.losses().len(), r.findings().len()), (1, 1));
}

#[test]
fn a_crash_between_the_finding_and_its_lost_range_writes_the_range_once() {
    let mut r = evicted(every(5 * MIN));
    loop {
        match r.step() {
            CheckStep::Judged { .. } => break,
            CheckStep::Retry { after } => r.now += after,
            CheckStep::Failed(e) => panic!("{e}"),
            _ => {}
        }
    }
    assert_eq!(r.losses(), []);
    r.restart();
    assert!(matches!(r.step(), CheckStep::Lost { .. }));
    r.pass();
    r.restart();
    r.now += 30 * DAY;
    r.pass();
    assert_eq!((r.losses().len(), r.findings().len()), (1, 1));
}

/// The segment is released, and its file unlinked, between the read of the manifest and that of the disk.
#[test]
fn a_file_released_while_the_disk_is_asked_is_no_lost_range() {
    let mut r = evicted(every(5 * MIN));
    loop {
        match r.step() {
            CheckStep::Judged { .. } => break,
            CheckStep::Retry { after } => r.now += after,
            CheckStep::Failed(e) => panic!("{e}"),
            _ => {}
        }
    }
    let f = r.file(1).file_ref();
    let released = Residence {
        segments: vec![r.file(1)],
        residence: RELEASED_DEEP,
    };
    let app = r.h.app();
    let asked = std::sync::Once::new();
    let local = |g: FileRef| {
        if g == f {
            asked.call_once(|| {
                lock(&app).append(released.to_body(), T0).unwrap();
            });
        }
        g != f
    };
    let wall = T0 + r.now.as_nanos() as i64;
    let check = r.check.as_mut().unwrap();
    let step = block_on(check.step(&mut r.h.port(), r.now, wall, &local));
    assert!(asked.is_completed(), "{step:?}");
    r.pass();
    assert_eq!((r.findings(), r.losses()), (r.lost(1), vec![]));
}

/// The sink dies at each operation of a pass in turn, and the process goes on or starts again.
#[test]
fn a_pass_cut_at_any_operation_resumes_with_no_second_finding() {
    let whole = {
        let mut r = evicted(every(5 * MIN));
        let before = r.h.ops();
        r.pass();
        r.h.ops() - before
    };
    assert!(whole > 8, "{whole}");
    for op in 0..whole {
        for restarted in [false, true] {
            let mut r = evicted(every(5 * MIN));
            r.h.kill_sink_from(Some(r.h.ops() + op));
            r.until(20 * MIN);
            r.h.heal();
            if restarted {
                r.restart();
            }
            r.now += 5 * MIN;
            r.pass();
            assert_eq!(r.findings(), r.lost(1), "cut at {op}");
            assert_eq!(r.losses().len(), 1, "cut at {op}");
        }
    }
}

#[test]
fn a_restart_inside_a_pass_does_not_sample_twice() {
    let mut r = Run::new(3, every(5 * MIN));
    // Absent, so that the pass goes on after the sample.
    r.h.sink.mem.remove(&r.key(2));
    r.until(5 * MIN);
    assert_eq!(r.downloads(), [r.key(0)]);
    r.restart();
    r.pass();
    assert_eq!(r.downloads(), [r.key(0)]);
    r.upload();
    r.restart();
    assert!(matches!(r.step(), CheckStep::Idle { next: Some(_) }));
    r.now += 30 * DAY;
    r.pass();
    assert_eq!(r.downloads(), [r.key(0), r.key(1)], "the next in turn");
}

#[test]
fn a_missing_or_torn_state_file_starts_a_new_pass() {
    let mut r = Run::new(2, every(5 * MIN));
    r.pass();
    let path = r.h.dir.join("BUCKET-CHECK");
    let whole = r.h.fs.read(&path).unwrap();
    assert_eq!(whole.len(), 44);
    for cut in [None, Some(0), Some(20), Some(43)] {
        r.h.fs.remove_file(&path).unwrap();
        if let Some(n) = cut {
            let f = r.h.fs.open(&path, OpenMode::CreateNew).unwrap();
            f.write_at(&whole[..n], 0).unwrap();
            f.sync_all().unwrap();
        }
        r.restart();
        assert!(matches!(r.step(), CheckStep::Listed), "{cut:?}");
        r.pass();
    }
}

/// The clock set back a year: the next pass is not held off for a year, and it ends.
#[test]
fn a_clock_set_back_starts_a_pass_that_ends() {
    let mut r = Run::new(1, every(5 * MIN));
    r.now = 400 * DAY;
    r.pass();
    r.restart();
    r.now = 35 * DAY;
    assert!(matches!(r.step(), CheckStep::Listed));
    r.pass();
    assert!(matches!(r.step(), CheckStep::Idle { next: Some(_) }));
}

/// The state file is one of three writes a pass makes; the process stops at each device operation of them in turn.
#[test]
fn a_crash_at_any_write_of_the_state_leaves_a_pass_that_ends() {
    for n in 0..20 {
        let mut r = Run::new(2, every(5 * MIN));
        r.h.fs.crash_after(n);
        for _ in 0..12 {
            let _ = r.step();
        }
        r.check = None;
        r.h.fs.restart();
        r.h.fs.power_loss();
        r.h.reopen();
        r.restart();
        r.pass();
        assert!(matches!(r.step(), CheckStep::Idle { next: Some(_) }));
        assert_eq!(r.findings(), [], "stopped at {n}");
    }
}

/// A store whose next object to sample does not verify, stepped to its third download: the verdict is owed.
fn third_bad_download() -> Run {
    let mut r = Run::new(3, every(5 * MIN));
    r.h.sink.mem.fault(&r.key(0), Some(SinkFault::Corrupt));
    while r.downloads().len() < 3 {
        match r.step() {
            CheckStep::Retry { after } => r.now += after,
            CheckStep::Failed(e) => panic!("{e}"),
            _ => {}
        }
    }
    assert_eq!(r.findings(), []);
    r
}

#[test]
fn a_stop_at_any_step_after_the_third_bad_download_loses_no_verdict() {
    for steps in 0..4 {
        let mut r = third_bad_download();
        let deep = vec![(r.file(0).file_ref(), Reason::DamagedInDeep)];
        for _ in 0..steps {
            r.step();
        }
        r.restart();
        r.pass();
        assert_eq!(r.findings(), deep, "stopped after {steps} steps");
        assert!(!r.verified(0));
    }
}

#[test]
fn a_stop_right_after_a_sample_is_judged_does_not_sample_another_file() {
    let mut r = third_bad_download();
    while !matches!(r.step(), CheckStep::Judged { .. }) {}
    r.restart();
    r.pass();
    assert_eq!(r.downloads().len(), 3);
}

#[test]
fn a_crash_at_any_write_after_the_third_bad_download_loses_no_verdict() {
    for n in 0..12 {
        let mut r = third_bad_download();
        let deep = vec![(r.file(0).file_ref(), Reason::DamagedInDeep)];
        r.h.fs.crash_after(n);
        for _ in 0..4 {
            let _ = r.step();
        }
        r.check = None;
        r.h.fs.restart();
        r.h.fs.power_loss();
        r.h.reopen();
        r.restart();
        r.pass();
        assert_eq!(r.findings(), deep, "stopped at {n}");
    }
}

#[test]
fn a_judged_sample_is_the_one_sample_of_its_pass_and_the_next_pass_takes_the_next_file() {
    let mut r = third_bad_download();
    r.pass();
    assert_eq!(r.downloads(), [r.key(0), r.key(0), r.key(0)]);
    r.restart();
    r.pass();
    assert_eq!(r.downloads().len(), 3);
    r.now += 30 * DAY;
    r.pass();
    assert_eq!(r.downloads()[3..], [r.key(1)]);
}

/// As a system clock past 2262 reads.
#[test]
fn a_wall_clock_at_its_top_starts_one_pass_and_not_one_after_another() {
    for wall in [i64::MAX, i64::MAX - 1] {
        let mut r = Run::new(2, every(5 * MIN));
        for _ in 0..50 {
            while !matches!(r.step_at(wall), CheckStep::Idle { .. }) {}
            r.now += Duration::from_secs(5);
        }
        assert_eq!(r.downloads().len(), 1, "{wall}");
        // Set right, the clock lies behind the pass's start.
        r.pass();
        assert_eq!(r.downloads().len(), 2, "{wall}");
    }
}

/// A port that holds uploads back.
struct Holding(Port);

impl ManifestPort for Holding {
    fn append(&mut self, body: Body) -> Result<u64, PortError> {
        self.0.append(body)
    }
    fn settle(&mut self, epoch: u64) -> Result<Settled, PortError> {
        self.0.settle(epoch)
    }
    fn holds(&self) -> bool {
        true
    }
    fn snapshot(&self) -> Arc<Catalogue> {
        self.0.snapshot()
    }
    fn records_after(&self, after: u64) -> Result<Vec<Record>, PortError> {
        self.0.records_after(after)
    }
}

/// A damaged file no copy record names, whose object is there: found and recorded with no pass, in two steps.
#[test]
fn a_file_is_asked_for_with_no_pass_and_not_while_the_port_holds() {
    let mut r = Run::new(2, every(5 * MIN));
    let d = r.h.seal(20);
    let key = r.key(2);
    let sealed = TestEnvelope::new(KEY).seal(&key, &r.h.segments[2].1);
    r.h.sink.mem.set(&key, &sealed.unwrap());
    let q = Quarantine {
        file: d.clone(),
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    r.h.port().append(q.to_body()).unwrap();
    let mut check = r.check.take().unwrap();
    let before = lock(&r.sink.calls).len();
    let held = block_on(check.ask(&mut Holding(r.h.port()), MIN));
    assert!(held.did.is_none() && held.next.is_none(), "{held:?}");
    assert_eq!(lock(&r.sink.calls).len(), before);

    let first = block_on(check.ask(&mut r.h.port(), MIN));
    assert!(matches!(first.did, Some(CheckStep::LookedUp)), "{first:?}");
    assert_eq!(
        first.next,
        Some(Duration::ZERO),
        "its record is to be written"
    );
    let asked = r.stats(&key).len();
    let second = block_on(check.ask(&mut r.h.port(), MIN));
    assert!(matches!(second.did, Some(CheckStep::Found { file }) if file == d.file_ref()));
    assert!(r.verified(2));
    let done = block_on(check.ask(&mut r.h.port(), 2 * MIN));
    assert!(done.did.is_none() && done.next.is_none(), "{done:?}");
    assert_eq!(r.stats(&key).len(), asked, "answered once");
}

#[test]
fn an_ask_says_when_the_file_is_due_again() {
    let mut r = Run::new(1, every(5 * MIN));
    let d = r.h.seal(20);
    let q = Quarantine {
        file: d.clone(),
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    r.h.port().append(q.to_body()).unwrap();
    let mut check = r.check.take().unwrap();
    let mut ask = |now| block_on(check.ask(&mut r.h.port(), now));
    assert_eq!(ask(MIN).next, Some(5 * MIN));
    let early = ask(3 * MIN);
    assert!(early.did.is_none());
    assert_eq!(early.next, Some(3 * MIN));
    ask(6 * MIN);
    let last = ask(11 * MIN);
    assert!(matches!(last.did, Some(CheckStep::NoCopy { file }) if file == d.file_ref()));
    assert_eq!(last.next, None, "answered");
    assert_eq!(check.no_copies().collect::<Vec<_>>(), [d.file_ref()]);
}

#[test]
fn an_ask_names_the_file_the_bucket_answered_about() {
    #[derive(Debug)]
    enum Bucket {
        Absent,
        Whole,
        Damaged,
        OtherKey,
        Down,
        GetFails,
    }
    use Bucket::*;
    for (bucket, answers) in [
        (Absent, true),
        (Whole, true),
        (Damaged, true),
        (OtherKey, false),
        (Down, false),
        (GetFails, false),
    ] {
        let mut r = Run::new(1, every(5 * MIN));
        let d = r.h.seal(20);
        let key = r.key(1);
        let sealed_with = if matches!(bucket, OtherKey) {
            [KEY[0] ^ 1; 32]
        } else {
            KEY
        };
        if !matches!(bucket, Absent) {
            let sealed = TestEnvelope::new(sealed_with).seal(&key, &r.h.segments[1].1);
            r.h.sink.mem.set(&key, &sealed.unwrap());
        }
        match bucket {
            Damaged => r.h.sink.mem.fault(&key, Some(SinkFault::Corrupt)),
            Down => r.h.kill_sink_from(Some(0)),
            GetFails => {
                let ops = lock(&r.h.sink.faults).ops;
                r.h.kill_sink_from(Some(ops + 2));
            }
            _ => {}
        }
        let q = Quarantine {
            file: d.clone(),
            reason: Reason::DamagedOnHot,
            copy_tried: CopyTried::None,
        };
        r.h.port().append(q.to_body()).unwrap();
        let mut check = r.check.take().unwrap();
        let step = block_on(check.ask(&mut r.h.port(), MIN));
        assert_eq!(
            step.answered,
            answers.then(|| d.file_ref()),
            "{bucket:?}: {step:?}"
        );
        let gets = lock(&r.sink.calls)
            .iter()
            .filter(|c| c.1 == Call::Get && c.2 == key)
            .count();
        assert_eq!(
            gets,
            usize::from(!matches!(bucket, Absent | Down)),
            "{bucket:?}"
        );
    }
}
