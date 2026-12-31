//! The executor under recorded file losses and quarantines (`format.md` A.14, Q-7024, Q-7086).

use super::executor::{At, DAY, appender, drive, later, present, releaser, step};
use super::*;
use crate::durable::release_executor::Did;
use kvik_files::appender::Appender;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::release::Held;
use kvik_log::manifest::{LossCause, LostRange};

/// Three sealed segments, the mark past them all; the lowest compacted alone. The writer is shut down.
pub(super) fn one_compacted(name: &str) -> (Rig, Vec<FileDescription>) {
    let (r, w, _) = sealed_store(name, 3);
    let names = sealed_names(&r);
    let descs: Vec<FileDescription> = names.iter().map(|n| describe(&r, w.store_id, n)).collect();
    let top = descs.last().unwrap().range.unwrap().1;
    until("the mark past the sealed segments", || {
        r.clock.advance(Duration::from_millis(100));
        synced(&w) >= top
    });
    {
        let s = slot(&w);
        let mut d = s.wait().unwrap();
        d.append(Body::Sealed(descs.clone()), 10).unwrap();
    }
    w.shutdown().unwrap();
    drop(w);
    let mut a = appender(&r);
    compact(&r, &mut a, &descs[0], 0);
    (r, descs)
}

/// Compacts segment `seg` in a run of its own and publishes the outputs.
pub(super) fn compact(r: &Rig, a: &mut Appender, seg: &FileDescription, n: u64) {
    let outputs = run_over(r, seg, n).unwrap();
    for o in &outputs {
        r.fs.rename(&o.path, &final_path(&r.dir, o.id.generation, o.id.file_id))
            .unwrap();
    }
    r.fs.sync_dir(&r.dir.join("data")).unwrap();
    a.append(record(&outputs), 12).unwrap();
}

/// One compaction run over `seg` alone, its outputs left where the run wrote them.
pub(super) fn run_over(
    r: &Rig,
    seg: &FileDescription,
    n: u64,
) -> Result<Vec<Output>, crate::durable::compact::RunError> {
    let store_id = kvik_log::store::read_descriptor(&r.fs, &r.dir)
        .unwrap()
        .store_id;
    let segs: Vec<_> = candidates(&*r.config.env.fs, &r.dir, &store_id)
        .unwrap()
        .into_iter()
        .filter(|c| c.file_id == seg.file_id)
        .collect();
    let mut segs = segs;
    let c = crate::durable::acks::catalogue(&*r.config.env.fs, &r.dir, &store_id).unwrap();
    for s in &mut segs {
        s.gaps = crate::durable::compact::gap::Gaps::of(&c, s.generation, s.file_id);
    }
    let set_aside = SetAside::new(vec![]);
    let weeks = BTreeSet::new();
    let input = RunInput {
        fs: &*r.config.env.fs,
        dir: &r.dir,
        store_id,
        generation: seg.generation,
        first_file_id: (1 << 40) + (n << 20),
        run_id: None,
        created_at: 11,
        set_aside: &set_aside,
        weeks_merged: &weeks,
        registry: &|_| None,
    };
    let job = run(&input, &segs);
    let reference = crate::durable::compact::reference_takes(&input, &segs).map(|_| ());
    assert_eq!(
        format!("{:?}", job.as_ref().err()),
        format!("{:?}", reference.err()),
        "the reference and the job agree"
    );
    job
}

/// The live compacted files over `seg`.
fn over(a: &Appender, seg: &FileDescription) -> Vec<FileDescription> {
    a.catalogue()
        .live()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .filter(|e| e.description.inputs.contains(&seg.file_ref()))
        .map(|e| e.description.clone())
        .collect()
}

/// Writes a quarantine record and a file-scoped lost-range record for `f`, as the operator call will.
fn record_lost(a: &mut Appender, f: &FileDescription) {
    record_lost_at(a, f, 13);
}

fn record_lost_at(a: &mut Appender, f: &FileDescription, written_at: i64) {
    let q = Quarantine {
        file: f.clone(),
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    a.append(q.to_body(), written_at).unwrap();
    let (first, last) = f.range.unwrap();
    let positions = a
        .catalogue()
        .layout(f.file_ref())
        .unwrap()
        .positions
        .iter()
        .filter(|(g, _)| *g == first.0)
        .map(|(_, n)| *n)
        .sum();
    let l = LostRange {
        identity: first,
        first,
        last,
        file_id: f.file_id,
        offset: 0,
        length: 0,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
        positions: Some(positions),
    };
    a.append(Body::LostRange(l), written_at).unwrap();
}

fn retire(a: &mut Appender, files: Vec<FileDescription>) {
    let body = Body::Publish(Publish {
        retired: files,
        ..Publish::default()
    });
    a.append(body, 14).unwrap();
}

/// Positions of generation `g` the live compacted files hold, from their layouts.
fn live_positions(a: &Appender, g: u32) -> u64 {
    a.catalogue()
        .live()
        .filter_map(|e| a.catalogue().layout(e.description.file_ref()))
        .flat_map(|l| l.positions.iter())
        .filter(|(lg, _)| *lg == g)
        .map(|(_, n)| *n)
        .sum()
}

fn first_answer(did: &[Did]) -> &Did {
    &did[0]
}

#[test]
fn the_executor_holds_a_segment_under_a_file_quarantined_before_a_restart() {
    let (r, descs) = one_compacted("exec-q-restart");
    let mut a = appender(&r);
    let holder = over(&a, &descs[0]).remove(0);
    let q = Quarantine {
        file: holder.clone(),
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    a.append(q.to_body(), 13).unwrap();
    drop(a);
    let mut a = appender(&r);
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    assert_eq!(
        first_answer(&did),
        &Did::Held(Held::HolderNotLive(holder.file_ref())),
        "no mark in this run, the record holds it"
    );
    assert!(present(&r, &descs[0]));
}

#[test]
fn the_executor_releases_again_after_a_lost_file_is_retired() {
    let (r, descs) = one_compacted("exec-lost-retired");
    let mut a = appender(&r);
    let mut rel = releaser();
    let at: At = later(&r);
    let did = drive(&mut rel, &mut a, &r, &at);
    assert_eq!(
        did[1],
        Did::Unlinked((descs[0].generation, descs[0].file_id))
    );
    compact(&r, &mut a, &descs[1], 1);
    let lost = over(&a, &descs[0]);
    for f in &lost {
        record_lost(&mut a, f);
    }
    retire(&mut a, lost);
    let did = drive(&mut rel, &mut a, &r, &at);
    assert_eq!(
        first_answer(&did),
        &Did::Recorded((descs[1].generation, descs[1].file_id)),
        "{did:?}"
    );
    assert!(!present(&r, &descs[1]));
}

#[test]
fn positions_are_conserved_across_a_recorded_file_loss() {
    let (r, descs) = one_compacted("exec-conserved");
    let mut a = appender(&r);
    let mut rel = releaser();
    let at = later(&r);
    drive(&mut rel, &mut a, &r, &at);
    compact(&r, &mut a, &descs[1], 1);
    let lost = over(&a, &descs[0]);
    let g = descs[0].generation;
    let held = live_positions(&a, g);
    for f in &lost {
        record_lost(&mut a, f);
    }
    retire(&mut a, lost);
    let after = live_positions(&a, g);
    assert_eq!(after + a.catalogue().lost_file_positions(g), held, "A-4");
}

#[test]
fn release_is_held_between_the_lost_record_and_the_retire() {
    let (r, descs) = one_compacted("exec-lost-unretired");
    let mut a = appender(&r);
    let mut rel = releaser();
    let at = later(&r);
    drive(&mut rel, &mut a, &r, &at);
    compact(&r, &mut a, &descs[1], 1);
    for f in &over(&a, &descs[0]) {
        record_lost(&mut a, f);
    }
    let did = drive(&mut rel, &mut a, &r, &at);
    assert_eq!(first_answer(&did), &Did::Held(Held::CountsNotConserved));
    assert!(present(&r, &descs[1]));
}

#[test]
fn the_executor_releases_a_local_segment_under_a_file_scoped_loss_after_its_hold() {
    let (r, descs) = one_compacted("exec-lost-local");
    let mut a = appender(&r);
    let mut run = over(&a, &descs[0]);
    assert!(
        run.len() >= 2,
        "a sibling stays live to hold the segment: {run:?}"
    );
    let lost = run.remove(0);
    let at = later(&r);
    let lost_at = at.now - DAY;
    record_lost_at(&mut a, &lost, lost_at);
    retire(&mut a, vec![lost]);
    let mut rel = releaser();
    let did = drive(&mut rel, &mut a, &r, &at);
    assert_eq!(first_answer(&did), &Did::Held(Held::Hold), "{did:?}");
    let bound = At {
        now: lost_at + 7 * DAY,
        ..at
    };
    let did = drive(&mut rel, &mut a, &r, &bound);
    assert!(
        did.contains(&Did::Unlinked((descs[0].generation, descs[0].file_id))),
        "{did:?}"
    );
    assert!(!present(&r, &descs[0]));
}

#[test]
fn an_unacknowledged_log_scoped_loss_holds_a_segment_as_loss_open() {
    let (r, descs) = one_compacted("exec-log-loss-local");
    let mut a = appender(&r);
    let first = log_loss_on(&mut a, &descs[0]);
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    assert!(did.contains(&Did::Held(Held::LossOpen(first))), "{did:?}");
    assert!(present(&r, &descs[0]));
}

#[test]
fn a_log_scoped_loss_naming_the_segment_by_file_outside_its_range_holds_it_as_loss_open() {
    let (r, descs) = one_compacted("exec-log-loss-by-file");
    let mut a = appender(&r);
    let (g, last) = descs[0].range.unwrap().1;
    let past = (g, last + 1);
    let l = LostRange {
        identity: past,
        first: past,
        last: past,
        file_id: descs[0].file_id,
        offset: 0,
        length: 0,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
        positions: None,
    };
    a.append(Body::LostRange(l), 13).unwrap();
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    assert!(did.contains(&Did::Held(Held::LossOpen(past))), "{did:?}");
    assert!(present(&r, &descs[0]));
}

#[test]
fn an_acknowledged_log_scoped_loss_lets_the_executor_release_the_segment() {
    let (r, descs) = one_compacted("exec-log-loss-acked");
    let mut a = appender(&r);
    let first = log_loss_on(&mut a, &descs[0]);
    let ack = kvik_files::record::Acknowledgement {
        losses: vec![kvik_files::record::AckedLoss {
            identity: first,
            first,
            last: first,
        }],
        ..Default::default()
    };
    a.append(Body::Acknowledgement(ack), 14).unwrap();
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    assert!(!present(&r, &descs[0]), "{did:?}");
}

/// Records a log-scoped loss over the first position of `d`; returns its identity.
fn log_loss_on(a: &mut Appender, d: &FileDescription) -> (u32, u64) {
    let (first, _) = d.range.unwrap();
    let l = LostRange {
        identity: first,
        first,
        last: first,
        file_id: d.file_id,
        offset: 0,
        length: 0,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
        positions: None,
    };
    a.append(Body::LostRange(l), 13).unwrap();
    first
}

/// The inverted test's state: one file of the run over `descs[0]` recorded lost at `lost_at` and retired, a sibling live.
fn lost_one_of_the_run(r: &Rig, descs: &[FileDescription], a: &mut Appender, lost_at: i64) {
    let mut run = over(a, &descs[0]);
    assert!(run.len() >= 2, "{run:?}");
    let lost = run.remove(0);
    record_lost_at(a, &lost, lost_at);
    retire(a, vec![lost]);
    let _ = r;
}

/// One step past any read-back pieces.
fn next(rel: &mut super::executor::TestReleaser, a: &mut Appender, r: &Rig, at: &At) -> Did {
    loop {
        match step(rel, a, r, at, &BTreeSet::new()).unwrap() {
            Did::Read => {}
            d => return d,
        }
    }
}

fn unlinked(d: &FileDescription) -> Did {
    Did::Unlinked((d.generation, d.file_id))
}

#[test]
fn a_release_under_a_recorded_file_loss_is_counted() {
    let (r, descs) = one_compacted("exec-lost-counted");
    let mut a = appender(&r);
    let at = later(&r);
    lost_one_of_the_run(&r, &descs, &mut a, at.now - 7 * DAY);
    let mut rel = releaser();
    let did = drive(&mut rel, &mut a, &r, &at);
    assert!(did.contains(&unlinked(&descs[0])), "{did:?}");
    assert_eq!(rel.stats().released_segments, 1);
    assert_eq!(rel.stats().released_under_file_loss, 1);
}

#[test]
fn a_release_with_no_lost_file_is_not_counted_under_a_file_loss() {
    let (r, descs) = one_compacted("exec-plain-not-counted");
    let mut a = appender(&r);
    let mut rel = releaser();
    let did = drive(&mut rel, &mut a, &r, &later(&r));
    assert!(did.contains(&unlinked(&descs[0])), "{did:?}");
    assert_eq!(rel.stats().released_segments, 1);
    assert_eq!(rel.stats().released_under_file_loss, 0);
}

/// H-9 across a restart: `written_at` is rebuilt from the image, so the hold still runs from the loss record.
#[test]
fn an_abandoned_segment_is_held_for_release_after_from_the_loss_record_across_a_restart() {
    let (mut r, descs) = one_compacted("exec-lost-restart");
    let at = later(&r);
    let lost_at = at.now - DAY;
    {
        let mut a = appender(&r);
        lost_one_of_the_run(&r, &descs, &mut a, lost_at);
    }
    r.power_loss();
    let mut a = appender(&r);
    let did = drive(&mut releaser(), &mut a, &r, &at);
    assert_eq!(first_answer(&did), &Did::Held(Held::Hold), "{did:?}");
    let short = At {
        now: lost_at + 7 * DAY - 1,
        ..at
    };
    let mut a = appender(&r);
    let did = drive(&mut releaser(), &mut a, &r, &short);
    assert_eq!(first_answer(&did), &Did::Held(Held::Hold), "{did:?}");
    let bound = At {
        now: lost_at + 7 * DAY,
        ..at
    };
    let did = drive(&mut releaser(), &mut a, &r, &bound);
    assert!(did.contains(&unlinked(&descs[0])), "{did:?}");
}

/// A1.1's order row: a residence record written before the call is checked again at its unlink and held.
#[test]
fn a_segment_recorded_before_the_call_is_held_again_at_its_unlink() {
    let (r, descs) = one_compacted("exec-lost-recorded-first");
    let mut a = appender(&r);
    let at = later(&r);
    let mut rel = releaser();
    assert_eq!(
        next(&mut rel, &mut a, &r, &at),
        Did::Recorded((descs[0].generation, descs[0].file_id))
    );
    lost_one_of_the_run(&r, &descs, &mut a, at.now);
    assert_eq!(next(&mut rel, &mut a, &r, &at), Did::Held(Held::Hold));
    assert_eq!(rel.stats().held_at_unlink, 1);
    assert!(present(&r, &descs[0]));
    let bound = At {
        now: at.now + 7 * DAY,
        ..at
    };
    let did = drive(&mut rel, &mut a, &r, &bound);
    assert_eq!(first_answer(&did), &unlinked(&descs[0]), "{did:?}");
}

/// Q-7102: an unlink lost to a power cut brings the segment back under its residence record; it is released
/// again, not held for ever.
#[test]
fn a_segment_back_under_a_recorded_file_loss_is_released_again() {
    let (mut r, descs) = one_compacted("exec-lost-back");
    let at = later(&r);
    {
        let mut a = appender(&r);
        lost_one_of_the_run(&r, &descs, &mut a, at.now - 7 * DAY);
        let mut rel = releaser();
        assert_eq!(
            next(&mut rel, &mut a, &r, &at),
            Did::Recorded((descs[0].generation, descs[0].file_id))
        );
    }
    let name = SegmentName {
        generation: descs[0].generation,
        file_id: descs[0].file_id,
        sealed: true,
    };
    r.fs.remove_file(&r.dir.join(LOG_DIR).join(name.to_string()))
        .unwrap();
    r.power_loss();
    assert!(present(&r, &descs[0]), "the unsynced removal is undone");
    let mut a = appender(&r);
    let mut rel = releaser();
    let did = drive(&mut rel, &mut a, &r, &at);
    assert_eq!(first_answer(&did), &unlinked(&descs[0]), "{did:?}");
    assert_eq!(rel.stats().released_under_file_loss, 1);
}

/// Records a log-scoped loss over the whole of `d`; returns its identity.
pub(super) fn log_loss_over(a: &mut Appender, d: &FileDescription) -> (u32, u64) {
    let l = log_loss(d);
    let first = l.first;
    a.append(Body::LostRange(l), 13).unwrap();
    first
}

/// A log-scoped loss of segment `d`, whole.
pub(super) fn log_loss(d: &FileDescription) -> LostRange {
    let (first, last) = d.range.unwrap();
    LostRange {
        identity: first,
        first,
        last,
        file_id: d.file_id,
        offset: 0,
        length: 0,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
        positions: None,
    }
}

/// Q-11331: a recorded log-scoped loss a compacted copy serves is left out of `losses()`, and acknowledging its
/// identity records the acknowledgement, which ends its `LossOpen` hold (Q-9540).
#[test]
fn a_served_loss_is_acknowledged_by_its_identity_and_its_segment_then_released() {
    let (r, descs) = one_compacted("exec-log-loss-served-acked");
    let mut a = appender(&r);
    let first = log_loss_on(&mut a, &descs[0]);
    drop(a);
    let w = Writer::open(&r.config).unwrap();
    assert!(
        w.losses()
            .iter()
            .all(|l| l.kind != crate::health::LossKind::DataLost),
        "served: {:?}",
        w.losses()
    );
    w.acknowledge_losses(&[crate::types::Position::new(first.0, first.1)])
        .unwrap();
    w.shutdown().unwrap();
    drop(w);
    let mut a = appender(&r);
    assert!(
        a.catalogue()
            .acknowledged_ranges()
            .any(|(id, _, _)| id == first),
        "the acknowledgement is recorded"
    );
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    assert!(!present(&r, &descs[0]), "{did:?}");
}

/// Q-10446: the open notes the facts a compacted copy holds in a recorded lost range of the log, so a replay of one
/// is a duplicate.
#[test]
fn a_replay_in_a_recorded_range_a_compacted_copy_holds_is_a_duplicate() {
    let (r, descs) = one_compacted("exec-log-loss-served-replay");
    let mut a = appender(&r);
    log_loss_over(&mut a, &descs[0]);
    drop(a);
    let seg = r.dir.join(LOG_DIR).join(sealed_names(&r)[0].to_string());
    let bytes = r.fs.read(&seg).unwrap();
    let at = bytes.windows(5).position(|x| x == b"SEG-0").unwrap();
    r.fs.poke(&seg, at, b"X");
    assert_eq!(replay_of_the_lowest_segment(&r), 0);
}

/// Opens `r`'s writer and replays the fact of the lowest sealed segment; how many readings it recorded as new.
fn replay_of_the_lowest_segment(r: &Rig) -> usize {
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    let r0 = Reading::new(id, Timestamp(0), Value::Text("SEG-0".into()));
    let done = match w.emit(&[r0], Intent::Normal, true).unwrap() {
        Emitted::Ready(a) => a,
        Emitted::Queued(mut q) => {
            let mut cx = Context::from_waker(Waker::noop());
            loop {
                if let Poll::Ready(x) = q.poll(&mut cx) {
                    break q.finish(x).unwrap();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    };
    w.shutdown().unwrap();
    done.recorded()
}

/// Q-10446: once the segment of a recorded lost range is acknowledged and released, only the recorded range leads the
/// open to the compacted copy, so a replay of its fact is a duplicate.
#[test]
fn a_replay_in_a_recorded_range_whose_segment_was_acknowledged_and_released_is_a_duplicate() {
    let (r, descs) = one_compacted("exec-log-loss-served-released-replay");
    let mut a = appender(&r);
    let first = log_loss_over(&mut a, &descs[0]);
    drop(a);
    let seg = r.dir.join(LOG_DIR).join(sealed_names(&r)[0].to_string());
    let bytes = r.fs.read(&seg).unwrap();
    let at = bytes.windows(5).position(|x| x == b"SEG-0").unwrap();
    r.fs.poke(&seg, at, b"X");
    let w = Writer::open(&r.config).unwrap();
    w.acknowledge_losses(&[crate::types::Position::new(first.0, first.1)])
        .unwrap();
    w.shutdown().unwrap();
    drop(w);
    let mut a = appender(&r);
    let did = drive(&mut releaser(), &mut a, &r, &later(&r));
    drop(a);
    assert!(!present(&r, &descs[0]), "{did:?}");
    assert_eq!(replay_of_the_lowest_segment(&r), 0);
}

/// Q-10446: a recorded lost range whose segment was removed with no record leads the open to the compacted copy, so a
/// replay of its fact is a duplicate.
#[test]
fn a_replay_in_a_recorded_range_whose_segment_was_removed_is_a_duplicate() {
    let (r, descs) = one_compacted("exec-log-loss-served-removed-replay");
    let mut a = appender(&r);
    log_loss_over(&mut a, &descs[0]);
    drop(a);
    super::unlink(&r, &descs[..1]);
    assert!(!present(&r, &descs[0]));
    assert_eq!(replay_of_the_lowest_segment(&r), 0);
}

/// Q-11330: a compacted file recorded lost withholds its range, so a report over its positions is listed though a
/// sibling of its run spans them.
#[test]
fn a_compacted_file_recorded_lost_withholds_its_range_from_the_served_positions() {
    let (r, descs) = one_compacted("exec-lost-withheld");
    let mut a = appender(&r);
    let lost = over(&a, &descs[0])[0].clone();
    lost_one_of_the_run(&r, &descs, &mut a, 0);
    let chunks = crate::durable::read::chunks::Chunks::of(a.catalogue(), u64::MAX).unwrap();
    let ((g, s), (g2, s2)) = lost.range.unwrap();
    let at = |generation, sequence| kvik_log::writer::Position {
        generation,
        sequence,
    };
    assert!(
        chunks.withheld().contains(&(at(g, s), at(g2, s2))),
        "{:?}",
        chunks.withheld()
    );
}
