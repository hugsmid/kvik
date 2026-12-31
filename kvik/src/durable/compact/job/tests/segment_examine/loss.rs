//! The recorded loss of a damaged listed segment through the store: beside compacted runs, over a restatement, at each
//! crash point, and in health and queries across it (I-16).

use kvik_files::corruption::Corruption;
use kvik_files::record::{Acknowledgement, Body, OUTCOME_REBUILT_IN_PLACE, Restated};
use kvik_log::batch::SegmentIdentity;
use kvik_log::manifest::LostRange;
use kvik_log::scan::{ScanLimit, scan};

use super::*;
use crate::durable::repair::copy::{CopyAnswer, CopyOracle};
use crate::durable::repair::segment::loss::{LossOutcome, LostSpan, SegmentLoss, spans};

/// Every `0x23` naming `d`, in the manifest file. A start after a power loss may record others: the positions after the
/// last sealed segment that were not synced yet.
pub(super) fn losses(r: &Rig, store_id: &[u8; 16], d: &FileDescription) -> Vec<LostRange> {
    let bytes = r.fs.read(&r.dir.join(MANIFEST)).unwrap_or_default();
    let of = |b: &Body| match b {
        Body::LostRange(l) if l.file_id == d.file_id => Some(l.clone()),
        _ => None,
    };
    read_image(&bytes, store_id)
        .unwrap()
        .records
        .iter()
        .filter_map(|p| of(&p.record.body))
        .collect()
}

/// The byte span and sequences of each batch of `d` that scans.
pub(super) fn batches(r: &Rig, store_id: [u8; 16], d: &FileDescription) -> Vec<(u64, u64, u64)> {
    let bytes = r.fs.read(&segment_path(r, d)).unwrap();
    scan(&bytes, &id(store_id, d), ScanLimit::End)
        .unwrap()
        .batches
        .iter()
        .map(|b| (b.offset, b.commit.first_sequence, b.commit.last_sequence))
        .collect()
}

pub(super) fn id(store_id: [u8; 16], d: &FileDescription) -> SegmentIdentity {
    SegmentIdentity {
        store_id,
        file_id: d.file_id,
        generation: d.generation,
    }
}

fn lost(r: &Rig, store_id: [u8; 16], d: &FileDescription) -> Vec<LostSpan> {
    let bytes = r.fs.read(&segment_path(r, d)).unwrap();
    let s = scan(&bytes, &id(store_id, d), ScanLimit::End).unwrap();
    spans(&s, bytes.len() as u64, d.range.unwrap())
}

fn loss_of<'a>(d: &FileDescription, spans: &'a [LostSpan]) -> SegmentLoss<'a> {
    SegmentLoss {
        file_id: d.file_id,
        generation: d.generation,
        range: d.range,
        hash: d.hash,
        spans,
        series: None,
    }
}

struct NoCopy;

impl CopyOracle for NoCopy {
    fn answer(&self, _file: FileRef, _now: i64) -> CopyAnswer {
        CopyAnswer::NoCopy
    }
}

pub(super) fn names_damaged(w: &Writer, file_id: u64) -> bool {
    matches!(w.health(), Health::Degraded { reasons }
        if reasons.contains(&Reason::SegmentDamaged { file_id }))
}

/// A listed store whose every segment is compacted, open.
pub(super) fn compacted(name: &str) -> (Rig, Arc<Writer>, FileDescription) {
    let r = listed_store(name);
    let w = r.open(Job::ReleaseOff);
    let id = w.store_id;
    r.until("caught up", || {
        r.clock.advance(Duration::from_secs(60));
        r.caught_up(&id)
    });
    let d = first_listed(&r, &id);
    (r, w, d)
}

#[test]
fn a_damaged_segment_under_a_compacted_run_records_no_loss() {
    let (r, w, d) = compacted("loss-covered");
    damage(&r, &d);
    let mut e = examine(&r, &w, &d);
    for _ in 0..4 {
        settle(&mut e, d.file_id);
        r.clock.advance(kvik_log::writer::DESCRIBE_RETRY_MAX);
    }
    assert_eq!(e.examined(d.file_id).map(|x| x.row()), Some(3));
    assert_eq!(quarantines(&r, &w.store_id, &d).len(), 1);
    assert!(losses(&r, &w.store_id, &d).is_empty(), "no backup");
    assert!(!names_damaged(&w, d.file_id), "it leaves by the release");
    // With a backup whose copy is judged lost, the run still holds the facts.
    let spans = lost(&r, w.store_id, &d);
    assert!(!spans.is_empty());
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let got = slot
        .wait()
        .unwrap()
        .record_segment_loss(
            &loss_of(&d, &spans),
            (Some(&NoCopy), true),
            Default::default(),
            Default::default(),
            11,
        )
        .unwrap();
    assert_eq!(got, LossOutcome::Covered);
    assert!(losses(&r, &w.store_id, &d).is_empty(), "with a backup");
    w.backup
        .gauge
        .attached
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(names_damaged(&w, d.file_id), "the upload is stalled on it");
    w.shutdown().unwrap();
}

#[test]
fn a_segment_under_a_damaged_compacted_file_records_its_loss() {
    for unsupported in [false, true] {
        let (r, w, d) = compacted(&format!("loss-holder-{unsupported}"));
        damage(&r, &d);
        let range = d.range.unwrap();
        let holder = r
            .catalogue(&w.store_id)
            .live()
            .map(|e| e.description.clone())
            .find(|h| {
                h.kind == kind::COMPACTED
                    && h.range.is_some_and(|(a, b)| a <= range.1 && range.0 <= b)
            })
            .unwrap();
        let latch = Arc::new(Latch::default());
        let file = (holder.generation, holder.file_id);
        if unsupported {
            latch.mark_unsupported(file);
        } else {
            latch.mark_damaged(file, "found".into());
        }
        let mut e = examine_with(&r, &w, &d, latch);
        settle(&mut e, d.file_id);
        let got = losses(&r, &w.store_id, &d);
        assert_eq!(got.len(), 1, "unsupported {unsupported}");
        assert_eq!(got[0].file_id, d.file_id);
        if !unsupported {
            assert!(!names_damaged(&w, d.file_id), "the store has no such mark");
            w.latch.mark_damaged(file, "found".into());
            assert!(names_damaged(&w, d.file_id));
        }
        w.shutdown().unwrap();
    }
}

#[test]
fn a_record_built_from_a_description_taken_before_the_restatement_is_not_appended() {
    let _by_hand = ByHand::new();
    let r = listed_store("loss-restated");
    let w = r.open(Job::ListOnly);
    let d = first_listed(&r, &w.store_id);
    damage(&r, &d);
    let spans = lost(&r, w.store_id, &d);
    assert!(!spans.is_empty());
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let mut drive = slot.wait().unwrap();
    let finding = drive.quarantine_segment(d.file_id, d.hash, 11).unwrap();
    let mut new = d.clone();
    new.hash = [7; 32];
    let body = Body::Acknowledgement(Acknowledgement {
        outcome: Some(OUTCOME_REBUILT_IN_PLACE),
        seen: vec![Corruption::File {
            file: d.file_ref(),
            epoch: finding.unwrap(),
        }],
        restated: Some(Restated {
            restatement: 1,
            description: new.clone(),
        }),
        ..Acknowledgement::default()
    });
    drive.append(body, 12).unwrap();
    let mut record = |d: &FileDescription| {
        let (marked, by) = Default::default();
        drive
            .record_segment_loss(&loss_of(d, &spans), (None, false), marked, by, 13)
            .unwrap()
    };
    assert_eq!(record(&d), LossOutcome::Conflict);
    let mut cut = new.clone();
    cut.range.as_mut().unwrap().1.1 -= 1;
    assert_eq!(record(&cut), LossOutcome::Conflict, "the range counts");
    assert!(losses(&r, &w.store_id, &d).is_empty());
    assert_eq!(record(&new), LossOutcome::Recorded(spans.len()));
    drop(drive);
    w.shutdown().unwrap();
}

/// A store with a listed segment of at least three batches, open with the job listing only.
pub(super) fn three_batches(name: &str) -> (Rig, Arc<Writer>, FileDescription) {
    batched(name, |n| n >= 3)
}

/// A listed store with a sealed segment whose number of batches `fits`.
fn batched(name: &str, fits: impl Fn(usize) -> bool) -> (Rig, Arc<Writer>, FileDescription) {
    let r = rig(name);
    let w = r.open(Job::ListOnly);
    let id = define(&w);
    let mut t = 0;
    loop {
        for _ in 0..4 {
            emit(&w, id, t);
            t += 1;
        }
        r.seal(&w, id, t);
        t += 1;
        r.until("all listed", || r.listed(&w.store_id) >= r.segments().len());
        let found = r
            .catalogue(&w.store_id)
            .live()
            .map(|e| e.description.clone())
            .find(|d| fits(batches(&r, w.store_id, d).len()));
        if let Some(d) = found {
            return (r, w, d);
        }
    }
}

/// Zero-fills the first batch's and the third's first bytes.
fn damage_two(r: &Rig, w: &Writer, d: &FileDescription) {
    let b = batches(r, w.store_id, d);
    for i in [0, 2] {
        r.fs.poke(&segment_path(r, d), b[i].0 as usize, &[0; 16]);
    }
    assert_eq!(lost(r, w.store_id, d).len(), 2);
}

#[test]
fn a_crash_at_each_write_of_the_losses_ends_with_one_record_per_region_after_the_next_run() {
    let _by_hand = ByHand::new();
    let mut reached = [false; 2];
    // The writer's own threads share the op counter, so one sweep may step over a point.
    for sweep in 0..20 {
        crash_sweep(sweep, &mut reached);
        if reached == [true; 2] {
            return;
        }
    }
    panic!("a crash after the 0x26 and one between the regions' records: {reached:?}");
}

fn crash_sweep(sweep: usize, [quarantined_only, one_of_two]: &mut [bool; 2]) {
    for n in 0..512 {
        let (r, w, d) = three_batches(&format!("loss-crash-{sweep}-{n}"));
        damage_two(&r, &w, &d);
        let mut e = examine(&r, &w, &d);
        r.fs.crash_after(n);
        for _ in 0..50 {
            if e.next() == Next::Idle {
                break;
            }
            e.step();
        }
        let crashed = r.fs.crashed();
        drop(e);
        let _ = w.shutdown();
        drop(w);
        r.fs.power_loss();
        let id = manifest_store_id(&r);
        match (quarantines(&r, &id, &d).len(), losses(&r, &id, &d).len()) {
            (1, 0) => *quarantined_only = true,
            (1, 1) => *one_of_two = true,
            (0, 0) | (1, 2) => {}
            other => panic!("n = {n}: {other:?}"),
        }
        let w = r.open_rebooted(Job::ListOnly);
        let mut e = examine(&r, &w, &d);
        settle(&mut e, d.file_id);
        let got = losses(&r, &id, &d);
        assert_eq!(got.len(), 2, "n = {n}, crashed {crashed}: {got:#?}");
        assert_ne!(got[0].identity, got[1].identity, "n = {n}");
        let (a, z) = d.range.unwrap();
        let c = r.catalogue(&id);
        let met = c.losses().map(|l| l.extent());
        let met = met.filter(|&(x, y)| x <= z && a <= y).count();
        assert_eq!(met, 2, "n = {n}");
        assert_eq!(quarantines(&r, &id, &d).len(), 1);
        w.shutdown().unwrap();
        if !crashed {
            return;
        }
    }
    panic!("the sweep reaches no run that ends uncrashed");
}

fn manifest_store_id(r: &Rig) -> [u8; 16] {
    let b = r.fs.read(&r.dir.join(MANIFEST)).unwrap();
    kvik_log::header::FileHeader::decode(&b).unwrap().store_id
}

#[test]
fn an_uncovered_damaged_segment_keeps_segment_damaged_across_a_restart() {
    let r = listed_store("loss-health");
    let w = r.open(Job::ListOnly);
    let d = first_listed(&r, &w.store_id);
    assert!(!names_damaged(&w, d.file_id));
    // Nothing survives, so no rebuild clears the finding.
    super::matrix::damage_whole(&r, &w, &d);
    let mut e = examine(&r, &w, &d);
    settle(&mut e, d.file_id);
    assert!(names_damaged(&w, d.file_id), "the check gave it up");
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    assert!(names_damaged(&w, d.file_id), "from the catalogue");
    let Health::Degraded { reasons } = w.health() else {
        panic!("degraded")
    };
    let named = |x: &&Reason| matches!(x, Reason::SegmentDamaged { .. });
    assert_eq!(reasons.iter().filter(named).count(), 1, "once");
    w.shutdown().unwrap();
}

/// The store's own maintenance thread resumes what a run left after its `0x26`.
#[test]
fn the_store_records_the_loss_of_a_segment_an_earlier_run_only_quarantined() {
    let r = listed_store("loss-resumed");
    let by_hand = ByHand::new();
    let w = r.open(Job::ListOnly);
    drop(by_hand);
    let id = w.store_id;
    let d = first_listed(&r, &id);
    damage(&r, &d);
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let q = slot
        .wait()
        .unwrap()
        .quarantine_segment(d.file_id, d.hash, 11);
    assert!(q.unwrap().is_some());
    drop(slot);
    w.shutdown().unwrap();
    let w = r.open(Job::ListOnly);
    r.until("the loss is recorded", || !losses(&r, &id, &d).is_empty());
    let got = losses(&r, &id, &d);
    assert_eq!((got.len(), got[0].file_id), (1, d.file_id));
    assert_eq!(got[0].stamp, stamp(&r, &id), "the stamp in force");
    assert!(got[0].stamp.is_some() && got[0].boot_id != [0; 16]);
    w.shutdown().unwrap();
}

fn stamp(r: &Rig, store_id: &[u8; 16]) -> Option<kvik_log::mark::ResetStamp> {
    let b =
        r.fs.read(&r.dir.join(LOG_DIR).join(kvik_log::store::MARK))
            .unwrap();
    let slot = kvik_log::mark::read_mark(&b, store_id).unwrap();
    slot.map(|(_, s)| s.stamp)
}

/// A `0x23` met by a reader that folded the range before it was lost (Q-1006): the facts it names leave the next cut,
/// and the others stay.
#[test]
fn a_query_across_the_range_serves_the_kept_facts_before_and_after_the_record() {
    let _by_hand = ByHand::new();
    let (r, w, d) = batched("loss-query", |n| n > 3);
    // A batch follows each damaged one, and the start's scan meets both: damage to a segment's last batch is reported
    // up to the mark by that scan, over sound facts (Q-12742).
    w.shutdown().unwrap();
    drop(w);
    let gate = Arc::new(crate::durable::scan::Gate::default());
    crate::durable::scan::SCAN_GATES
        .lock()
        .unwrap()
        .insert(r.dir.clone(), gate.clone());
    let w = r.open(Job::ListOnly);
    let texts = || {
        let v = w.reader().unwrap();
        v.with(|i, _| {
            let all = crate::time::TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX));
            i.facts(SeriesId(1), all, crate::read::View::History)
                .map(|f| f.iter().map(|f| f.position).collect::<Vec<_>>())
        })
        .unwrap()
    };
    let before = texts();
    damage_two(&r, &w, &d);
    gate.open();
    r.until("scanned", || {
        w.scan.lock().unwrap().as_ref().is_none_or(|s| s.done())
    });
    let gone = lost(&r, w.store_id, &d);
    let mut e = examine(&r, &w, &d);
    settle(&mut e, d.file_id);
    assert_eq!(losses(&r, &w.store_id, &d).len(), 2);
    let kept = |p: &crate::Position| {
        !gone
            .iter()
            .any(|s| (s.first..=s.last).contains(&p.sequence))
    };
    let want: Vec<_> = before.iter().copied().filter(kept).collect();
    assert!(want.len() < before.len() && !want.is_empty());
    assert_eq!(texts(), want);
    let reports = w.losses();
    assert_eq!(
        reports.iter().filter(|l| l.recorded).count(),
        2,
        "{reports:#?}"
    );
    w.shutdown().unwrap();
}
