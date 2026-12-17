//! The re-seal's plan against the start's sealer (self-repair design, Amendment 2, IG-7): for a sealed segment and
//! damage, the plan's bytes are the file a start writes when it seals an unsealed segment holding the kept batches
//! at their offsets and zeros elsewhere.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kvik_log::batch::SegmentIdentity;
use kvik_log::content::Item;
use kvik_log::entries::{Definition, Entry, IntervalLength, Kind, Retention, Timing, Versioning};
use kvik_log::facts::{FactFlags, FactRow, Quality, Value, ValueType};
use kvik_log::fs::MemFs;
use kvik_log::mark::read_mark;
use kvik_log::name::SegmentName;
use kvik_log::reseal::plan;
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::store::{NewStore, StoreDir};
use kvik_log::writer::{
    Call, IngestQueue, LogWriter, MarkSync, WriterConfig, create_segment, seal_segment_described,
};

const STORE_ID: [u8; 16] = [4; 16];
const T0: i64 = 1_767_225_600_000_000_000;
const LEN: i64 = 60_000_000_000;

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

fn intervals() -> HashMap<u32, IntervalLength> {
    HashMap::from([(
        2,
        IntervalLength::Fixed {
            length: LEN,
            phase: 0,
        },
    )])
}

fn definition() -> Item {
    Item::from(Entry::Definition(Box::new(Definition {
        id: 2,
        name: "s2".into(),
        kind: Kind::Interval,
        value_type: ValueType::F64,
        scale: None,
        unit: "u".into(),
        expected_interval: None,
        staleness: None,
        record_on_change: false,
        counter: None,
        lateness_bound: 1_000_000_000,
        state_names: vec![],
        versioning: Versioning::None,
        timing: Timing::Observed,
        interval: intervals().remove(&2),
        retention: Retention::LongTerm,
        excess_precision: None,
        staleness_set: false,
    })))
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

fn segment_2(sealed: bool) -> PathBuf {
    dir().join("log").join(
        SegmentName {
            generation: 0,
            file_id: 2,
            sealed,
        }
        .to_string(),
    )
}

const ID: SegmentIdentity = SegmentIdentity {
    store_id: STORE_ID,
    file_id: 2,
    generation: 0,
};

/// Commits until the mark is in segment 4, the segments never sealed: point facts of series 1 and interval facts of
/// series 2, defined first. The writer is dropped.
fn unsealed() -> (MemFs, Duration) {
    let fs = MemFs::new();
    let mut now = Duration::ZERO;
    let mut w = open(&fs, now);
    let mut q = IngestQueue::new(cfg().ingest_queue, u64::MAX);
    for k in 0..400i64 {
        let items = match k {
            0 => vec![definition()],
            _ => {
                let fact = |s: u32, t: i64| {
                    Item::Fact(FactRow {
                        series_id: s,
                        t,
                        quality: Quality::Good,
                        flags: FactFlags::default(),
                        value: Value::F64(t as u64),
                        changed_at: None,
                    })
                };
                if k % 3 == 0 {
                    vec![fact(2, T0 + k * LEN)]
                } else {
                    vec![fact(1, T0 + k), fact(1, T0 + k + 1)]
                }
            }
        };
        q.push(Call::new(items, cfg().call_limit()).unwrap())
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
    (fs, now)
}

/// A start over `fs`; returns segment 2 as it sealed it.
fn start_seals(fs: &MemFs, now: Duration) -> Vec<u8> {
    let mut w = open(fs, now);
    for job in w.take_seal_jobs(now) {
        let r = seal_segment_described(fs, &job, &w.halt());
        w.seal_done(job, r, now);
    }
    drop(w);
    fs.read(&segment_2(true)).expect("segment 2 sealed")
}

#[derive(Clone, Copy, Debug)]
enum Damage {
    Flip(usize),
    Zero(usize),
    Seal,
}

fn check(damage: &[Damage]) {
    let (fs, now) = unsealed();
    let sealed = start_seals(&fs, now);
    let batches: Vec<(u64, u64)> = scan(&sealed, &ID, ScanLimit::End)
        .unwrap()
        .batches
        .iter()
        .map(|b| (b.offset, b.end()))
        .collect();
    assert!(batches.len() >= 4, "{}", batches.len());
    let pick = |k: usize| batches[k.min(batches.len() - 1)];
    let mut n = sealed.clone();
    for d in damage {
        match *d {
            Damage::Flip(k) => {
                let (_, e) = pick(k);
                n[e as usize - 12] ^= 0x5a;
            }
            Damage::Zero(k) => {
                let (o, e) = pick(k);
                n[o as usize..e as usize].fill(0);
            }
            Damage::Seal => {
                let at = batches.last().unwrap().1 as usize + 20;
                n[at] ^= 0x5a;
            }
        }
    }
    let p = plan(&n, &ID, &intervals()).unwrap();
    let rebuilt = p.bytes(&n);
    let (twin_fs, now) = unsealed();
    let open_len = twin_fs.read(&segment_2(false)).unwrap().len();
    let mut twin = rebuilt[..p.end as usize].to_vec();
    twin.resize(open_len, 0);
    twin_fs.poke(&segment_2(false), 0, &twin);
    twin_fs.restart();
    let started = start_seals(&twin_fs, now);
    assert_eq!(rebuilt, started, "{damage:?}");
}

#[test]
fn the_rebuilt_seal_is_the_seal_a_start_writes() {
    for damage in [
        vec![],
        vec![Damage::Seal],
        vec![Damage::Flip(0)],
        vec![Damage::Zero(0)],
        vec![Damage::Flip(1)],
        vec![Damage::Zero(2)],
        vec![Damage::Flip(usize::MAX)],
        vec![Damage::Zero(usize::MAX)],
        vec![Damage::Flip(0), Damage::Zero(2), Damage::Flip(usize::MAX)],
        vec![Damage::Zero(1), Damage::Seal],
    ] {
        check(&damage);
    }
}
