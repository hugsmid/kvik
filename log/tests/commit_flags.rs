//! Commit block flags this version does not read (`format.md` A.7, Q-4140, Q-12976): a version refusal in every scan,
//! at a start and in a reader, with the store left as it was.

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kvik_log::batch::SegmentIdentity;
use kvik_log::content::Item;
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::MemFs;
use kvik_log::name::SegmentName;
use kvik_log::reader::{LogReader, ReaderConfig, ReaderError};
use kvik_log::scan::{ScanLimit, Tail, legacy, scan};
use kvik_log::store::{NewStore, StoreDir, StoreError};
use kvik_log::writer::{
    Call, CallSource as _, Clock, IngestQueue, LogWriter, OpenError, WriterConfig, create_segment,
};
use kvik_log::{Element, FormatError};
use support::*;

const BOOT: [u8; 16] = [3; 16];

/// `three_batches` with `flags` in the second batch's commit block, and that block's offset.
fn flagged(flags: u32) -> (Vec<u8>, u64) {
    let (mut s, offsets) = segment(ID, 2_048, 1, &three_batches());
    let (from, to) = (offsets[1] as usize, offsets[2] as usize);
    set_commit_flags(&mut s.bytes_mut()[from..to], flags);
    (s.into_bytes(), offsets[2] - 64)
}

fn refusal(offset: u64, flags: u32) -> Result<usize, FormatError> {
    Err(FormatError::Unsupported {
        offset,
        element: Element::CommitFlags(flags),
    })
}

fn batches(bytes: &[u8], limit: ScanLimit) -> Result<usize, FormatError> {
    let reference = legacy::scan(bytes, &ID, limit).0.map(|r| r.batches.len());
    let bounded = scan(bytes, &ID, limit).map(|r| r.batches.len());
    assert_eq!(bounded, reference, "the bounded and the reference scan");
    bounded
}

#[test]
fn an_undefined_commit_flag_is_a_version_refusal() {
    let (bytes, commit_at) = flagged(0x8000_0002);
    let start = u64::from_le_bytes(bytes[commit_at as usize + 48..][..8].try_into().unwrap());
    for limit in [ScanLimit::End, ScanLimit::Mark(commit_at + 64)] {
        assert_eq!(batches(&bytes, limit), refusal(commit_at, 0x8000_0002));
    }
    // Above the mark it is never looked at.
    let first_end = commit_at - start;
    assert_eq!(batches(&bytes, ScanLimit::Mark(first_end)), Ok(1));
}

#[test]
fn every_commit_flag_bit_is_refused() {
    assert_eq!(batches(&flagged(0).0, ScanLimit::End), Ok(3));
    for bit in 0..32 {
        let (bytes, commit_at) = flagged(1 << bit);
        assert_eq!(
            batches(&bytes, ScanLimit::End),
            refusal(commit_at, 1 << bit),
            "bit {bit}"
        );
    }
}

#[test]
fn a_flagged_commit_reached_from_a_valid_position_is_refused_before_its_batch_is_judged() {
    // `block_count`, then `batch_bytes`.
    for field in [4, 32] {
        let (mut bytes, commit_at) = flagged(1);
        let c = commit_at as usize;
        bytes[c + 16 + field] ^= 8;
        set_commit_flags(&mut bytes[..c + 64], 1);
        assert_eq!(batches(&bytes, ScanLimit::End), refusal(commit_at, 1));
    }
}

#[test]
fn a_flagged_commit_at_a_resync_candidate_is_refused_only_when_its_batch_is_complete() {
    let (mut bytes, commit_at) = flagged(1);
    bytes[70] ^= 1;
    assert_eq!(batches(&bytes, ScanLimit::End), refusal(commit_at, 1));

    // The same commit block naming one block more than its batch has: no batch, and the third batch is kept.
    let c = commit_at as usize;
    bytes[c + 16 + 4] += 1;
    set_commit_flags(&mut bytes[..c + 64], 1);
    assert_eq!(batches(&bytes, ScanLimit::End), Ok(1));
    let r = scan(&bytes, &ID, ScanLimit::End).unwrap();
    assert_eq!(r.batches[0].commit.last_sequence, 5);
    assert!(!matches!(r.tail, Some(Tail::Torn { .. })));
}

#[derive(Debug)]
struct Fixed;

impl Clock for Fixed {
    fn monotonic(&self) -> Duration {
        Duration::from_secs(1)
    }
    fn wall(&self) -> i64 {
        T0
    }
}

fn dir() -> PathBuf {
    PathBuf::from("store")
}

fn cfg() -> WriterConfig {
    WriterConfig {
        segment_size: 16 << 10,
        max_batch_bytes: 4 << 10,
        disk_critical: 0,
        disk_low_bytes: 0,
        relaxed_limits: true,
        ..WriterConfig::default()
    }
}

fn open(fs: &MemFs, boot: [u8; 16]) -> Result<LogWriter, OpenError> {
    let new = NewStore {
        store_id: STORE,
        created_at: T0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "kvik test".into(),
    };
    let store = StoreDir::open(Arc::new(fs.clone()), &dir(), Some(&new))?;
    LogWriter::open(store, cfg(), Some(boot), Duration::ZERO, T0)
}

/// A store whose writer took three batches and stopped, killed or shut down, and its unsealed segment in use.
fn store(clean: bool) -> (MemFs, PathBuf) {
    let fs = MemFs::new();
    let mut w = open(&fs, BOOT).unwrap();
    let mut q = IngestQueue::new(cfg().ingest_queue, u64::MAX);
    let mut now = Duration::ZERO;
    for k in 0..3 {
        let fact = Item::Fact(FactRow {
            series_id: 1,
            t: T0 + k,
            quality: Quality::Good,
            flags: FactFlags::default(),
            value: Value::F64(k as u64),
            changed_at: None,
        });
        q.push(Call::new(vec![fact], cfg().call_limit()).unwrap())
            .unwrap();
        for _ in 0..100 {
            if q.is_empty() {
                break;
            }
            if let Some(req) = w.segment_request(T0) {
                let r = create_segment(&fs, &req, &w.halt());
                w.segment_created(r);
            }
            w.step(now, T0, &mut q);
            now += Duration::from_millis(10);
        }
        assert!(q.is_empty());
    }
    if clean {
        w.shutdown(now).unwrap();
    }
    drop(w);
    fs.restart();
    let seg = fs
        .paths()
        .into_iter()
        .find(|p| {
            let n = p.file_name().and_then(|n| SegmentName::parse(n.to_str()?));
            n.is_some_and(|n| n.file_id == 1 && !n.sealed)
        })
        .unwrap();
    (fs, seg)
}

/// Sets `flags` in the commit block of the `k`th batch of the segment at `seg`; returns the block's offset.
fn flag_batch(fs: &MemFs, seg: &Path, k: usize, flags: u32) -> u64 {
    let mut bytes = fs.read(seg).unwrap();
    let id = SegmentIdentity {
        store_id: STORE,
        file_id: 1,
        generation: 0,
    };
    let (at, end) = {
        let r = scan(&bytes, &id, ScanLimit::End).unwrap();
        assert_eq!(r.batches.len(), 3);
        (r.batches[k].commit_offset(), r.batches[k].end() as usize)
    };
    set_commit_flags(&mut bytes[..end], flags);
    fs.poke(seg, at as usize, &bytes[at as usize..end]);
    at
}

/// Every file's bytes, except the lock's and the leases'.
fn files(fs: &MemFs) -> BTreeMap<PathBuf, Vec<u8>> {
    let paths = fs.paths().into_iter();
    paths
        .filter(|p| !p.ends_with("LOCK") && p.extension().is_none_or(|e| e != "lease"))
        .filter_map(|p| Some((p.clone(), fs.read(&p)?)))
        .collect()
}

#[test]
fn a_start_refuses_a_flagged_batch_and_leaves_every_file_unchanged() {
    for (clean, boot, k, flags) in [
        (false, BOOT, 2, 1),
        (false, BOOT, 2, 1 << 31),
        (false, [9; 16], 2, 1),
        (true, BOOT, 2, 1),
        (true, [9; 16], 0, 4),
    ] {
        let case = format!(
            "clean {clean}, boot {}, batch {k}, flags {flags:#x}",
            boot[0]
        );
        let (fs, seg) = store(clean);
        let at = flag_batch(&fs, &seg, k, flags);
        let before = files(&fs);
        match open(&fs, boot).err() {
            Some(OpenError::Store(StoreError::Unsupported { file, error })) => {
                assert!(seg.ends_with(&file), "{case}: {}", file.display());
                assert_eq!(Err(error), refusal(at, flags), "{case}");
            }
            other => panic!("{case}: {other:?}"),
        }
        assert!(files(&fs) == before, "{case}: a file changed");
    }
}

#[test]
fn a_reader_refuses_a_segment_holding_a_flagged_batch() {
    let (fs, seg) = store(true);
    let at = flag_batch(&fs, &seg, 1, 1);
    let before = files(&fs);
    let c = ReaderConfig::new(
        dir(),
        Arc::new(fs.clone()),
        Arc::new(Fixed),
        Some(BOOT),
        [7; 16],
    );
    match LogReader::open(c).unwrap().refresh() {
        Err(ReaderError::Unsupported { path, error }) => {
            assert!(path.ends_with(seg.file_name().unwrap()));
            assert_eq!(Err(error), refusal(at, 1));
        }
        other => panic!("{other:?}"),
    }
    assert!(files(&fs) == before, "a file changed");
}
