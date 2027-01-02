//! The examination of a damaged listed segment through the store's manifest slot (repair design A1.3), a crash at
//! each write of its `0x26`, and what the release does with a quarantined segment covered by a compacted run.

use kvik_files::desc::FileDescription;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason as QReason};

use super::*;
use crate::durable::loss::Latch;
use crate::durable::repair::segment::{
    Examine, OWN_EXAMINATION, Parts as ExamineParts, SlotSegments,
};
use crate::durable::scrub::{Handle as CheckHandle, Item, Key, SlotSource};

mod loss;
mod matrix;
mod rebuild;
mod rebuild_crash;
mod rebuild_directory;
mod withdrawn;

fn first_listed(r: &Rig, store_id: &[u8; 16]) -> FileDescription {
    r.catalogue(store_id)
        .live()
        .filter(|e| e.description.kind == kind::LOG_SEGMENT)
        .map(|e| e.description.clone())
        .min_by_key(|d| d.file_id)
        .unwrap()
}

fn segment_path(r: &Rig, d: &FileDescription) -> PathBuf {
    crate::durable::release_executor::segment_path(&r.dir, d.generation, d.file_id)
}

/// Zero-fills bytes in the middle of the segment, inside a batch.
fn damage(r: &Rig, d: &FileDescription) {
    let p = segment_path(r, d);
    let len = r.fs.read(&p).unwrap().len();
    r.fs.poke(&p, len / 2, &[0; 64]);
}

/// The `0x26` records naming `d`, in the manifest file.
fn quarantines(r: &Rig, store_id: &[u8; 16], d: &FileDescription) -> Vec<Quarantine> {
    let bytes = r.fs.read(&r.dir.join(MANIFEST)).unwrap_or_default();
    read_image(&bytes, store_id)
        .unwrap()
        .records
        .iter()
        .filter_map(|p| Quarantine::from_body(&p.record.body))
        .map(Result::unwrap)
        .filter(|q| q.file.file_ref() == d.file_ref())
        .collect()
}

/// An examination of `d`, held in the check's set, over the writer's slot.
fn examine(r: &Rig, w: &Writer, d: &FileDescription) -> Examine {
    examine_with(r, w, d, Arc::new(Latch::default()))
}

fn examine_with(r: &Rig, w: &Writer, d: &FileDescription, latch: Arc<Latch>) -> Examine {
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let source = SlotSource::default();
    let _ = source.0.set(slot);
    let check = Arc::new(CheckHandle::default());
    check.hold_damaged(Item {
        key: Key {
            kind: kind::LOG_SEGMENT,
            generation: d.generation,
            file_id: d.file_id,
        },
        hash: d.hash,
    });
    Examine::new(ExamineParts {
        fs: Arc::new(r.fs.clone()),
        dir: r.dir.clone(),
        store_id: w.store_id,
        clock: Arc::new(r.clock.clone()),
        segments: Box::new(SlotSegments {
            slot: source,
            attached: Default::default(),
            latch: latch.clone(),
            by: Default::default(),
            driver: w.driver.clone(),
        }),
        latch,
        check: Some(check),
        rebuild: None,
    })
}

/// While it lives, a store opened on this thread leaves its segments to the examination a test steps. The store's own
/// restates a segment it rebuilds; a hand-stepped one that read the segment before has nothing left to decide.
struct ByHand;

impl ByHand {
    fn new() -> Self {
        OWN_EXAMINATION.set(false);
        Self
    }
}

impl Drop for ByHand {
    fn drop(&mut self) {
        OWN_EXAMINATION.set(true);
    }
}

/// Steps the examination, or finds it idle; a slot the writer drives rests it a turn.
fn idle(e: &mut Examine) -> bool {
    if e.next() == Next::Idle {
        // A driven slot rests one turn only, so what is left to record shows at the second look.
        return e.next() == Next::Idle;
    }
    e.step();
    false
}

/// Steps until the examination has decided `file_id` and is idle. Where the segment can be rebuilt, the store is to be
/// opened under [`ByHand`].
fn settle(e: &mut Examine, file_id: u64) {
    let deadline = Instant::now() + Duration::from_secs(120);
    while !(idle(e) && e.examined(file_id).is_some()) {
        assert!(
            Instant::now() < deadline,
            "segment {file_id} is undecided {}",
            e.state()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The store's own examination rebuilds the segment between the read of another and its record.
#[test]
fn an_examination_whose_segment_was_restated_after_its_read_records_nothing_and_ends() {
    let r = listed_store("examine-restated");
    let gate = Arc::new(crate::durable::scan::Gate::default());
    lock(&crate::durable::scan::SCAN_GATES).insert(r.dir.clone(), gate.clone());
    let w = r.open(Job::ListOnly);
    let id = w.store_id;
    let d = first_listed(&r, &id);
    damage(&r, &d);
    let mut e = examine(&r, &w, &d);
    r.until("the read has begun", || {
        if !e.reading() && e.next() != Next::Idle {
            e.step();
        }
        e.reading()
    });
    gate.open();
    r.until("rebuilt", || rebuild::restated(&r, &id) == 1);
    for _ in 0..2 {
        r.until("idle", || idle(&mut e));
        assert_eq!(e.examined(d.file_id), None, "{}", e.state());
        r.clock.advance(kvik_log::writer::DESCRIBE_RETRY_MAX);
    }
    assert_eq!(quarantines(&r, &id, &d).len(), 1);
    assert_eq!(loss::losses(&r, &id, &d).len(), 1);
    assert_eq!(rebuild::restated(&r, &id), 1);
    w.shutdown().unwrap();
}

#[test]
fn a_damaged_listed_segment_is_quarantined_once_through_the_manifest() {
    let _by_hand = ByHand::new();
    let r = listed_store("examine-quarantine");
    let w = r.open(Job::ListOnly);
    let d = first_listed(&r, &w.store_id);
    damage(&r, &d);
    let mut e = examine(&r, &w, &d);
    settle(&mut e, d.file_id);
    assert_eq!(e.examined(d.file_id).map(|x| x.row()), Some(3));
    let q = quarantines(&r, &w.store_id, &d);
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].reason, QReason::DamagedOnHot);
    assert_eq!(q[0].copy_tried, CopyTried::None);
    assert_eq!(q[0].file, d, "built from the catalogue's entry");
    let mut again = examine(&r, &w, &d);
    settle(&mut again, d.file_id);
    assert_eq!(quarantines(&r, &w.store_id, &d).len(), 1, "named once");
    w.shutdown().unwrap();
}

/// The operations a whole quarantine takes on a twin of the store, so the sweep reaches past the last.
fn ops_of_a_quarantine(r: &Rig, w: &Writer, d: &FileDescription) -> usize {
    let mut e = examine(r, w, d);
    r.fs.clear_ops();
    settle(&mut e, d.file_id);
    r.fs.ops().len()
}

#[test]
fn a_crash_at_each_write_of_the_quarantine_leaves_one_record_or_none_and_the_next_run_one() {
    let _by_hand = ByHand::new();
    let twin = listed_store("examine-crash-twin");
    let w = twin.open(Job::ListOnly);
    let d = first_listed(&twin, &w.store_id);
    await_segment_ahead(&twin);
    damage(&twin, &d);
    let ops = ops_of_a_quarantine(&twin, &w, &d);
    w.shutdown().unwrap();
    assert!(ops > 0);
    let mut recorded = 0;
    let mut whole = false;
    let mut last_done = Vec::new();
    // The writer's own threads share the op counter, so the twin's count is a floor: sweep until a run ends uncrashed.
    for n in 0..=4 * ops + 64 {
        let r = listed_store(&format!("examine-crash-{n}"));
        let w = r.open(Job::ListOnly);
        let d = first_listed(&r, &w.store_id);
        await_segment_ahead(&r);
        damage(&r, &d);
        let mut e = examine(&r, &w, &d);
        r.fs.crash_after(n);
        let until = Instant::now() + Duration::from_secs(30);
        while Instant::now() < until {
            if e.next() != Next::Idle {
                e.step();
            } else if r.fs.crashed() || e.examined(d.file_id).is_some() && e.next() == Next::Idle {
                break;
            } else {
                // The writer drives the slot.
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let crashed = r.fs.crashed();
        last_done.extend(crashed_after(&r.fs));
        drop(e);
        let _ = w.shutdown();
        drop(w);
        r.fs.power_loss();
        let w = r.open_rebooted(Job::ListOnly);
        let before = quarantines(&r, &w.store_id, &d).len();
        assert!(before <= 1, "n = {n}: {before} records");
        recorded += before;
        let mut e = examine(&r, &w, &d);
        settle(&mut e, d.file_id);
        assert_eq!(
            quarantines(&r, &w.store_id, &d).len(),
            1,
            "n = {n}, crashed {crashed}: the next run names it once"
        );
        w.shutdown().unwrap();
        if !crashed {
            whole = true;
            break;
        }
    }
    assert!(whole, "the sweep reaches a run that ends uncrashed");
    assert!(recorded > 0, "the last crash point comes after the sync");
    assert!(
        last_done.contains(&(FaultOp::Write, MANIFEST.into())),
        "no crash between the record's write and its sync: {last_done:?}"
    );
}

/// Compacts the listed store, then, when `quarantine`, damages its oldest segment and quarantines it; then steps
/// thirty days of release. Whether the oldest segment is still a file, and whether a record releases it.
fn oldest_after_release(name: &str, quarantine: bool) -> (bool, bool) {
    let r = listed_store(name);
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    let w = r.open(Job::On);
    super::super::super::super::LOG_ON_ENV_CLOCK.set(false);
    let id = w.store_id;
    r.until("caught up", || {
        r.clock.advance(Duration::from_secs(60));
        r.caught_up(&id)
    });
    let d = first_listed(&r, &id);
    if quarantine {
        damage(&r, &d);
        let mut e = examine(&r, &w, &d);
        settle(&mut e, d.file_id);
        assert_eq!(quarantines(&r, &id, &d).len(), 1);
    }
    for _ in 0..30 {
        r.clock.advance(Duration::from_secs(86_400));
        w.settle_job().unwrap();
    }
    let outcome = || {
        let file = r.fs.read(&segment_path(&r, &d)).is_some();
        let released = r.catalogue(&id).released().contains_key(&d.file_ref());
        (file, released)
    };
    // Waits on the release itself; a loaded runner starves the job thread well past any fixed wall-clock window.
    let deadline = Instant::now() + Duration::from_secs(180);
    while Instant::now() < deadline && outcome() != (false, true) {
        r.clock.advance(Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(2));
    }
    let (file, released) = outcome();
    if (file, released) != (false, true) {
        let report = lock(w.job.as_ref().unwrap()).clone();
        eprintln!("{name}: at {:?}, {report:?}", r.clock.wall());
    }
    w.shutdown().unwrap();
    (file, released)
}

/// A1.3 step 2 (no backup, Q-10259): a quarantined segment that a compacted run covers leaves by the ordinary
/// release, as the same segment whole does. With a backup it is held (A-10, A-12, Q-11571).
#[test]
fn a_quarantined_segment_covered_by_a_compacted_run_leaves_by_the_release_with_no_backup() {
    assert_eq!(
        oldest_after_release("examine-release-control", false),
        (false, true),
        "released when whole"
    );
    assert_eq!(
        oldest_after_release("examine-release", true),
        (false, true),
        "released when quarantined"
    );
}

/// Appends a `0x27` placing `d` on `tier`, then asks the slot for a `0x26` naming it.
fn quarantine_after_placing(
    name: &str,
    tier: kvik_files::catalogue::Tier,
) -> (Rig, Arc<Writer>, FileDescription, Option<u64>) {
    use kvik_files::tier::{CopyVerified, DeepCopy};
    let r = listed_store(name);
    let w = r.open(Job::ListOnly);
    let d = first_listed(&r, &w.store_id);
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let mut drive = slot.wait().unwrap();
    let cv = CopyVerified {
        file: d.clone(),
        tier,
        copy: DeepCopy {
            restatement: 0,
            size: r.fs.read(&segment_path(&r, &d)).unwrap().len() as u64,
            sha256: if tier == kvik_files::catalogue::Tier::Cold {
                d.hash
            } else {
                [7; 32]
            },
        },
    };
    drive.append(cv.to_body(), 11).unwrap();
    if tier == kvik_files::catalogue::Tier::Cold {
        let moved = kvik_files::residence::Residence {
            segments: vec![d.clone()],
            residence: kvik_files::residence::RESIDES_COLD,
        };
        drive.append(moved.to_body(), 11).unwrap();
    }
    let epoch = drive.quarantine_segment(d.file_id, d.hash, 12).unwrap();
    drop(drive);
    (r, w, d, epoch)
}

#[test]
fn a_segment_with_a_recorded_deep_copy_is_quarantined_with_copy_tried_3() {
    let (r, w, d, epoch) =
        quarantine_after_placing("examine-deep", kvik_files::catalogue::Tier::Deep);
    assert!(epoch.is_some());
    let q = quarantines(&r, &w.store_id, &d);
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].copy_tried, CopyTried::Deep);
    w.shutdown().unwrap();
}

#[test]
fn a_segment_residing_on_cold_gets_no_reason_1_record() {
    let (r, w, d, epoch) =
        quarantine_after_placing("examine-cold", kvik_files::catalogue::Tier::Cold);
    assert_eq!(epoch, None);
    assert!(quarantines(&r, &w.store_id, &d).is_empty());
    w.shutdown().unwrap();
}

#[test]
fn the_examinations_copy_answer_follows_the_attach_state() {
    use crate::durable::repair::segment::Segments;
    use crate::durable::repair::segment::loss::{LossOutcome, LostSpan, SegmentLoss};
    let r = listed_store("examine-attached");
    let w = r.open(Job::ListOnly);
    let d = first_listed(&r, &w.store_id);
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let source = SlotSource::default();
    let _ = source.0.set(slot);
    let mut s = SlotSegments {
        slot: source,
        attached: Default::default(),
        latch: Default::default(),
        by: Default::default(),
        driver: w.driver.clone(),
    };
    let first = d.range.unwrap().0.1;
    let spans = [LostSpan {
        first,
        last: first,
        start: 64,
        end: 128,
        cause: kvik_log::manifest::LossCause::Corruption,
        time_before: None,
        time_after: None,
    }];
    let loss = SegmentLoss {
        file_id: d.file_id,
        generation: d.generation,
        range: d.range,
        hash: d.hash,
        spans: &spans,
        series: None,
    };
    let attached = s.attached.clone();
    let attach = |on| {
        attached
            .attached
            .store(on, std::sync::atomic::Ordering::SeqCst)
    };
    // The writer may drive the slot meanwhile.
    let mut ask = |copy| {
        let mut got = None;
        r.until("the slot is free", || {
            got = s.record_loss(&loss, copy, 12);
            got.is_some()
        });
        got.unwrap().unwrap()
    };
    attach(true);
    assert_eq!(ask(true), LossOutcome::MayCome);
    attach(false);
    assert_eq!(ask(true), LossOutcome::Recorded(1), "no backup");
    assert_eq!(ask(true), LossOutcome::Nothing);
    w.shutdown().unwrap();
}
