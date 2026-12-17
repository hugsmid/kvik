//! Premises P-2 and P-3 of the re-seal (self-repair design, Amendment 2, A2.7), over three segments a start sealed
//! over a recorded loss at the head, between two batches and at the tail: the describers, the log directory record
//! and `verify` take them, and a later start whose newest sealed segment lost its tail writes nothing.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kvik::Timestamp;
use kvik::env::{Env, ManualClock};
use kvik_log::batch::SegmentIdentity;
use kvik_log::content::Item;
use kvik_log::directory::catalogue::Describe;
use kvik_log::directory::logdir::SegmentRecord;
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::MemFs;
use kvik_log::manifest::{RECORD_LOST_RANGE, encode_record, read_manifest};
use kvik_log::mark::read_mark;
use kvik_log::name::SegmentName;
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::store::{NewStore, StoreDir};
use kvik_log::writer::{
    Call, IngestQueue, LogWriter, MarkSync, StartReport, WriterConfig, create_segment,
    describe_sealed, seal_segment_described,
};

const STORE_ID: [u8; 16] = [4; 16];
const T0: i64 = 1_767_225_600_000_000_000;

fn dir() -> PathBuf {
    PathBuf::from("store")
}

fn log_dir() -> PathBuf {
    dir().join("log")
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

fn open(fs: &MemFs, now: Duration) -> LogWriter {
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
    let w = LogWriter::open(store, cfg(), Some([1; 16]), now, T0 + now.as_nanos() as i64).unwrap();
    assert!(w.fault().is_none());
    w
}

fn seal_all(fs: &MemFs, w: &mut LogWriter, now: Duration) {
    for job in w.take_seal_jobs(now) {
        let r = seal_segment_described(fs, &job, &w.halt());
        w.seal_done(job, r, now);
    }
}

fn id(n: &SegmentName) -> SegmentIdentity {
    SegmentIdentity {
        store_id: STORE_ID,
        file_id: n.file_id,
        generation: n.generation,
    }
}

fn path(file_id: u64, sealed: bool) -> PathBuf {
    log_dir().join(
        SegmentName {
            generation: 0,
            file_id,
            sealed,
        }
        .to_string(),
    )
}

/// One fact per commit until the mark is in segment 4, the segments never sealed; then segment 1 loses its first
/// batch, 2 its second and 3 its last, each zero-filled (`zero`, the bytes a re-seal leaves) or with one byte of its
/// commit block flipped, and a start seals the three. Returns the file system, the lost positions of each and the
/// start's report.
fn sealed_over_losses(zero: bool) -> (MemFs, Vec<(u64, u64)>, StartReport, Duration) {
    sealed_over(zero, false)
}

/// As [`sealed_over_losses`]; with `tail_two`, segment 3 also loses the batch before its last, damaged the other way,
/// so its tail is held by two adjacent losses.
fn sealed_over(zero: bool, tail_two: bool) -> (MemFs, Vec<(u64, u64)>, StartReport, Duration) {
    let fs = MemFs::new();
    let mut now = Duration::ZERO;
    let mut w = open(&fs, now);
    let mut q = IngestQueue::new(cfg().ingest_queue, u64::MAX);
    for k in 0..400i64 {
        let item = Item::Fact(FactRow {
            series_id: 1,
            t: T0 + k,
            quality: Quality::Good,
            flags: FactFlags::default(),
            value: Value::F64(k as u64),
            changed_at: None,
        });
        q.push(Call::new(vec![item], cfg().call_limit()).unwrap())
            .unwrap();
        w.step(now, T0 + now.as_nanos() as i64, &mut q);
        if let Some(req) = w.segment_request(T0) {
            let r = create_segment(&fs, &req, &w.halt());
            w.segment_created(r);
        }
        now += Duration::from_millis(10);
        let m = read_mark(&fs.read(&log_dir().join("MARK")).unwrap(), &STORE_ID)
            .unwrap()
            .unwrap()
            .1;
        if m.file_id >= 4 {
            break;
        }
    }
    drop(w);
    let mut lost = Vec::new();
    for (file_id, pick) in [(1u64, 0usize), (2, 1), (3, usize::MAX)] {
        let p = path(file_id, false);
        let b = fs.read(&p).unwrap();
        let n = SegmentName::parse(&p.file_name().unwrap().to_string_lossy()).unwrap();
        let report = scan(&b, &id(&n), ScanLimit::End).unwrap();
        assert!(report.batches.len() >= 3, "segment {file_id}");
        let last = pick.min(report.batches.len() - 1);
        let mut damage = vec![(last, zero)];
        if tail_two && file_id == 3 {
            damage.push((last - 1, !zero));
        }
        for (k, zero) in damage {
            let v = &report.batches[k];
            lost.push((v.commit.first_sequence, v.commit.last_sequence));
            if zero {
                fs.poke(
                    &p,
                    v.offset as usize,
                    &vec![0; (v.end() - v.offset) as usize],
                );
            } else {
                let at = v.commit_offset() as usize + 16;
                fs.poke(&p, at, &[!b[at]]);
            }
        }
    }
    fs.restart();
    let mut w = open(&fs, now);
    let report = w.start_report().clone();
    seal_all(&fs, &mut w, now);
    drop(w);
    fs.restart();
    (fs, lost, report, now)
}

fn lost_ranges(fs: &MemFs) -> Vec<(u64, u64)> {
    read_manifest(&fs.read(&dir().join("MANIFEST")).unwrap(), &STORE_ID)
        .unwrap()
        .lost_ranges()
        .map(|l| (l.first.1, l.last.1))
        .collect()
}

#[test]
fn a_start_seals_each_segment_over_its_recorded_loss_in_the_start_s_form() {
    for zero in [false, true] {
        start_s_form(zero);
    }
}

fn start_s_form(zero: bool) {
    let (fs, lost, report, _) = sealed_over_losses(zero);
    assert_eq!(report.to_seal, vec![1, 2, 3]);
    let recorded = lost_ranges(&fs);
    for (k, &(a, z)) in lost.iter().enumerate() {
        assert!(
            recorded.iter().any(|&(f, l)| f <= a && z <= l),
            "segment {}: {a}..={z} in {recorded:?}",
            k + 1
        );
        let p = path(k as u64 + 1, true);
        let b = fs.read(&p).unwrap();
        let n = SegmentName::parse(&p.file_name().unwrap().to_string_lossy()).unwrap();
        let s = scan(&b, &id(&n), ScanLimit::End).unwrap();
        let t = s.seal.unwrap().trailer;
        match k {
            0 => assert!(z < t.first_sequence, "head: {t:?}"),
            1 => {
                assert!(t.first_sequence < a && z < t.last_sequence, "middle: {t:?}");
                assert_eq!(s.regions.len(), 1);
            }
            _ => assert!(t.last_sequence < a, "tail: {t:?}"),
        }
    }
}

#[test]
fn the_describers_and_the_log_directory_record_take_a_segment_a_start_sealed_over_a_loss() {
    for zero in [false, true] {
        describers_take(zero);
    }
}

fn describers_take(zero: bool) {
    let (fs, _, _, _) = sealed_over_losses(zero);
    for file_id in 1..=3u64 {
        let p = path(file_id, true);
        let n = SegmentName::parse(&p.file_name().unwrap().to_string_lossy()).unwrap();
        let b = fs.read(&p).unwrap();
        let t = scan(&b, &id(&n), ScanLimit::End)
            .unwrap()
            .seal
            .unwrap()
            .trailer;
        let d = describe_sealed(&fs, &log_dir(), &id(&n))
            .unwrap_or_else(|e| panic!("describe_sealed, segment {file_id}: {e}"));
        assert_eq!(d.sequences, Some((t.first_sequence, t.last_sequence)));
        assert_eq!(d.len, b.len() as u64);
        assert!(
            Describe::open(&fs, &p, &id(&n)).is_some(),
            "Describe::open, segment {file_id}"
        );
        let r = SegmentRecord::of_segment(&b, &id(&n))
            .unwrap_or_else(|| panic!("the log directory record, segment {file_id}"));
        assert_eq!(
            (r.first_sequence, r.last_sequence),
            (t.first_sequence, t.last_sequence)
        );
    }
}

/// `verify`'s rows for the three segments.
fn verify_rows(zero: bool) -> Vec<String> {
    let (fs, _, _, now) = sealed_over_losses(zero);
    let mut env = Env::test(ManualClock::new(Timestamp(T0 + now.as_nanos() as i64)));
    env.fs = Arc::new(fs);
    env.background_timers = false;
    let mut out = Vec::new();
    let args: Vec<String> = ["verify", "--no-lease", "--format", "jsonl"]
        .map(String::from)
        .to_vec();
    let _ = kvik_cli::run(&args, Some(dir()), env, &mut out);
    let out = String::from_utf8(out).unwrap();
    let mut rows = Vec::new();
    for file_id in 1..=3u64 {
        let rel = Path::new("log").join(
            SegmentName {
                generation: 0,
                file_id,
                sealed: true,
            }
            .to_string(),
        );
        let rel = rel.to_string_lossy().into_owned();
        let found: Vec<&str> = out.lines().filter(|l| l.contains(&rel)).collect();
        assert!(!found.is_empty(), "no row for {rel}:\n{out}");
        rows.extend(found.into_iter().map(String::from));
    }
    rows
}

#[test]
#[ignore = "Q-10931 verify-recorded-loss"]
fn verify_passes_a_segment_a_start_sealed_over_a_loss() {
    let failed: Vec<String> = [true, false]
        .into_iter()
        .flat_map(|zero| {
            verify_rows(zero)
                .into_iter()
                .filter(|r| !r.contains("\"result\":\"ok\""))
                .map(move |r| format!("zero {zero}: {r}"))
        })
        .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn a_start_whose_newest_sealed_segment_lost_its_tail_to_a_recorded_loss_writes_nothing() {
    for zero in [false, true] {
        writes_nothing(zero);
    }
}

fn writes_nothing(zero: bool) {
    let (fs, lost, _, now) = sealed_over_losses(zero);
    let manifest = fs.read(&dir().join("MANIFEST")).unwrap();
    let records = read_manifest(&manifest, &STORE_ID).unwrap().records.len();
    let mark = |fs: &MemFs| {
        read_mark(&fs.read(&log_dir().join("MARK")).unwrap(), &STORE_ID)
            .unwrap()
            .unwrap()
            .1
    };
    let before = mark(&fs);
    let w = open(&fs, now + Duration::from_secs(1));
    let report = w.start_report().clone();
    drop(w);
    assert!(report.entry.is_none(), "a recovery entry: {report:?}");
    assert!(
        report.losses.iter().all(|l| l.recorded),
        "a new loss: {report:?}"
    );
    let after = read_manifest(&fs.read(&dir().join("MANIFEST")).unwrap(), &STORE_ID).unwrap();
    assert_eq!(after.records.len(), records, "a manifest record");
    let m = mark(&fs);
    assert_eq!(m.stamp, before.stamp, "a reset point");
    assert_eq!(m.last_sequence, before.last_sequence);
    let tail = lost[2];
    assert!(
        lost_ranges(&fs)
            .iter()
            .any(|&(f, l)| f <= tail.0 && tail.1 <= l)
    );
}

/// P-3's second half (A2.3 item 8): the tail of segment 3, lost over two sequences, recorded as two adjacent records of
/// different identities. The next start writes one record extending the lowest over both, and still no recovery entry,
/// reset point or new loss.
#[test]
fn a_tail_held_by_two_adjacent_identities_gets_one_extending_record_and_no_new_loss() {
    for zero in [false, true] {
        let (fs, _, _, now) = sealed_over(zero, true);
        let path = dir().join("MANIFEST");
        let m = read_manifest(&fs.read(&path).unwrap(), &STORE_ID).unwrap();
        let tail = m.records.last().unwrap();
        let whole = tail
            .lost
            .clone()
            .expect("the tail's record is the manifest's last");
        assert!(whole.first.1 < whole.last.1, "{whole:?}");
        let mut low = whole.clone();
        low.last = low.first;
        let mut high = whole.clone();
        high.first = high.last;
        high.identity = high.last;
        let mut split = encode_record(
            RECORD_LOST_RANGE,
            tail.epoch,
            tail.generation,
            T0,
            Some(&low),
        );
        split.extend(encode_record(
            RECORD_LOST_RANGE,
            tail.epoch + 1,
            tail.generation,
            T0,
            Some(&high),
        ));
        fs.poke(&path, tail.offset as usize, &split);
        let before = read_manifest(&fs.read(&path).unwrap(), &STORE_ID).unwrap();
        assert_eq!(before.records.len(), m.records.len() + 1);
        let mark = |fs: &MemFs| {
            read_mark(&fs.read(&log_dir().join("MARK")).unwrap(), &STORE_ID)
                .unwrap()
                .unwrap()
                .1
        };
        let stamp = mark(&fs).stamp;
        let w = open(&fs, now + Duration::from_secs(1));
        let report = w.start_report().clone();
        drop(w);
        assert!(report.entry.is_none(), "a recovery entry: {report:?}");
        assert!(
            report.losses.iter().all(|l| l.recorded),
            "a new loss: {report:?}"
        );
        assert_eq!(mark(&fs).stamp, stamp, "a reset point");
        let after = read_manifest(&fs.read(&path).unwrap(), &STORE_ID).unwrap();
        let added: Vec<_> = after.records[before.records.len()..]
            .iter()
            .map(|r| r.lost.clone().unwrap())
            .collect();
        assert_eq!(added.len(), 1, "zero {zero}: {added:?}");
        let r = &added[0];
        assert!(r.extends, "{r:?}");
        assert_eq!(
            (r.identity, r.first, r.last),
            (low.identity, low.first, high.last)
        );
    }
}
