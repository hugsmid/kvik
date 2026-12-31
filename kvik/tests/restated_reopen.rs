//! A segment rebuilt in place and restated, re-opened from disk after a power loss: the manifest's fold describes the
//! bytes under the name, the seal is the file's own, and a start and a reader take it as an ordinary sealed segment
//! (self-repair Amendment 2, A2.4 R5 and R6; Q-11070).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kvik_files::appender::{Appender, Opened};
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::record::Body;
use kvik_log::batch::SegmentIdentity;
use kvik_log::content::Item;
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::{Fs, MemFs, OpenMode};
use kvik_log::manifest::{LossCause, LostRange};
use kvik_log::mark::read_mark;
use kvik_log::name::SegmentName;
use kvik_log::reader::{LogReader, ReadEvent, ReaderConfig};
use kvik_log::reseal::plan;
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::store::{NewStore, StoreDir};
use kvik_log::writer::{
    Call, IngestQueue, LogWriter, MarkSync, SystemClock, WriterConfig, create_segment,
    seal_segment_described,
};
use sha2::{Digest, Sha256};

const STORE_ID: [u8; 16] = [4; 16];
const T0: i64 = 1_767_225_600_000_000_000;
const ID: SegmentIdentity = SegmentIdentity {
    store_id: STORE_ID,
    file_id: 2,
    generation: 0,
};

fn dir() -> PathBuf {
    PathBuf::from("store")
}

fn cfg() -> WriterConfig {
    WriterConfig {
        mark_sync: MarkSync::EveryCommit,
        segment_size: 4096,
        max_batch_bytes: 1024,
        disk_critical: 0,
        disk_low_bytes: 0,
        relaxed_limits: true,
        ..WriterConfig::default()
    }
}

fn open(fs: &MemFs, boot: u8, now: Duration) -> LogWriter {
    let store = StoreDir::open(
        Arc::new(fs.clone()),
        &dir(),
        Some(&NewStore {
            store_id: STORE_ID,
            created_at: T0,
            site_zone: "Etc/UTC".into(),
            tzdata: "2026a".into(),
            software: "kvik test".into(),
        }),
    )
    .unwrap();
    let wall = T0 + now.as_nanos() as i64;
    let w = LogWriter::open(store, cfg(), Some([boot; 16]), now, wall).unwrap();
    assert!(w.fault().is_none());
    w
}

fn segment_2() -> PathBuf {
    dir().join("log").join(
        SegmentName {
            generation: 0,
            file_id: 2,
            sealed: true,
        }
        .to_string(),
    )
}

/// Point facts until the mark is in segment 4, then a start that seals segments 2 and 3.
fn sealed_store() -> (MemFs, Duration) {
    let fs = MemFs::new();
    let mut now = Duration::ZERO;
    let mut w = open(&fs, 1, now);
    let mut q = IngestQueue::new(cfg().ingest_queue, u64::MAX);
    for k in 1..400i64 {
        let fact = |t: i64| {
            Item::Fact(FactRow {
                series_id: 1,
                t,
                quality: Quality::Good,
                flags: FactFlags::default(),
                value: Value::F64(t as u64),
                changed_at: None,
            })
        };
        q.push(
            Call::new(
                vec![fact(T0 + 2 * k), fact(T0 + 2 * k + 1)],
                cfg().call_limit(),
            )
            .unwrap(),
        )
        .unwrap();
        w.step(now, T0 + now.as_nanos() as i64, &mut q);
        if let Some(req) = w.segment_request(T0) {
            let r = create_segment(&fs, &req, &w.halt());
            w.segment_created(r);
        }
        now += Duration::from_millis(10);
        let m = read_mark(&fs.read(&dir().join("log/MARK")).unwrap(), &STORE_ID)
            .unwrap()
            .unwrap()
            .1;
        if m.file_id >= 4 {
            break;
        }
    }
    drop(w);
    fs.restart();
    start(&fs, 1, now);
    (fs, now)
}

/// A start over `fs` on boot `boot` that seals what it finds unsealed and stops.
fn start(fs: &MemFs, boot: u8, now: Duration) {
    let mut w = open(fs, boot, now);
    for job in w.take_seal_jobs(now) {
        let r = seal_segment_described(fs, &job, &w.halt());
        w.seal_done(job, r, now);
    }
    assert!(w.fault().is_none());
}

/// The segment's description from its bytes: SHA-256 and the trailer's range.
fn describe(bytes: &[u8]) -> FileDescription {
    let t = scan(bytes, &ID, ScanLimit::End)
        .unwrap()
        .seal
        .unwrap()
        .trailer;
    FileDescription {
        kind: kind::LOG_SEGMENT,
        class: FileClass::None,
        generation: 0,
        file_id: 2,
        range: Some(((0, t.first_sequence), (0, t.last_sequence))),
        hash: Sha256::digest(bytes).into(),
        inputs: Vec::new(),
    }
}

fn appender(fs: &MemFs) -> Appender {
    match Appender::open(fs, &dir(), STORE_ID, 0).unwrap() {
        Opened::Ready(a) => *a,
        Opened::Corrupt(_) => panic!("corrupt"),
    }
}

/// Every batch a reader started now, on boot `boot`, gives, as `(file_id, first, last)`, and its lost ranges' identities.
type Read = (Vec<(u64, u64, u64)>, Vec<(u32, u64)>);

fn read(fs: &MemFs, boot: u8) -> Read {
    let mut rd = LogReader::open(ReaderConfig::new(
        dir().to_str().unwrap(),
        Arc::new(fs.clone()),
        Arc::new(SystemClock::default()),
        Some([boot; 16]),
        [9; 16],
    ))
    .unwrap();
    let mut out = Vec::new();
    for _ in 0..1_000 {
        let u = rd.refresh().unwrap();
        if u.events.is_empty() {
            break;
        }
        for e in u.events {
            match e {
                ReadEvent::Batch(b) => out.push((b.file_id, b.first.sequence, b.last.sequence)),
                other => panic!("{other:?}"),
            }
        }
    }
    let lost = rd.lost_ranges().iter().map(|l| l.identity).collect();
    (out, lost)
}

fn write_durably(fs: &MemFs, p: &Path, bytes: &[u8]) {
    let f = fs.open(p, OpenMode::CreateNew).unwrap();
    f.write_at(bytes, 0).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn a_restated_segment_reopened_from_disk_reads_through_the_reader_and_the_fold() {
    let (fs, now) = sealed_store();
    let sealed = fs.read(&segment_2()).unwrap();
    let (before, _) = read(&fs, 1);
    let batches: Vec<(u64, u64)> = scan(&sealed, &ID, ScanLimit::End)
        .unwrap()
        .batches
        .iter()
        .map(|b| (b.offset, b.end()))
        .collect();
    let (o, e) = *batches.last().unwrap();
    let (_, first, last) = *before
        .iter()
        .find(|b| {
            b.0 == 2
                && b.1
                    == before
                        .iter()
                        .filter(|b| b.0 == 2)
                        .map(|b| b.1)
                        .max()
                        .unwrap()
        })
        .unwrap();
    // The manifest lists segment 2; its last batch is lost and recorded (G1b's part), then zeroed on disk.
    let old = describe(&sealed);
    let mut a = appender(&fs);
    a.append(Body::Sealed(vec![old.clone()]), T0).unwrap();
    a.append(
        Body::LostRange(LostRange {
            positions: None,
            identity: (0, first),
            first: (0, first),
            last: (0, last),
            file_id: 2,
            offset: o,
            length: e - o,
            cause: LossCause::Corruption,
            boot_id: [1; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
        }),
        T0,
    )
    .unwrap();
    let mut damaged = sealed.clone();
    damaged[o as usize..e as usize].fill(0);
    fs.poke(&segment_2(), 0, &damaged);
    // R3 to R6: the plan's bytes written new, renamed over the name, then restated.
    let rebuilt = plan(&damaged, &ID, &HashMap::new())
        .unwrap()
        .bytes(&damaged);
    let tmp = segment_2().with_extension("copy.tmp");
    write_durably(&fs, &tmp, &rebuilt);
    fs.rename(&tmp, &segment_2()).unwrap();
    fs.sync_dir(&dir().join("log")).unwrap();
    let new = describe(&rebuilt);
    assert_eq!(
        new.range,
        Some(((0, old.range.unwrap().0.1), (0, first - 1)))
    );
    assert_eq!(a.restate(new.clone(), None, T0).unwrap(), 1);
    drop(a);
    fs.power_loss();
    fs.restart();

    // The fold, from the file on disk.
    let a = appender(&fs);
    let entry = a.catalogue().clone();
    let entry = entry
        .file(FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: 2,
        })
        .unwrap();
    assert_eq!((&entry.description, entry.restatement), (&new, 1));
    drop(a);
    // The bytes under the name are the described file, sealed whole by their own seal.
    let on_disk = fs.read(&segment_2()).unwrap();
    assert_eq!(
        <[u8; 32]>::from(Sha256::digest(&on_disk)),
        entry.description.hash
    );
    let report = scan(&on_disk, &ID, ScanLimit::End).unwrap();
    let seal = report.seal.as_ref().unwrap();
    assert!(seal.file_crc_matches(&on_disk));
    assert!(report.regions.is_empty(), "{:?}", report.regions);
    // A start on the next boot, then a reader: the same batches less the lost one, which reads as the recorded loss,
    // and the start's recovery entry (`spec.md` §3 Recovery rule 3).
    start(&fs, 2, now);
    let (after, lost) = read(&fs, 2);
    let mut want: Vec<_> = before
        .iter()
        .filter(|b| !(b.0 == 2 && b.1 == first))
        .copied()
        .collect();
    let entry = before.last().unwrap().2 + 1;
    want.push((4, entry, entry));
    assert_eq!(after, want);
    assert!(lost.contains(&(0, first)), "{lost:?}");
}
