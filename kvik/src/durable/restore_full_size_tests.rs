//! A restore of 150,000 real sealed segments, more than one block's restore record lists (Q-292).

use std::time::Instant;

use kvik_backup::envelope::Envelope;
use kvik_backup::marker::{Marker, Summary};
use kvik_backup::uploaded::UploadedRecord;
use kvik_files::catalogue::Tier;
use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_files::record::{Body, Record};
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::batch::SegmentIdentity;
use kvik_log::body::IndexRecord;
use kvik_log::content::{BatchContent, Item};
use kvik_log::facts::{FactFlags, FactRow, Quality, Value as LogValue};
use kvik_log::reader::{LogReader, ReadEvent, ReaderConfig};
use kvik_log::segment::SegmentImage;
use kvik_log::writer::SystemClock;
use sha2::{Digest, Sha256};

use super::*;

const T0: i64 = 1_767_225_600_000_000_000;

fn sha(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

/// A sealed segment with one fact of `series` at `sequence`.
fn segment(id: SegmentIdentity, sequence: u64, series: u32, t: i64) -> Vec<u8> {
    let mut img = SegmentImage::create_ahead(id, t, 1 << 13).unwrap();
    img.take_into_use(sequence).unwrap();
    let content = BatchContent {
        first_sequence: sequence,
        received_at: t,
        items: vec![Item::Fact(FactRow {
            series_id: series,
            t,
            quality: Quality::Good,
            flags: FactFlags::default(),
            value: LogValue::F64((sequence as f64).to_bits()),
            changed_at: None,
        })],
    };
    img.append(&content.builder().unwrap(), t).unwrap();
    let end = img
        .write_seal_blocks(vec![IndexRecord {
            series_id: series,
            fact_count: 1,
            min_t: t,
            max_t: t,
        }])
        .unwrap();
    img.set_len(end);
    img.into_bytes()
}

/// The highest resident size since the last call, in MiB.
fn peak() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let _ = std::fs::write("/proc/self/clear_refs", "5");
    let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:"));
    line.and_then(|l| l.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        .unwrap_or(0)
        / 1024
}

/// Puts `n` segments in `sink`: those of a small real store, which define the series, then one fact each. One record
/// lists them all, and each has its copy-verified record.
fn fill(r: &Rig, sink: &MemSink, n: u64) -> SeriesId {
    let (a, _) = source(r, 1, 1);
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let store_id = read_descriptor(&*fs, Path::new(SRC)).unwrap().store_id;
    let (keys, env) = (Keys::new(store_id), ChunkedXChaCha::new(KEY, store_id));
    let put = |key: String, plain: &[u8]| {
        let sealed = env.seal(&key, plain).unwrap();
        sink.set(&key, &sealed);
        (sealed.len() as u64, sha(&sealed))
    };
    let store = r.fs.read(&Path::new(SRC).join(kvik_log::store::STORE));
    put(keys.store(), &store.unwrap());

    let Opened::Ready(app) = Appender::open(&*fs, Path::new(SRC), store_id, 0).unwrap() else {
        panic!("the source manifest does not open");
    };
    let mut files: Vec<(FileDescription, Vec<u8>)> = app
        .catalogue()
        .live()
        .filter(|e| e.description.kind == kind::LOG_SEGMENT)
        .map(|e| {
            let d = e.description.clone();
            let name = kvik_log::name::SegmentName {
                generation: d.generation,
                file_id: d.file_id,
                sealed: true,
            };
            let path = Path::new(SRC).join("log").join(name.to_string());
            (d, r.fs.read(&path).unwrap())
        })
        .collect();
    let last = files.last().unwrap().0.clone();
    let first = last.range.unwrap().1.1 + 1;
    for i in 0..n - files.len() as u64 {
        let (file_id, next) = (last.file_id + 1 + i, first + i);
        let id = SegmentIdentity {
            store_id,
            file_id,
            generation: 0,
        };
        let t = T0 + next as i64 * 1_000_000_000;
        let plain = segment(id, next, a.0, t);
        let d = FileDescription {
            kind: kind::LOG_SEGMENT,
            class: FileClass::None,
            generation: 0,
            file_id,
            range: Some(((0, next), (0, next))),
            hash: sha(&plain),
            inputs: Vec::new(),
        };
        files.push((d, plain));
    }
    let listed = Body::Sealed(files.iter().map(|(d, _)| d.clone()).collect());
    let copies = files.iter().map(|(d, plain)| {
        let (size, sha256) = put(keys.file(d, 0), plain);
        CopyVerified {
            file: d.clone(),
            tier: Tier::Deep,
            copy: DeepCopy {
                size,
                sha256,
                restatement: 0,
            },
        }
        .to_body()
    });
    let mut summary = Summary::default();
    for (epoch, body) in (1..).zip([Body::Empty, listed].into_iter().chain(copies)) {
        let u = UploadedRecord {
            previous: epoch - 1,
            record: Record::new(epoch, 0, T0, body),
        };
        put(keys.record(0, epoch), &u.encode().unwrap());
        summary.apply(&u.record);
    }
    let marker = Marker {
        generation: 0,
        sequence: 1,
        summary,
    };
    put(keys.marker(0, 1), &marker.encode());
    a
}

/// The facts of `series` in the log of `DST`, by a reader of the log alone, which passes over each segment once.
fn log_facts(r: &Rig, store_id: [u8; 16], series: SeriesId) -> Vec<(Position, Timestamp, Value)> {
    let mut reader = LogReader::open(ReaderConfig::new(
        DST,
        Arc::new(r.fs.clone()),
        Arc::new(SystemClock::default()),
        Some([2; 16]),
        store_id,
    ))
    .unwrap();
    let mut out = Vec::new();
    loop {
        let (update, more) = reader.refresh_some(10_000).unwrap();
        for e in update.events {
            let ReadEvent::Batch(b) = e else {
                panic!("{e:?}");
            };
            for (i, item) in (0..).zip(&b.content.items) {
                let Item::Fact(f) = item else { continue };
                let LogValue::F64(bits) = f.value else {
                    panic!("{f:?}");
                };
                if f.series_id == series.0 {
                    let position = Position {
                        generation: b.first.generation,
                        sequence: b.first.sequence + i,
                    };
                    out.push((position, Timestamp(f.t), Value::F64(f64::from_bits(bits))));
                }
            }
        }
        if !more {
            return out;
        }
    }
}

fn check(n: u64, parts: usize) {
    let mut began = Instant::now();
    let r = Rig::new();
    let sink = Arc::new(MemSink::new());
    let a = fill(&r, &sink, n);
    let mut say = |what: &str| {
        println!(
            "{what}: {:.1} s, peak {} MiB",
            began.elapsed().as_secs_f64(),
            peak()
        );
        began = Instant::now();
    };
    say("bucket made");
    let report = r
        .restore_report(DST, sink.clone(), RestoreMode::Full)
        .unwrap();
    say("restored");
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let store_id = report.store_id;
    let bytes =
        r.fs.read(&Path::new(DST).join(kvik_files::MANIFEST))
            .unwrap();
    let image = kvik_files::image::read(&bytes, &store_id).unwrap();
    let written = image
        .records()
        .filter(|x| x.body.record_type() == kvik_files::record::record_type::RESTORE);
    assert_eq!(written.count(), parts);

    let s = r.open(DST).unwrap();
    say("opened");
    let logged = log_facts(&r, store_id, a);
    say("read from the log");
    // The small store's one fact, then the one of each segment made.
    let made = &logged[1..];
    assert!(n - made.len() as u64 <= 4, "{} facts", logged.len());
    let first = report.restored_end.sequence - made.len() as u64 + 1;
    let time = |sequence: u64| Timestamp(T0 + sequence as i64 * 1_000_000_000);
    let expected = |sequence: u64| {
        let position = Position {
            generation: 0,
            sequence,
        };
        (position, time(sequence), Value::F64(sequence as f64))
    };
    for (sequence, f) in (first..).zip(made) {
        assert_eq!(*f, expected(sequence));
    }
    // By query a segment at a time, so all of a small store and three windows of a large one: the first segments, those
    // about the end of the first part and the last.
    let last = report.restored_end.sequence;
    let windows = match n {
        0..=1_000 => vec![(first, last)],
        _ => [first, 131_070.min(last) - 20, last - 39]
            .map(|w| (w, last.min(w + 39)))
            .to_vec(),
    };
    for (from, to) in windows {
        let facts = s.reader().facts(a, time(from)..time(to + 1), View::History);
        let facts = facts.unwrap().map(|f| f.unwrap());
        let facts: Vec<_> = facts.map(|f| (f.position, f.t, f.value)).collect();
        assert_eq!(facts, (from..=to).map(expected).collect::<Vec<_>>());
    }
    say("read by query");
    let id = block_on(s.define_series(gauge("site/c/power"))).unwrap();
    emit(&s, id, 1, 1.0);
    assert_eq!(history(&s, id)[0].position.generation, 1);
    shut(s);
    say("ingested and shut");
    drop(fs);

    // The restored generation is the source of the next restore. In a file system of its own: a directory sync of `MemFs`
    // walks the names changed and not synced in every directory.
    let to = Rig::new();
    let again = kvik_backup::restore::Restorer::new(
        sink,
        Box::new(|id| ChunkedXChaCha::new(KEY, id)),
        LocalStore {
            fs: Arc::new(to.fs.clone()),
            dir: "drill".into(),
        },
        plan::plan,
        Box::new(|| 0x5eed),
        config(PlanMode::Drill, None),
    );
    let end = block_on(restore_with(
        Box::new(again),
        "drill".into(),
        &to.env(),
        &ThreadPause,
    ));
    let end = end.unwrap();
    assert_eq!(
        (end.source_generation, end.restored_end),
        (1, report.restored_end)
    );
    say("drill of the restored generation");
}

#[test]
fn a_bucket_of_generated_segments_restores_and_reads_the_same_as_its_source() {
    check(300, 1);
}

#[test]
#[ignore = "150,000 segments take minutes and gigabytes; run in release"]
fn the_150000_segment_bucket_restores_and_reads_the_same_as_its_source() {
    let n = std::env::var("KVIK_SEGMENTS")
        .ok()
        .and_then(|n| n.parse().ok());
    let n = n.unwrap_or(150_000);
    check(n, if n > 131_070 { 2 } else { 1 });
}
