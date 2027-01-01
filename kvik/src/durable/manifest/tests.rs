use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::image::read as read_image;
use kvik_files::record::{AckedLoss, Acknowledgement, Body, Publish};
use kvik_files::residence::{RELEASED_NO_COPY, Residence};
use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::{FaultOp, Fs, MemOp, OpenMode};
use kvik_log::manifest::{
    RECORD_LOST_RANGE, RECORD_RESIDENCE, listed_segments, read_manifest, released_segments,
};
use kvik_log::name::SegmentName;
use kvik_log::setaside::SetAside;
use kvik_log::store::{LOG_DIR, MANIFEST};

use super::super::compact::{RunInput, candidates, final_path, record, run};
use super::super::pause::{Call, Point};
use super::super::start::log_reader;
use super::super::{Emitted, Writer};
use super::*;

mod corrupt_start;
pub(in crate::durable) mod released_start;
use crate::config::{LogConfig, StoreConfig};
use crate::env::{Env, ManualClock, MemFs};
use crate::health::Health;
use crate::series::{Kind, SeriesSpec};
use crate::time::Timestamp;
use crate::types::{Intent, Reading, SeriesId, Value};
use crate::{ManifestHold, Reason};

const SEAL: Duration = Duration::from_secs(3_600);

struct Rig {
    fs: MemFs,
    clock: ManualClock,
    dir: PathBuf,
    config: StoreConfig,
}

fn rig(name: &str, job: bool) -> Rig {
    let fs = MemFs::new();
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let dir = PathBuf::from(format!("durable-unit/manifest/{name}"));
    let config = config_on(&fs, &clock, &dir, job);
    Rig {
        fs,
        clock,
        dir,
        config,
    }
}

impl Rig {
    /// The power goes, and the machine boots again.
    fn power_loss(&mut self) {
        self.fs.power_loss();
        self.config.env.reboot();
    }

    /// [`Rig::power_loss`] with a part of the unsynced work, chosen by `seed`, on the disk.
    fn power_loss_partial(&mut self, seed: u64) {
        self.fs.power_loss_partial(seed);
        self.config.env.reboot();
    }
}

fn config_on(fs: &MemFs, clock: &ManualClock, dir: &Path, job: bool) -> StoreConfig {
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(fs.clone());
    let log = LogConfig {
        seal_interval: SEAL,
        ..LogConfig::default()
    };
    let mut config = StoreConfig::new(dir, "Etc/UTC")
        .create_if_missing(true)
        .env(env)
        .log(log);
    config.chunk_job = job;
    config
}

fn wait(e: Emitted) {
    if let Emitted::Queued(mut q) = e {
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

fn emit(w: &Arc<Writer>, id: SeriesId, t: i64, text: &str) {
    let r = Reading::new(id, Timestamp(t), Value::Text(text.into()));
    wait(w.emit(&[r], Intent::Normal, true).unwrap());
}

fn define(w: &Writer) -> SeriesId {
    w.define(&SeriesSpec::new("a/b/note", Kind::Text, ""))
        .unwrap()
}

/// `drive()` retried for up to 10 s: a background job may hold the slot for a moment (Q-11910, Q-12172).
pub(in crate::durable) fn drive_soon(s: &Arc<Slot>) -> Driver {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        match s.drive() {
            Ok(d) => return d,
            Err(_) if Instant::now() < until => std::thread::yield_now(),
            Err(e) => panic!("the slot stayed held: {e:?}"),
        }
    }
}

fn slot(w: &Writer) -> Arc<Slot> {
    w.manifest
        .as_ref()
        .and_then(|m| m.slot.clone())
        .expect("an appender")
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(120);
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn manifest_bytes(fs: &MemFs, dir: &Path) -> Vec<u8> {
    fs.read(&dir.join(MANIFEST)).unwrap()
}

fn synced(w: &Writer) -> RecordPosition {
    let m = w.log().as_ref().unwrap().stats().mark_synced;
    (m.generation, m.sequence)
}

fn sealed_at(last: RecordPosition) -> Body {
    Body::Sealed(vec![FileDescription {
        kind: kind::LOG_SEGMENT,
        class: FileClass::None,
        generation: last.0,
        file_id: 1,
        range: Some(((last.0, 1), last)),
        hash: [7; 32],
        inputs: Vec::new(),
    }])
}

/// Damages the first bytes equal to `text` in an open segment: the next start records a lost range.
fn damage(fs: &MemFs, dir: &Path, text: &[u8]) {
    let log = dir.join(LOG_DIR);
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

/// Q-7084, Q-7103: the writer is kept for acknowledgements; with both off it builds no `Compactor`, and the start's
/// clean-up of `data/` still runs.
#[test]
fn a_store_with_compaction_off_keeps_the_manifest_writer_and_runs_no_job() {
    let r = rig("off", false);
    let w = Writer::open(&r.config).unwrap();
    w.shutdown().unwrap();
    drop(w);
    let tmp = r.dir.join("data").join("x.tmp");
    r.fs.open(&tmp, OpenMode::CreateNew).unwrap();
    let before = manifest_bytes(&r.fs, &r.dir);
    let w = Writer::open(&r.config).unwrap();
    drive_soon(&slot(&w));
    assert!(w.job.is_none());
    w.shutdown().unwrap();
    assert_eq!(manifest_bytes(&r.fs, &r.dir), before);
    assert!(r.fs.read(&tmp).is_none(), "Q-4453");
}

#[test]
fn a_store_starts_stops_and_restarts_with_the_writer_and_its_epochs_run_on() {
    let r = rig("restart", true);
    let w = Writer::open(&r.config).unwrap();
    let first = slot(&w).wait().unwrap().append(Body::Empty, 1).unwrap();
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    let m = w.manifest.as_ref().unwrap();
    assert!(m.hold.is_none());
    let second = slot(&w).wait().unwrap().append(Body::Empty, 2).unwrap();
    assert_eq!(second, first + 1);
    w.shutdown().unwrap();
    let bytes = manifest_bytes(&r.fs, &r.dir);
    let log = read_manifest(&bytes, &w.store_id).unwrap();
    assert_eq!(log.last_epoch(), second);
}

#[test]
fn after_a_torn_record_a_reader_had_seen_the_writer_takes_an_epoch_above_the_readers_lease() {
    let r = rig("lease", true);
    let w = Writer::open(&r.config).unwrap();
    let mut d = slot(&w).wait().unwrap();
    let kept = d.append(Body::Empty, 1).unwrap();
    let torn = d.append(Body::Empty, 2).unwrap();
    drop(d);
    let reader = log_reader(&r.dir, &r.config.env).unwrap();
    let image = read_image(&manifest_bytes(&r.fs, &r.dir), &w.store_id).unwrap();
    let last = image.records.last().unwrap().offset;
    w.shutdown().unwrap();
    drop(w);
    let len = manifest_bytes(&r.fs, &r.dir).len();
    r.fs.poke(
        &r.dir.join(MANIFEST),
        last as usize,
        &vec![0xee; len - last as usize],
    );
    let w = Writer::open(&r.config).unwrap();
    let next = slot(&w).wait().unwrap().append(Body::Empty, 3).unwrap();
    assert_eq!(next, torn + 1);
    assert!(next > kept + 1);
    w.shutdown().unwrap();
    drop(reader);
}

#[test]
fn a_second_driver_is_refused_while_one_holds_the_slot_and_takes_it_once_given_back() {
    let r = rig("one-driver", true);
    let w = Writer::open(&r.config).unwrap();
    let s = slot(&w);
    let d = s.wait().unwrap();
    assert_eq!(s.drive().err(), Some(Busy::Driven));
    drop(d);
    drop(drive_soon(&s));
    w.shutdown().unwrap();
}

#[test]
fn shutdown_waits_for_the_driver_and_no_driver_takes_the_slot_after_it() {
    let r = rig("shutdown", true);
    let w = Writer::open(&r.config).unwrap();
    let s = slot(&w);
    let mut d = s.wait().unwrap();
    let shut = Arc::new(Mutex::new(false));
    let t = {
        let (w, shut) = (w.clone(), shut.clone());
        std::thread::spawn(move || {
            w.shutdown().unwrap();
            *shut.lock().unwrap() = true;
        })
    };
    std::thread::sleep(Duration::from_millis(50));
    assert!(!*shut.lock().unwrap());
    d.append(Body::Empty, 3).unwrap();
    drop(d);
    t.join().unwrap();
    assert!(*shut.lock().unwrap());
    assert_eq!(s.drive().err(), Some(Busy::Closed));
}

#[test]
fn dropping_the_writer_closes_the_slot() {
    let r = rig("drop-closes", true);
    let w = Writer::open(&r.config).unwrap();
    let s = slot(&w);
    drop(w);
    assert_eq!(s.drive().err(), Some(Busy::Closed));
}

#[test]
fn a_record_naming_a_position_above_the_synced_mark_is_refused_and_writes_nothing() {
    let r = rig("mark", true);
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    emit(&w, id, 1, "one");
    until("the mark synced", || synced(&w).1 > 0);
    let mark = synced(&w);
    let s = slot(&w);
    let mut d = s.wait().unwrap();
    let before = manifest_bytes(&r.fs, &r.dir);
    let above = (mark.0, mark.1 + 1);
    match d.append(sealed_at(above), 4) {
        Err(DriveError::AboveMark { named, synced }) => {
            assert_eq!(named, above);
            assert!(synced >= mark && synced < above);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(manifest_bytes(&r.fs, &r.dir), before);
    let next = (mark.0 + 1, 0);
    assert!(matches!(
        d.append(sealed_at(next), 4),
        Err(DriveError::AboveMark { .. })
    ));
    d.append(sealed_at(mark), 4).unwrap();
    drop(d);
    w.shutdown().unwrap();
}

#[test]
fn the_highest_named_position_covers_every_position_field_of_each_record_type() {
    let desc = |last: RecordPosition| FileDescription {
        kind: kind::COMPACTED,
        class: FileClass::Current,
        generation: 0,
        file_id: 9,
        range: Some(((0, 1), last)),
        hash: [0; 32],
        inputs: Vec::new(),
    };
    let publish = Body::Publish(Publish {
        left_out: Vec::new(),
        published: vec![desc((0, 5))],
        retired: vec![desc((1, 2))],
        layouts: Vec::new(),
    });
    assert_eq!(highest_named(&publish), Some((1, 2)));
    let ack = Body::Acknowledgement(Acknowledgement {
        seen: Vec::new(),
        outcome: None,
        restored: None,
        losses: vec![AckedLoss {
            identity: (0, 3),
            first: (0, 3),
            last: (2, 1),
        }],
        rebuild: None,
        restated: None,
    });
    assert_eq!(highest_named(&ack), Some((2, 1)));
    for (identity, first, last) in [
        ((7, 1), (0, 1), (0, 2)),
        ((0, 1), (7, 1), (0, 2)),
        ((0, 1), (0, 2), (7, 1)),
    ] {
        let lost = Body::LostRange(kvik_log::manifest::LostRange {
            positions: None,
            identity,
            first,
            last,
            file_id: 1,
            offset: 0,
            length: 1,
            cause: kvik_log::manifest::LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
        });
        assert_eq!(highest_named(&lost), Some((7, 1)));
        let ack = Body::Acknowledgement(Acknowledgement {
            seen: Vec::new(),
            outcome: None,
            restored: None,
            losses: vec![AckedLoss {
                identity,
                first,
                last,
            }],
            rebuild: None,
            restated: None,
        });
        assert_eq!(highest_named(&ack), Some((7, 1)));
    }
    assert_eq!(highest_named(&sealed_at((3, 4))), Some((3, 4)));
    assert_eq!(highest_named(&Body::Empty), None);
}

#[test]
fn a_failed_append_is_the_stores_write_failure() {
    let r = rig("append-fault", true);
    let w = Writer::open(&r.config).unwrap();
    r.fs.fail_nth(FaultOp::Sync, MANIFEST, 0, std::io::ErrorKind::Other);
    let e = slot(&w).wait().unwrap().append(Body::Empty, 5);
    assert!(matches!(e, Err(DriveError::Append(AppendError::Io(_)))));
    assert!(matches!(w.health(), Health::ReadOnly { .. }));
    assert!(w.shutdown().is_err());
}

#[test]
fn a_provisional_rebuild_is_made_final_with_no_copy_source_and_the_job_runs() {
    let r = rig("provisional", true);
    let w = Writer::open(&r.config).unwrap();
    let rebuild = kvik_files::record::Rebuild {
        presumed_epoch: 1,
        ..Default::default()
    };
    drive_soon(&slot(&w))
        .append(Body::Rebuild(rebuild), 3)
        .unwrap();
    w.shutdown().unwrap();
    drop(w);
    let unnamed = final_path(&r.dir, 0, 0xff);
    r.fs.open(&unnamed, OpenMode::CreateNew).unwrap();
    let w = Writer::open(&r.config).unwrap();
    assert!(!slot(&w).wait().unwrap().appender().holds());
    assert!(w.manifest.as_ref().unwrap().hold.is_none());
    assert!(r.fs.read(&unnamed).is_none());
    w.shutdown().unwrap();
}

#[test]
fn a_manifest_of_another_store_holds_the_job_with_no_appender_and_removes_only_temporaries() {
    let r = rig("contradicts", true);
    let w = Writer::open(&r.config).unwrap();
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    let data = r.dir.join("data");
    let unnamed = final_path(&r.dir, 0, 0xff);
    r.fs.open(&data.join("x.tmp"), OpenMode::CreateNew).unwrap();
    r.fs.open(&unnamed, OpenMode::CreateNew).unwrap();
    let before = manifest_bytes(&r.fs, &r.dir);
    let mut other = store_id;
    other[0] ^= 0xff;
    let o = open(&r.fs, &r.dir, other).unwrap();
    assert!(o.appender.is_none());
    assert!(matches!(
        o.hold.as_ref().and_then(Hold::reason),
        Some(Reason::ManifestHeld {
            cause: ManifestHold::Contradicts { detail }
        }) if !detail.is_empty()
    ));
    assert!(r.fs.read(&data.join("x.tmp")).is_none());
    assert!(r.fs.read(&unnamed).is_some());
    assert_eq!(manifest_bytes(&r.fs, &r.dir), before);
}

#[test]
fn the_start_removes_unnamed_compacted_files_only_with_a_valid_manifest() {
    let r = rig("clean", true);
    let w = Writer::open(&r.config).unwrap();
    w.shutdown().unwrap();
    drop(w);
    let unnamed = final_path(&r.dir, 0, 0xff);
    r.fs.open(&unnamed, OpenMode::CreateNew).unwrap();
    let w = Writer::open(&r.config).unwrap();
    assert!(w.manifest.as_ref().unwrap().hold.is_none());
    assert!(r.fs.read(&unnamed).is_none());
    w.shutdown().unwrap();
}

/// A store whose manifest the writer has appended to, with a temporary and an unnamed compacted file in `data/`.
fn faulted_base() -> (Rig, u64, kvik_files::catalogue::Catalogue) {
    let r = rig("open-faults", true);
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    emit(&w, id, 1, "one");
    let epoch = slot(&w).wait().unwrap().append(Body::Empty, 8).unwrap();
    let catalogue = slot(&w).wait().unwrap().appender().catalogue().clone();
    w.shutdown().unwrap();
    drop(w);
    r.fs.open(&r.dir.join("data").join("x.tmp"), OpenMode::CreateNew)
        .unwrap();
    r.fs.open(&final_path(&r.dir, 0, 0xff), OpenMode::CreateNew)
        .unwrap();
    (r, epoch, catalogue)
}

/// The operations of the writer's open within a start on a copy of `fs`, with the operations before it.
fn open_ops(r: &Rig, fs: &MemFs) -> (Vec<MemOp>, usize, usize) {
    open_ops_with(r, fs, true)
}

fn open_ops_with(r: &Rig, fs: &MemFs, job: bool) -> (Vec<MemOp>, usize, usize) {
    let config = config_on(fs, &r.clock, &r.dir, job);
    let marks = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    let calls: Vec<Call> = [(Point::ManifestOpen, 0), (Point::ManifestOpened, 1)]
        .into_iter()
        .map(|(p, i)| {
            let (fs, marks) = (fs.clone(), marks.clone());
            Call::new(&r.dir, p, move || {
                marks[i].store(fs.ops().len(), Ordering::SeqCst)
            })
        })
        .collect();
    fs.clear_ops();
    let w = Writer::open(&config).unwrap();
    drop(calls);
    let ops = fs.ops();
    w.shutdown().unwrap();
    let (a, b) = (
        marks[0].load(Ordering::SeqCst),
        marks[1].load(Ordering::SeqCst),
    );
    (ops, a, b)
}

fn names_a_failed_clean_up(w: &Writer) -> bool {
    crate::durable::reasons::tests::agree(w);
    match w.health() {
        Health::Degraded { reasons } => reasons.iter().any(|r| {
            let clean_up = |c: &ManifestHold| matches!(c, ManifestHold::CleanUp { .. });
            matches!(r, Reason::ManifestHeld { cause } if clean_up(cause)) && r.needs_attention()
        }),
        _ => false,
    }
}

#[test]
fn a_fault_at_each_operation_of_the_writers_open_fails_safe_and_the_next_start_is_clean() {
    let (r, epoch, catalogue) = faulted_base();
    let (ops, a, b) = open_ops(&r, &r.fs.snapshot());
    let theirs: Vec<&MemOp> = ops[a..b].iter().collect();
    let kinds: BTreeSet<String> = theirs.iter().map(|o| format!("{:?}", o.op)).collect();
    assert!(
        ["SyncDir", "Write", "Sync", "Remove"]
            .iter()
            .all(|k| kinds.contains(*k)),
        "{theirs:?}"
    );
    for (i, op) in theirs.iter().enumerate() {
        let filter = op.path.to_string_lossy().replace('\\', "/");
        let skip = ops[..a + i]
            .iter()
            .filter(|o| {
                o.op == op.op
                    && o.path
                        .to_string_lossy()
                        .replace('\\', "/")
                        .contains(&filter)
            })
            .count();
        let fs = r.fs.snapshot();
        fs.fail_nth(op.op, &filter, skip, std::io::ErrorKind::Other);
        let mut config = config_on(&fs, &r.clock, &r.dir, true);
        let w = Writer::open(&config).unwrap();
        assert!(
            fs.ops()
                .iter()
                .any(|o| !o.ok && o.op == op.op && o.path == op.path),
            "fault {i} {op:?} not met"
        );
        let in_data = op.path.starts_with(r.dir.join("data"));
        if in_data {
            let m = w.manifest.as_ref().unwrap();
            assert!(matches!(m.hold, Some(Hold::CleanUp(_))), "{op:?}");
            assert!(m.slot.is_some());
            assert!(w.fault().is_none());
            assert!(names_a_failed_clean_up(&w), "{op:?}");
            let off = r.fs.snapshot();
            off.fail_nth(op.op, &filter, skip, std::io::ErrorKind::Other);
            let w = Writer::open(&config_on(&off, &r.clock, &r.dir, false)).unwrap();
            assert!(names_a_failed_clean_up(&w), "compaction off, {op:?}");
            w.shutdown().unwrap();
        } else {
            // Q-13121: it shows what the manifest names, and appends nothing.
            assert!(
                w.manifest.as_ref().is_none_or(|m| m.slot.is_none()),
                "{op:?}"
            );
            assert!(matches!(w.health(), Health::ReadOnly { .. }), "{op:?}");
        }
        let _ = w.shutdown();
        drop(w);
        fs.restart();
        fs.power_loss();
        config.env.reboot();
        let w = Writer::open(&config).unwrap();
        let m = w.manifest.as_ref().unwrap();
        assert!(m.hold.is_none(), "{op:?}: {:?}", m.hold);
        let s = slot(&w);
        let mut d = s.wait().unwrap();
        assert_eq!(d.appender().catalogue(), &catalogue, "{op:?}");
        assert_eq!(d.append(Body::Empty, 9).unwrap(), epoch + 1, "{op:?}");
        drop(d);
        let names: Vec<String> = fs
            .read_dir(&r.dir.join("data"))
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(names.is_empty(), "{op:?}: {names:?}");
        w.shutdown().unwrap();
    }
}

/// The two parsers' view of one record: epoch, type, generation and lost range.
type Seen = (u64, u8, u32, Option<kvik_log::manifest::LostRange>);

fn both_parsers(bytes: &[u8], store_id: &[u8; 16]) -> (Vec<Seen>, Vec<Seen>) {
    let log = read_manifest(bytes, store_id).unwrap();
    let files = read_image(bytes, store_id).unwrap();
    assert!(!files.is_corrupt() && !log.torn);
    let by_log = log
        .records
        .iter()
        .map(|r| (r.epoch, r.record_type, r.generation, r.lost.clone()))
        .collect();
    let by_files = files
        .records()
        .map(|r| {
            let lost = match &r.body {
                Body::LostRange(l) => Some(l.clone()),
                _ => None,
            };
            (r.epoch, r.body.record_type(), r.generation, lost)
        })
        .collect();
    (by_log, by_files)
}

#[test]
fn one_manifest_written_by_the_log_start_and_the_store_writer_with_a_residence_record_reads_alike_by_both_parsers()
 {
    super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig("two-writers", true);
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    emit(&w, id, 0, "W-ONE");
    r.clock.advance(SEAL + Duration::from_secs(1));
    emit(&w, id, 1, "W-NEXT");
    until("a segment sealed", || {
        r.clock.advance(Duration::from_millis(100));
        w.log().as_ref().unwrap().stats().sealed_segments > 0
    });
    emit(&w, id, 2, "W-TWO");
    emit(&w, id, 3, "W-THREE");
    w.shutdown().unwrap();
    drop(w);
    damage(&r.fs, &r.dir, b"W-TWO");
    let w = Writer::open(&r.config).unwrap();
    let store_id = w.store_id;
    let after_start = read_manifest(&manifest_bytes(&r.fs, &r.dir), &store_id).unwrap();
    assert_eq!(after_start.lost_ranges().count(), 1);
    let start_epoch = after_start.last_epoch();
    let mut reader = log_reader(&r.dir, &r.config.env).unwrap();
    assert_eq!(reader.lost_ranges().len(), 1);
    let sealed =
        r.fs.read_dir(&r.dir.join(LOG_DIR))
            .unwrap()
            .into_iter()
            .filter_map(|e| SegmentName::parse(&e.name).filter(|n| n.sealed))
            .next()
            .unwrap();
    let file = kvik_log::writer::describe_sealed(
        &*r.config.env.fs,
        &r.dir.join(LOG_DIR),
        &SegmentIdentity {
            store_id,
            generation: sealed.generation,
            file_id: sealed.file_id,
        },
    )
    .unwrap();
    let (first, last) = file.sequences.unwrap();
    until("the mark past the sealed segment", || {
        r.clock.advance(Duration::from_millis(100));
        synced(&w) >= (sealed.generation, last)
    });
    let desc = FileDescription {
        kind: kind::LOG_SEGMENT,
        class: FileClass::None,
        generation: sealed.generation,
        file_id: sealed.file_id,
        range: Some(((sealed.generation, first), (sealed.generation, last))),
        hash: file.sha256,
        inputs: Vec::new(),
    };
    let s = slot(&w);
    let mut d = s.wait().unwrap();
    let sealed_epoch = d.append(Body::Sealed(vec![desc.clone()]), 10).unwrap();
    assert_eq!(sealed_epoch, start_epoch + 1);
    let set_aside = SetAside::new(vec![]);
    let weeks = BTreeSet::new();
    let segs: Vec<_> = candidates(&*r.config.env.fs, &r.dir, &store_id)
        .unwrap()
        .into_iter()
        .filter(|c| c.file_id == sealed.file_id)
        .collect();
    let input = RunInput {
        fs: &*r.config.env.fs,
        dir: &r.dir,
        store_id,
        generation: sealed.generation,
        first_file_id: 1 << 40,
        run_id: None,
        created_at: 11,
        set_aside: &set_aside,
        weeks_merged: &weeks,
        registry: &|_| None,
    };
    let outputs = run(&input, &segs).unwrap();
    assert!(!outputs.is_empty());
    for o in &outputs {
        r.fs.rename(&o.path, &final_path(&r.dir, o.id.generation, o.id.file_id))
            .unwrap();
    }
    r.fs.sync_dir(&r.dir.join("data")).unwrap();
    let publish_epoch = d.append(record(&outputs), 12).unwrap();
    assert_eq!(publish_epoch, sealed_epoch + 1);
    let released_range = desc.range;
    let residence = Residence {
        segments: vec![desc],
        residence: RELEASED_NO_COPY,
    };
    let residence_epoch = d.append(residence.to_body(), 12).unwrap();
    assert_eq!(residence_epoch, publish_epoch + 1);
    drop(d);
    reader.refresh().unwrap();
    assert_eq!(reader.lost_ranges().len(), 1);
    assert_eq!(
        reader.released().map(|p| p.record),
        Some(residence_epoch),
        "the held manifest extends by the residence record"
    );

    emit(&w, id, 20, "W-FIVE");
    w.shutdown().unwrap();
    drop(w);
    damage(&r.fs, &r.dir, b"W-FIVE");
    let w = Writer::open(&r.config).unwrap();
    let bytes = manifest_bytes(&r.fs, &r.dir);
    let (by_log, by_files) = both_parsers(&bytes, &store_id);
    assert_eq!(by_log, by_files);
    let lost: Vec<&Seen> = by_log.iter().filter(|s| s.1 == RECORD_LOST_RANGE).collect();
    assert_eq!(lost.len(), 2);
    assert!(lost[0].0 < sealed_epoch && lost[1].0 > publish_epoch);
    let read = read_manifest(&bytes, &store_id).unwrap();
    assert!(listed_segments(&bytes, &read).contains(&(sealed.generation, sealed.file_id)));
    assert_eq!(
        released_segments(&bytes, &read),
        BTreeSet::from([(sealed.generation, sealed.file_id)])
    );
    let prefix = kvik_log::manifest::released_prefix(&bytes, &read).unwrap();
    let (_, last) = released_range.unwrap();
    assert_eq!(
        (prefix.through, prefix.record, prefix.unranged),
        (
            Some(kvik_log::writer::Position {
                generation: last.0,
                sequence: last.1
            }),
            residence_epoch,
            false
        )
    );
    assert_eq!(prefix.segments, released_segments(&bytes, &read));
    assert!(
        by_log
            .iter()
            .any(|s| s.0 == residence_epoch && s.1 == RECORD_RESIDENCE)
    );
    let named = slot(&w).wait().unwrap().appender().catalogue().clone();
    assert!(named.released().contains_key(&FileRef {
        kind: kind::LOG_SEGMENT,
        file_id: sealed.file_id
    }));
    for o in &outputs {
        let f = FileRef {
            kind: kind::COMPACTED,
            file_id: o.id.file_id,
        };
        assert!(named.file(f).is_some());
        assert!(
            r.fs.read(&final_path(&r.dir, o.id.generation, o.id.file_id))
                .is_some()
        );
    }
    let last = slot(&w).wait().unwrap().append(Body::Empty, 13).unwrap();
    assert_eq!(last, lost[1].0 + 1);
    w.shutdown().unwrap();
    drop(w);

    let mut reader = log_reader(&r.dir, &r.config.env).unwrap();
    reader.refresh().unwrap();
    let after = read_manifest(&manifest_bytes(&r.fs, &r.dir), &store_id).unwrap();
    assert_eq!(
        reader.lost_ranges(),
        after.lost_ranges().cloned().collect::<Vec<_>>().as_slice()
    );
    listing::LISTS.set(true);
}

#[test]
fn an_appender_that_refuses_a_record_as_a_version_fails_the_open() {
    let r = rig("appender-refuses", true);
    let w = Writer::open(&r.config).unwrap();
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    let path = r.dir.join(MANIFEST);
    let m = read_manifest(&r.fs.read(&path).unwrap(), &store_id).unwrap();
    let mut body = vec![0u8; 24];
    body[..8].copy_from_slice(&(m.last_epoch() + 1).to_le_bytes());
    body.extend_from_slice(&[7, 0, 4, 0, 0, 0, 0, 0]);
    let mut block = Vec::new();
    kvik_log::block::encode_block(kvik_log::manifest::RECORD_EMPTY, 0, &body, &mut block).unwrap();
    r.fs.poke(&path, m.valid_end as usize, &block);
    assert!(matches!(
        open(&r.fs, &r.dir, store_id),
        Err(OpenFailure::Unsupported)
    ));
}
