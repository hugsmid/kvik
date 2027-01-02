//! Settle ends when a target segment cannot be listed, and a set-aside duplicate is no target (Q-4201, Q-4281, Q-4282).

use std::collections::BTreeSet;
use std::sync::mpsc;

use kvik_log::fs::{Fs, OpenMode};

use super::*;

/// Far past what a settle takes on a loaded machine; its ends are set by other threads, not by a count of steps.
const SETTLES_WITHIN: Duration = Duration::from_secs(120);

/// Another thread holds the slot when the settle begins.
#[test]
fn settle_fails_naming_a_target_segment_that_can_never_be_listed() {
    let r = listed_store("settle-unlistable");
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    job.settle_begin();
    let mut target = job.sealed_now().unwrap();
    target.push((1, 999));
    let held = drive_slot(&slot);
    let began = job.settle_step(&mut Target::new(target.clone()));
    assert_eq!(began, SettleStep::Idle);
    let out = std::thread::scope(|s| {
        s.spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(held);
        });
        settled(&mut job, &target)
    });
    assert_eq!(
        out,
        SettleStep::Failed("sealed segment 1/999 cannot be listed in this process".into())
    );
    w.shutdown().unwrap();
}

#[test]
fn a_set_aside_duplicate_segment_neither_blocks_listing_nor_holds_a_settle() {
    let r = listed_store("settle-duplicate");
    let segs = r.segments();
    let (first, bytes) = segs.iter().next().unwrap();
    let n = SegmentName::parse(first).unwrap();
    let copy = SegmentName {
        file_id: 1_000,
        ..n
    };
    let f =
        r.fs.open(
            &r.dir.join(LOG_DIR).join(copy.to_string()),
            OpenMode::CreateNew,
        )
        .unwrap();
    f.write_at(bytes, 0).unwrap();
    f.sync_data().unwrap();
    let w = r.open(Job::Slow);
    let id = define(&w);
    emit(&w, id, 100);
    r.seal(&w, id, 101);
    let (tx, rx) = mpsc::channel();
    let w2 = w.clone();
    std::thread::spawn(move || tx.send(w2.settle_job()).unwrap());
    let out = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("settle returns");
    assert!(out.is_ok(), "{out:?}");
    assert!(r.caught_up(&w.store_id));
    let store = w.store_id;
    w.shutdown().unwrap();
    r.check(&store);
}

#[test]
fn settle_beside_a_sealing_writer_never_reports_a_segment_on_its_way_as_unlistable() {
    let r = rig("settle-race");
    let w = r.open(Job::Slow);
    let id = define(&w);
    emit(&w, id, 0);
    let w2 = w.clone();
    let t = std::thread::spawn(move || {
        for t in 1..=3000 {
            std::thread::sleep(Duration::from_millis(2));
            emit(&w2, id, t);
        }
    });
    let mut fails = Vec::new();
    let mut calls = 0u32;
    while !t.is_finished() {
        calls += 1;
        if let Err(e) = w.settle_job() {
            fails.push(format!("{e:?}"));
        }
    }
    t.join().unwrap();
    assert!(
        fails.is_empty(),
        "{} of {calls}: {:?}",
        fails.len(),
        fails.first()
    );
    w.shutdown().unwrap();
}

#[test]
fn settle_fails_naming_a_sealed_segment_the_store_found_damaged_at_open() {
    let r = listed_store("settle-damaged");
    let segs = r.segments();
    let n = SegmentName::parse(segs.keys().next().unwrap()).unwrap();
    let bad = SegmentName {
        file_id: 1_000,
        ..n
    };
    let f =
        r.fs.open(
            &r.dir.join(LOG_DIR).join(bad.to_string()),
            OpenMode::CreateNew,
        )
        .unwrap();
    f.write_at(&[0u8; 4096], 0).unwrap();
    f.sync_data().unwrap();
    let w = r.open(Job::Slow);
    let (tx, rx) = mpsc::channel();
    let w2 = w.clone();
    std::thread::spawn(move || tx.send(w2.settle_job()).unwrap());
    let out = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("settle returns");
    let e = format!("{:?}", out.unwrap_err());
    assert!(e.contains("segment 1000"), "{e}");
    w.shutdown().unwrap();
}

#[test]
fn settle_fails_with_the_error_when_the_log_cannot_be_read_while_a_description_waits() {
    let r = rig("settle-unreadable");
    let w = r.open(Job::Slow);
    let id = define(&w);
    emit(&w, id, 0);
    r.seal(&w, id, 1);
    r.until("listed", || r.listed(&w.store_id) == r.segments().len());
    let segs = r.segments();
    let (first, bytes) = segs.iter().next().unwrap();
    let n = SegmentName::parse(first).unwrap();
    let misnamed = SegmentName {
        file_id: 1_000,
        ..n
    };
    let mut changed = bytes.clone();
    let last = changed.len() - 1;
    changed[last] ^= 0xff;
    let f =
        r.fs.open(
            &r.dir.join(LOG_DIR).join(misnamed.to_string()),
            OpenMode::CreateNew,
        )
        .unwrap();
    f.write_at(&changed, 0).unwrap();
    f.sync_data().unwrap();
    r.seal(&w, id, 2);
    let (tx, rx) = mpsc::channel();
    let w2 = w.clone();
    std::thread::spawn(move || tx.send(w2.settle_job()).unwrap());
    let out = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("settle returns");
    let e = format!("{:?}", out.unwrap_err());
    assert!(e.contains("1 in the header, 1000 in the name"), "{e}");
    w.shutdown().unwrap();
}

#[test]
fn a_settle_checks_its_target_only_when_the_manifest_epoch_moves() {
    let r = listed_store("settle-checks");
    let w = r.open(Job::ListOnly);
    let (mut job, slot) = by_hand(&r, &w, system());
    job.settle_begin();
    let mut target = Target::new(job.sealed_now().unwrap());
    let mut epochs = BTreeSet::new();
    let mut steps = 0u64;
    let end = Instant::now() + SETTLES_WITHIN;
    loop {
        epochs.insert(slot.last_epoch());
        steps += 1;
        assert!(Instant::now() < end, "the settle does not end");
        match job.settle_step(&mut target) {
            SettleStep::Reached => break,
            SettleStep::More => {}
            SettleStep::Idle => std::thread::sleep(Duration::from_millis(1)),
            SettleStep::Failed(e) => panic!("{e}"),
        }
    }
    let epochs = epochs.len() as u64;
    assert_eq!(target.checks, epochs, "in {steps} steps");
    assert!(steps > epochs, "no step at an epoch checked before");
    w.shutdown().unwrap();
}

#[test]
fn two_settles_with_different_targets_each_reach_their_own() {
    let r = listed_store("settle-two");
    let w = r.open(Job::ListOnly);
    let (mut job, _slot) = by_hand(&r, &w, system());
    job.settle_begin();
    let sealed = job.sealed_now().unwrap();
    let mut never = sealed.clone();
    never.push((1, 999));
    let (mut own, mut never) = (Target::new(sealed), Target::new(never));
    let end = Instant::now() + SETTLES_WITHIN;
    loop {
        assert!(
            Instant::now() < end,
            "the settle of the listed segments never ended"
        );
        assert_ne!(job.settle_step(&mut never), SettleStep::Reached);
        match job.settle_step(&mut own) {
            SettleStep::Reached => break,
            SettleStep::Idle => std::thread::sleep(Duration::from_millis(1)),
            _ => {}
        }
    }
    assert_ne!(job.settle_step(&mut never), SettleStep::Reached);
    w.shutdown().unwrap();
}
