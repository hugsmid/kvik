//! Rebuilds by the store's own maintenance thread (self-repair, outcome 6): from the damage to the release, what the
//! loss reports say afterwards, and what is left alone.

use std::collections::HashMap;

use kvik_files::record::{Body, OUTCOME_REBUILT_IN_PLACE};
use kvik_log::body::IndexRecord;
use kvik_log::directory::catalogue::read_index;
use kvik_log::reseal;
use kvik_log::scan::{ScanLimit, scan};
use sha2::{Digest, Sha256};

use super::loss::{batches, compacted, id as identity, losses, names_damaged, three_batches};
use super::matrix::data_lost;
use super::*;
use crate::ValueType;
use crate::durable::repair::rebuild;

const DAY: Duration = Duration::from_secs(24 * 3_600);

pub(super) fn sha(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

/// Records that `d` is damaged, as an earlier run's examination does.
pub(super) fn found(w: &Writer, d: &FileDescription) {
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let q = slot
        .wait()
        .unwrap()
        .quarantine_segment(d.file_id, d.hash, 11);
    assert!(q.unwrap().is_some());
}

/// The epochs of the records of outcome 6 in the manifest file.
pub(super) fn restatements(r: &Rig, store_id: &[u8; 16]) -> Vec<u64> {
    let bytes = r.fs.read(&r.dir.join(MANIFEST)).unwrap_or_default();
    let of = |b: &Body| matches!(b, Body::Acknowledgement(a) if a.outcome == Some(OUTCOME_REBUILT_IN_PLACE));
    read_image(&bytes, store_id)
        .unwrap()
        .records
        .iter()
        .filter(|p| of(&p.record.body))
        .map(|p| p.record.epoch)
        .collect()
}

pub(super) fn restated(r: &Rig, store_id: &[u8; 16]) -> usize {
    restatements(r, store_id).len()
}

/// An examination of `d` that rebuilds, stepped here through its back-offs beside the store's own.
fn examine_through(r: &Rig, w: &Writer, d: &FileDescription) {
    let mut e = examine(r, w, d);
    e.rebuild_with(rebuild::Parts {
        intervals: Box::new(|_| Some(HashMap::new())),
        job: None,
        report: None,
        reread: Box::new(|_| {}),
    });
    for _ in 0..4 {
        settle(&mut e, d.file_id);
        r.clock.advance(kvik_log::writer::DESCRIBE_RETRY_MAX);
    }
}

/// `d` as the manifest lists it now.
pub(super) fn now(r: &Rig, store_id: &[u8; 16], d: &FileDescription) -> FileDescription {
    let c = r.catalogue(store_id);
    c.file(d.file_ref()).unwrap().description.clone()
}

pub(super) fn bytes(r: &Rig, d: &FileDescription) -> Vec<u8> {
    r.fs.read(&segment_path(r, d)).unwrap()
}

/// The names in `log/` that begin with the segment's own.
pub(super) fn names(r: &Rig, d: &FileDescription) -> Vec<String> {
    let own = segment_path(r, d);
    let own = own.file_name().unwrap().to_str().unwrap();
    let all = r.fs.read_dir(&r.dir.join(LOG_DIR)).unwrap();
    all.into_iter()
        .map(|e| e.name)
        .filter(|n| n.starts_with(own) && n != own)
        .collect()
}

/// Zero-fills the first bytes of the `k`th batch.
pub(super) fn damage_batch(r: &Rig, w: &Writer, d: &FileDescription, k: usize) {
    let b = batches(r, w.store_id, d);
    r.fs.poke(&segment_path(r, d), b[k].0 as usize, &[0; 16]);
}

fn damage_trailer(r: &Rig, d: &FileDescription) {
    let b = bytes(r, d);
    let at = b.len() - 1;
    r.fs.poke(&segment_path(r, d), at, &[b[at] ^ 0xff]);
}

#[test]
fn a_damaged_segment_with_no_backup_is_recorded_rebuilt_compacted_and_released() {
    let (r, w, d) = three_batches("rebuild-end-to-end");
    let id = w.store_id;
    let own = SeriesId(1);
    // The floor keeps one sealed segment: another follows the damaged one. None is left open with a fact, which the
    // clock moved on would seal and list.
    let durable = || w.log().as_ref().unwrap().stats().durable;
    for t in 1_000.. {
        r.seal(&w, own, t);
        r.until("listed", || r.listed(&id) == r.segments().len());
        let end = durable();
        if r.listed_end(&id).get(&end.generation) == Some(&end.sequence) {
            break;
        }
    }
    let old = batches(&r, id, &d);
    damage_batch(&r, &w, &d, 1);
    w.shutdown().unwrap();
    let listed = r.listed(&id);
    super::super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r.open(Job::Release);
    super::super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    r.until("rebuilt", || {
        r.clock.advance(RETRY);
        restated(&r, &id) == 1
    });
    let l = losses(&r, &id, &d);
    assert_eq!(l.len(), 1);
    assert_eq!((l[0].first.1, l[0].last.1), (old[1].1, old[1].2));
    r.until("compacted", || {
        r.clock.advance(Duration::from_secs(60));
        r.caught_up(&id)
    });
    assert!(!names_damaged(&w, d.file_id), "the finding is cleared");
    let mut task = Shared(w.job_task.clone().unwrap());
    let reader = w.reader().unwrap();
    r.clock.advance(2 * DAY);
    // The wait for the range to be sent again has passed: the loss closes and holds the release no longer.
    w.tick();
    r.until("released", || {
        for _ in 0..LOOK {
            r.clock.advance(RETRY);
            drive(&mut task);
        }
        reader.refresh().unwrap();
        r.fs.read(&segment_path(&r, &d)).is_none()
    });
    assert_eq!(r.listed(&id), listed, "nothing was listed again");
    w.shutdown().unwrap();
    r.check(&id);
}

#[test]
fn a_report_shows_the_recorded_cause_after_the_range_is_zero_filled() {
    let by_hand = ByHand::new();
    let (r, w, d) = three_batches("rebuild-cause");
    drop(by_hand);
    let id = w.store_id;
    damage_batch(&r, &w, &d, 1);
    // The batch's commit block is still there when the loss is found, and zero once rebuilt.
    let mut e = examine(&r, &w, &d);
    settle(&mut e, d.file_id);
    let before = data_lost(&w);
    assert_eq!(before.len(), 1, "{before:#?}");
    let at = losses(&r, &id, &d)[0].clone();
    assert!(
        bytes(&r, &d)[at.offset as usize..][..at.length as usize]
            .iter()
            .any(|b| *b != 0)
    );
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    r.until("rebuilt", || restated(&r, &id) == 1);
    assert!(
        bytes(&r, &d)[at.offset as usize..][..at.length as usize]
            .iter()
            .all(|b| *b == 0)
    );
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    w.wait_scan();
    let after = data_lost(&w);
    assert_eq!(after.len(), 1, "{after:#?}");
    let shown = |l: &crate::health::LossReport| (l.cause, l.first, l.last, l.file_id, l.recorded);
    assert_eq!(shown(&after[0]), shown(&before[0]));
    assert_eq!(losses(&r, &id, &d), [at], "recorded once");
    w.shutdown().unwrap();
}

fn index(r: &Rig, d: &FileDescription) -> Vec<IndexRecord> {
    read_index(&r.fs, &segment_path(r, d)).unwrap().records
}

#[test]
fn an_interval_series_defined_just_before_the_seal_keeps_its_reach() {
    let r = listed_store("rebuild-interval");
    let w = r.open(Job::ListOnly);
    let id = w.store_id;
    let hour = Duration::from_secs(3_600);
    let length = crate::series::IntervalLength::Fixed {
        d: hour,
        phase: Duration::ZERO,
    };
    let kind = Kind::Interval {
        value: ValueType::F64,
        length,
    };
    let interval = w.define(&SeriesSpec::new("a/b/used", kind, "kWh")).unwrap();
    let t = 5 * hour.as_nanos() as i64;
    let reading = Reading::new(interval, Timestamp(t), Value::F64(1.5));
    wait(w.emit(&[reading], Intent::Normal, true).unwrap());
    r.seal(&w, SeriesId(1), 50);
    r.until("listed", || r.listed(&id) == r.segments().len());
    let holds = |d: &FileDescription| index(&r, d).iter().any(|i| i.series_id == interval.0);
    let c = r.catalogue(&id);
    let d = c
        .live()
        .map(|e| e.description.clone())
        .find(|d| d.kind == kind::LOG_SEGMENT && holds(d))
        .unwrap();
    let want = index(&r, &d);
    let reach = want.iter().find(|i| i.series_id == interval.0).unwrap();
    assert_eq!(reach.max_t, t + hour.as_nanos() as i64);
    found(&w, &d);
    damage_trailer(&r, &d);
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    r.until("rebuilt", || restated(&r, &id) == 1);
    assert_eq!(index(&r, &d), want);
    assert_eq!(now(&r, &id, &d).range, d.range, "every batch is kept");
    w.shutdown().unwrap();
}

/// A running store's seal lists its commits, which a rebuilt file does not: another plan than its own is no damage.
#[test]
fn a_healthy_segment_with_a_series_batches_block_is_never_rebuilt() {
    let r = rig("rebuild-healthy");
    let w = r.open(Job::ListOnly);
    let id = w.store_id;
    let text = |k: i64| SeriesSpec::new(format!("a/b/note-{k}"), Kind::Text, "");
    let series: Vec<_> = (0..4).map(|k| w.define(&text(k)).unwrap()).collect();
    r.seal(&w, series[0], 0);
    // The lists are written when each series is in few of the batches.
    let own = |was: &[u8], d: &FileDescription| {
        let p = reseal::plan(was, &identity(id, d), &HashMap::new());
        p.unwrap().bytes(was)
    };
    // The timer may seal between two of them.
    let mut t = 10;
    let (d, was) = loop {
        for s in &series {
            emit(&w, *s, t);
            t += 1;
        }
        r.seal(&w, series[0], t);
        t += 1;
        r.until("listed", || r.listed(&id) == r.segments().len());
        let found = r
            .catalogue(&id)
            .live()
            .map(|e| e.description.clone())
            .map(|d| (d.clone(), bytes(&r, &d)))
            .find(|(d, was)| own(was, d) != *was);
        if let Some(found) = found {
            break found;
        }
    };
    let s = scan(&was, &identity(id, &d), ScanLimit::End).unwrap();
    assert!(s.seal.is_some());
    found(&w, &d);
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    examine_through(&r, &w, &d);
    assert_eq!(bytes(&r, &d), was);
    assert_eq!(restated(&r, &id), 0);
    assert!(names(&r, &d).is_empty());
    w.shutdown().unwrap();
}

#[test]
fn a_damaged_segment_a_compacted_file_names_is_left_to_the_release() {
    let by_hand = ByHand::new();
    let (r, w, d) = compacted("rebuild-covered");
    drop(by_hand);
    let id = w.store_id;
    damage(&r, &d);
    let was = bytes(&r, &d);
    found(&w, &d);
    w.shutdown().unwrap();
    let w = r.open(Job::ReleaseOff);
    examine_through(&r, &w, &d);
    w.settle_job().unwrap();
    assert_eq!(bytes(&r, &d), was);
    assert_eq!(restated(&r, &id), 0);
    w.shutdown().unwrap();
}
