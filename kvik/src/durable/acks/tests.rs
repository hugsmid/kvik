use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use kvik_files::catalogue::Catalogue;
use kvik_files::corruption::Corruption;
use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_files::layout::CompactedLayout;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason as QReason};
use kvik_files::record::{AckedLoss, Acknowledgement, Body, OUTCOME_OPERATOR, Publish, Record};
use kvik_log::manifest::{LossCause, LostRange};
use kvik_log::store::MANIFEST;

use super::super::{Emitted, Writer};
use super::*;
use crate::config::{LogConfig, RepairConfig, StoreConfig};
use crate::env::{Env, ManualClock, MemFs};
use crate::health::{Health, Reason};
use crate::series::{Kind, SeriesSpec};
use crate::types::{Intent, Reading, SeriesId, Value};
use crate::{LossKind, Timestamp};

struct Rig {
    fs: MemFs,
    dir: PathBuf,
    config: StoreConfig,
}

fn rig(name: &str, job: bool) -> Rig {
    rig_on(MemFs::new(), name, job)
}

fn rig_on(fs: MemFs, name: &str, job: bool) -> Rig {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let dir = PathBuf::from(format!("durable-unit/acks/{name}"));
    let mut env = Env::test(clock);
    env.fs = Arc::new(fs.clone());
    let mut config = StoreConfig::new(&dir, "Etc/UTC")
        .create_if_missing(true)
        .env(env)
        .log(LogConfig::default());
    config.chunk_job = job;
    Rig { fs, dir, config }
}

fn emit(w: &Arc<Writer>, id: SeriesId, t: i64, text: &str) {
    let r = Reading::new(id, Timestamp(t), Value::Text(text.into()));
    if let Emitted::Queued(mut q) = w.emit(&[r], Intent::Normal, true).unwrap() {
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(r) = q.poll(&mut cx) {
                q.finish(r).unwrap();
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Damages the first bytes equal to `text` in an open segment: the next start records a lost range.
fn damage(fs: &MemFs, dir: &Path, text: &[u8]) {
    let log = dir.join(kvik_log::store::LOG_DIR);
    let (path, bytes) = fs
        .paths()
        .into_iter()
        .filter(|p| p.starts_with(&log) && p.extension().is_some_and(|e| e == "open"))
        .filter_map(|p| fs.read(&p).map(|b| (p, b)))
        .find(|(_, b)| b.windows(text.len()).any(|x| x == text))
        .unwrap();
    let i = bytes.windows(text.len()).position(|x| x == text).unwrap();
    fs.poke(&path, i, b"X");
}

/// A store whose start recorded one lost range: its writer and the loss's identity.
fn recorded_loss(r: &Rig) -> (Arc<Writer>, Position) {
    let w = Writer::open(&r.config).unwrap();
    let id = w
        .define(&SeriesSpec::new("a/b/note", Kind::Text, ""))
        .unwrap();
    for (t, text) in ["ACK-ONE", "ACK-TWO", "ACK-THREE"].iter().enumerate() {
        emit(&w, id, t as i64, text);
    }
    w.shutdown().unwrap();
    drop(w);
    damage(&r.fs, &r.dir, b"ACK-TWO");
    let w = Writer::open(&r.config).unwrap();
    let l = data_lost(&w);
    assert!(
        matches!(&l[..], [x] if x.recorded && !x.acknowledged),
        "{l:?}"
    );
    let identity = l[0].identity;
    (w, identity)
}

fn data_lost(w: &Writer) -> Vec<LossReport> {
    w.losses()
        .into_iter()
        .filter(|l| l.kind == LossKind::DataLost)
        .collect()
}

fn reopen(r: &Rig, w: Arc<Writer>) -> Arc<Writer> {
    w.shutdown().unwrap();
    drop(w);
    Writer::open(&r.config).unwrap()
}

fn acknowledged(w: &Writer) -> bool {
    let losses = data_lost(w);
    assert!(!losses.is_empty(), "no loss to acknowledge");
    losses.iter().all(|l| l.acknowledged)
}

fn manifest_len(r: &Rig) -> usize {
    r.fs.read(&r.dir.join(MANIFEST)).unwrap().len()
}

#[test]
fn a_store_with_compaction_off_acknowledges_a_loss_durably() {
    let r = rig("off-durable", false);
    let (w, identity) = recorded_loss(&r);
    assert!(w.job.is_none());
    assert!(matches!(w.health(), Health::Degraded { .. }));
    w.acknowledge_losses(&[identity]).unwrap();
    assert!(acknowledged(&w));
    assert!(matches!(w.health(), Health::Ok), "{:?}", w.health());
    let w = reopen(&r, w);
    assert!(acknowledged(&w), "{:?}", data_lost(&w));
    assert!(matches!(w.health(), Health::Ok), "{:?}", w.health());
    w.shutdown().unwrap();
}

#[test]
fn an_acknowledged_loss_stays_acknowledged_after_a_restart() {
    let r = rig("restart", true);
    let (w, identity) = recorded_loss(&r);
    w.acknowledge_losses(&[identity]).unwrap();
    let before = data_lost(&w);
    let w = reopen(&r, w);
    assert_eq!(data_lost(&w), before);
    assert!(acknowledged(&w));
    let len = manifest_len(&r);
    w.acknowledge_losses(&[identity]).unwrap();
    assert_eq!(manifest_len(&r), len, "acknowledging again writes nothing");
    w.shutdown().unwrap();
}

#[test]
fn a_reader_in_another_process_reports_an_acknowledged_loss_as_acknowledged() {
    let r = rig("reader", false);
    let (w, identity) = recorded_loss(&r);
    let reader = super::super::reader::DurableReader::open(
        &r.dir,
        &r.config.env,
        Duration::from_secs(1),
        Duration::from_secs(60),
    )
    .unwrap();
    let lost = |x: &super::super::reader::DurableReader| {
        x.losses()
            .unwrap()
            .into_iter()
            .filter(|l| l.kind == LossKind::DataLost)
            .map(|l| l.acknowledged)
            .collect::<Vec<_>>()
    };
    assert_eq!(lost(&reader), [false]);
    w.acknowledge_losses(&[identity]).unwrap();
    assert_eq!(lost(&reader), [true]);
    assert!(reader.attention().is_empty());
    w.shutdown().unwrap();
}

#[test]
fn acknowledging_a_loss_names_its_corruption_seen() {
    let r = rig("seen", false);
    let (w, identity) = recorded_loss(&r);
    let range = |a: &Alert| matches!(a, Alert::Corruption(c) if c.id == CorruptionId::Range(identity) && c.loss == Some(identity) && !c.repaired && c.found_at.0 > 0);
    let alerts = w.attention();
    assert!(matches!(&alerts[..], [a] if range(a)), "{alerts:?}");
    w.acknowledge_losses(&[identity]).unwrap();
    assert!(w.attention().is_empty());
    let bytes = r.fs.read(&r.dir.join(MANIFEST)).unwrap();
    let image = kvik_files::image::read(&bytes, &w.store_id()).unwrap();
    let c = Catalogue::replay(image.records()).unwrap();
    assert!(
        c.seen()
            .contains(&Corruption::Loss(record_position(identity)))
    );
    w.shutdown().unwrap();
}

fn quarantine_on_disk(r: &Rig, w: Arc<Writer>, file_id: u64) -> (Arc<Writer>, CorruptionId) {
    let q = Quarantine {
        file: FileDescription {
            kind: kind::COMPACTED,
            class: FileClass::Current,
            generation: 0,
            file_id,
            range: Some(((0, 1), (0, 1))),
            hash: [0; 32],
            inputs: vec![segment(1)],
        },
        reason: QReason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let epoch = slot.wait().unwrap().append(q.to_body(), 7).unwrap();
    let id = CorruptionId::File {
        kind: kind::COMPACTED,
        file_id,
        epoch: Some(epoch),
    };
    (reopen(r, w), id)
}

#[test]
fn a_corruption_alerts_across_a_restart_until_seen() {
    let r = rig("alerts", false);
    let w = Writer::open(&r.config).unwrap();
    assert!(w.attention().is_empty());
    let (w, id) = quarantine_on_disk(&r, w, 900);
    let file = |w: &Writer| {
        w.attention()
            .into_iter()
            .filter(|a| matches!(a, Alert::Corruption(c) if c.id == id && c.loss.is_none() && !c.repaired))
            .count()
    };
    assert_eq!(file(&w), 1);
    let w = reopen(&r, w);
    assert_eq!(file(&w), 1, "a restart never clears an alert");
    w.acknowledge_corruptions(&[id, CorruptionId::ManifestRecord { epoch: 9_999 }])
        .unwrap();
    assert_eq!(file(&w), 0);
    let w = reopen(&r, w);
    assert_eq!(file(&w), 0);
    let len = manifest_len(&r);
    w.acknowledge_corruptions(&[id]).unwrap();
    assert_eq!(
        manifest_len(&r),
        len,
        "naming a seen corruption again writes nothing"
    );
    w.shutdown().unwrap();
}

#[test]
fn a_torn_acknowledgement_degrades_and_alerts_again() {
    let r = rig("torn", false);
    let (w, identity) = recorded_loss(&r);
    let len = manifest_len(&r);
    w.acknowledge_losses(&[identity]).unwrap();
    assert!(manifest_len(&r) > len);
    w.shutdown().unwrap();
    drop(w);
    let path = r.dir.join(MANIFEST);
    let bytes = r.fs.read(&path).unwrap();
    let f = r.fs.open(&path, kvik_log::fs::OpenMode::ReadWrite).unwrap();
    assert!(bytes.len() > len + 20);
    f.set_len(len as u64 + 20).unwrap();
    f.sync_all().unwrap();
    let w = Writer::open(&r.config).unwrap();
    assert!(!acknowledged(&w));
    assert!(
        matches!(w.health(), Health::Degraded { reasons } if reasons.iter().any(|x| matches!(x, Reason::DataLost(l) if l.identity == identity)))
    );
    assert!(!w.attention().is_empty());
    w.acknowledge_losses(&[identity]).unwrap();
    assert!(acknowledged(&w) && w.attention().is_empty());
    w.shutdown().unwrap();
}

fn segment(file_id: u64) -> kvik_files::desc::FileRef {
    kvik_files::desc::FileRef {
        kind: kind::LOG_SEGMENT,
        file_id,
    }
}

fn file(id: u64) -> FileDescription {
    FileDescription {
        kind: kind::COMPACTED,
        class: FileClass::Current,
        generation: 0,
        file_id: id,
        range: Some(((0, 1), (0, 10))),
        hash: [0; 32],
        inputs: vec![segment(1)],
    }
}

fn layout(d: &FileDescription, run_count: u32) -> CompactedLayout {
    CompactedLayout {
        file_id: d.file_id,
        level: 0,
        period_start: 0,
        period_len: 86_400_000_000_000,
        run_id: 100,
        run_count,
        min_t: 0,
        max_reach: 0,
        first_commit_time: 1,
        last_commit_time: 2,
        fact_count: 10,
        positions: vec![(0, 10)],
        has_entries: false,
        has_set_aside: false,
        complete: true,
        name_range: None,
    }
}

fn file_lost(d: &FileDescription) -> Body {
    Body::LostRange(LostRange {
        positions: Some(10),
        identity: (0, 1),
        first: (0, 1),
        last: (0, 10),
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
    })
}

fn quarantined(d: &FileDescription) -> Body {
    Quarantine {
        file: d.clone(),
        reason: QReason::DamagedOnHot,
        copy_tried: CopyTried::None,
    }
    .to_body()
}

fn lost_in_bucket(d: &FileDescription) -> Body {
    Quarantine {
        file: d.clone(),
        reason: QReason::LostInBucket,
        copy_tried: CopyTried::Deep,
    }
    .to_body()
}

fn published(files: &[FileDescription]) -> Body {
    let n = files.len() as u32;
    Body::Publish(Publish {
        left_out: Vec::new(),
        published: files.to_vec(),
        layouts: files.iter().map(|d| layout(d, n)).collect(),
        retired: vec![],
    })
}

fn acks_of(bodies: &[Body]) -> Acks {
    let rs: Vec<_> = bodies
        .iter()
        .enumerate()
        .map(|(i, b)| Record::new(i as u64 + 1, 0, 1_000 + i as i64, b.clone()))
        .collect();
    Acks::of(&Catalogue::replay(&rs).unwrap())
}

fn report(identity: Position) -> LossReport {
    LossReport {
        identity,
        kind: LossKind::DataLost,
        cause: crate::LossCause::Corruption,
        first: Some(Position::new(0, 1)),
        last: Some(Position::new(0, 10)),
        file_id: None,
        bytes: 0,
        readable_commit_blocks: 0,
        mark_state: crate::MarkState::Readable,
        boot_id: None,
        commit_time_before: None,
        commit_time_after: None,
        cursors_missing: Vec::new(),
        recorded: true,
        acknowledged: false,
        absorbed: Vec::new(),
        state: None,
    }
}

#[test]
fn a_second_file_lost_under_an_acknowledged_identity_degrades_again() {
    let (a, b) = (file(100), file(101));
    let mut records = vec![
        published(&[a.clone(), b.clone()]),
        quarantined(&a),
        file_lost(&a),
    ];
    let identity = Position::new(0, 1);
    let mut l = [report(identity)];
    let (losses, seen) = acks_of(&records).acknowledging(&l[0]);
    assert_eq!(
        seen,
        [Corruption::File {
            file: a.file_ref(),
            epoch: 2
        }]
    );
    records.push(Body::Acknowledgement(Acknowledgement {
        losses,
        outcome: Some(OUTCOME_OPERATOR),
        seen,
        ..Default::default()
    }));
    let acks = acks_of(&records);
    acks.mark(&mut l, &RepairConfig::default(), 0);
    assert!(l[0].acknowledged);
    assert!(acks.alerts().is_empty());
    records.extend([quarantined(&b), file_lost(&b)]);
    let acks = acks_of(&records);
    acks.mark(&mut l, &RepairConfig::default(), 0);
    assert!(
        !l[0].acknowledged,
        "B1: the new file's corruption is not seen"
    );
    let alerts = acks.alerts();
    assert!(
        matches!(&alerts[..], [Alert::Corruption(c)] if c.id == CorruptionId::File { kind: kind::COMPACTED, file_id: 101, epoch: Some(5) } && c.loss == Some(identity) && c.found_at == Timestamp(1_004)),
        "{alerts:?}"
    );
}

#[test]
fn an_acknowledgement_by_range_alone_leaves_a_lost_files_loss_unacknowledged() {
    let a = file(100);
    let acks = acks_of(&[
        published(std::slice::from_ref(&a)),
        quarantined(&a),
        file_lost(&a),
        Body::Acknowledgement(Acknowledgement {
            losses: vec![AckedLoss {
                identity: (0, 1),
                first: (0, 1),
                last: (0, 10),
            }],
            outcome: Some(OUTCOME_OPERATOR),
            ..Default::default()
        }),
    ]);
    let mut l = [report(Position::new(0, 1))];
    acks.mark(&mut l, &RepairConfig::default(), 0);
    assert!(!l[0].acknowledged);
}

/// A kill at each file operation of the `0x24` append, with every unsynced change kept or dropped: the next start
/// shows the loss acknowledged and its corruption seen, or neither, and opens (W5).
#[test]
fn a_kill_at_the_acknowledgement_append_leaves_either_state_and_no_third() {
    let base = rig("kill", false);
    let (w, identity) = recorded_loss(&base);
    w.shutdown().unwrap();
    drop(w);
    let (mut both, mut neither) = (0, 0);
    for n in 0..12 {
        for seed in [None, Some(n as u64), Some(n as u64 + 100)] {
            let r = rig_on(base.fs.snapshot(), "kill", false);
            let w = Writer::open(&r.config).unwrap();
            r.fs.crash_after(n);
            let _ = w.acknowledge_losses(&[identity]);
            drop(w);
            match seed {
                None => r.fs.power_loss(),
                Some(s) => r.fs.power_loss_partial(s),
            }
            let mut r = rig_on(r.fs.snapshot(), "kill", false);
            r.config.env.reboot();
            let w = Writer::open(&r.config).unwrap();
            let acked = acknowledged(&w);
            let seen = w.attention().is_empty();
            assert_eq!(acked, seen, "kill at {n}, {seed:?}");
            assert_eq!(
                acked,
                matches!(w.health(), Health::Ok),
                "kill at {n}, {seed:?}"
            );
            if acked {
                both += 1
            } else {
                neither += 1
            }
            w.shutdown().unwrap();
        }
    }
    assert!(both > 0 && neither > 0, "{both} {neither}");
}

#[test]
fn the_alert_and_health_of_a_recorded_loss_read_as_pinned() {
    let r = rig("insta", false);
    let (w, _) = recorded_loss(&r);
    insta::assert_debug_snapshot!("attention_of_a_recorded_loss", w.attention());
    insta::assert_debug_snapshot!("health_of_a_recorded_loss", w.health());
    w.shutdown().unwrap();
}

fn log_lost(identity: u64, first: u64, last: u64) -> Body {
    let Body::LostRange(l) = file_lost(&file(1)) else {
        unreachable!()
    };
    Body::LostRange(LostRange {
        positions: None,
        identity: (0, identity),
        first: (0, first),
        last: (0, last),
        ..l
    })
}

fn acked(identity: u64, last: u64) -> Body {
    Body::Acknowledgement(Acknowledgement {
        losses: vec![AckedLoss {
            identity: (0, identity),
            first: (0, identity),
            last: (0, last),
        }],
        outcome: Some(OUTCOME_OPERATOR),
        seen: vec![Corruption::Loss((0, identity))],
        ..Default::default()
    })
}

#[test]
fn a_loss_grown_past_its_acknowledged_range_is_not_acknowledged() {
    let acks = acks_of(&[log_lost(1, 1, 10), acked(1, 10)]);
    let mut l = [LossReport {
        last: Some(Position::new(0, 12)),
        ..report(Position::new(0, 1))
    }];
    acks.mark(&mut l, &RepairConfig::default(), 0);
    assert!(!l[0].acknowledged);
}

#[test]
fn a_loss_is_acknowledged_only_when_every_identity_it_absorbed_is() {
    let acks = acks_of(&[log_lost(1, 1, 5), log_lost(6, 6, 10), acked(1, 10)]);
    let mut l = [LossReport {
        absorbed: vec![Position::new(0, 6)],
        ..report(Position::new(0, 1))
    }];
    acks.mark(&mut l, &RepairConfig::default(), 0);
    assert!(!l[0].acknowledged);
}

#[test]
fn a_waiting_take_is_never_refused_while_the_store_is_open() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let r = rig("wait-race", false);
    let w = Writer::open(&r.config).unwrap();
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let takers: Vec<_> = (0..3)
        .map(|_| {
            let (s, stop) = (slot.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    drop(s.drive());
                }
            })
        })
        .collect();
    let refused = (0..20_000).filter(|_| slot.wait().is_err()).count();
    stop.store(true, Ordering::Relaxed);
    takers.into_iter().for_each(|h| h.join().unwrap());
    w.shutdown().unwrap();
    assert_eq!(refused, 0, "wait refused {refused} of 20000");
}

#[test]
fn acknowledging_beside_busy_takers_of_the_slot_never_reports_the_store_closed() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let r = rig("ack-race", false);
    let (w, identity) = recorded_loss(&r);
    let slot = w.manifest.as_ref().and_then(|m| m.slot.clone()).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let takers: Vec<_> = (0..3)
        .map(|_| {
            let (s, stop) = (slot.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    drop(s.drive());
                }
            })
        })
        .collect();
    let errs: Vec<_> = (0..2_000)
        .filter_map(|_| {
            w.acknowledge_corruptions(&[CorruptionId::Range(identity)])
                .err()
        })
        .map(|e| e.to_string())
        .collect();
    stop.store(true, Ordering::Relaxed);
    takers.into_iter().for_each(|h| h.join().unwrap());
    assert!(errs.is_empty(), "{:?}", &errs[..errs.len().min(3)]);
    w.shutdown().unwrap();
}

mod alerts;
mod driver;
mod model_states;
mod states;
mod store_states;
mod turn;
