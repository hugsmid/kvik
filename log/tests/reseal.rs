//! The re-seal's plan against the start's sealer (self-repair design, Amendment 2, IG-7): for a sealed segment and
//! damage, the plan's bytes are the file a start writes when it seals an unsealed segment holding the kept batches
//! at their offsets and zeros elsewhere.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kvik_log::batch::SegmentIdentity;
use kvik_log::body::{INDEX_HAS_ENTRIES, INDEX_HAS_LABELS};
use kvik_log::content::Item;
use kvik_log::entries::{
    Definition, Entry, IntervalLength, Kind, Label, LabelOp, Retention, Timing, Versioning,
};
use kvik_log::facts::{FactFlags, FactRow, Quality, Value, ValueType};
use kvik_log::fs::MemFs;
use kvik_log::header::HEADER_LEN;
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
    definition_of(2, Kind::Interval, intervals().remove(&2))
}

fn definition_of(id: u32, kind: Kind, interval: Option<IntervalLength>) -> Item {
    Item::from(Entry::Definition(Box::new(Definition {
        id,
        name: format!("s{id}"),
        kind,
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
        interval,
        retention: Retention::LongTerm,
        excess_precision: None,
        staleness_set: false,
    })))
}

fn label(id: u32) -> Item {
    Item::from(Entry::Label(Label {
        id,
        from: None,
        items: vec![("room".into(), LabelOp::Set("a".into()))],
    }))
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
/// series 2, defined first, and every seventh commit a new gauge's definition and another a label change, so segment
/// 2 holds both. The writer is dropped.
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
                if k % 7 == 5 {
                    vec![
                        definition_of(100 + k as u32, Kind::Gauge, None),
                        fact(1, T0 + k),
                    ]
                } else if k % 7 == 2 {
                    vec![label(1), fact(1, T0 + k)]
                } else if k % 3 == 0 {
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

fn flags(b: &[u8]) -> u16 {
    scan(b, &ID, ScanLimit::End)
        .unwrap()
        .seal
        .unwrap()
        .index
        .flatten()
        .unwrap()
        .flags
}

/// Segment 2 sealed by a start, then damaged as `shape` says for its batch count.
fn damaged(shape: impl Fn(usize) -> Vec<Damage>) -> Vec<u8> {
    let (fs, now) = unsealed();
    let sealed = start_seals(&fs, now);
    let batches: Vec<(u64, u64)> = scan(&sealed, &ID, ScanLimit::End)
        .unwrap()
        .batches
        .iter()
        .map(|b| (b.offset, b.end()))
        .collect();
    assert!(batches.len() >= 6, "{}", batches.len());
    let pick = |k: usize| batches[k.min(batches.len() - 1)];
    let mut n = sealed.clone();
    for d in shape(batches.len()) {
        match d {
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
    n
}

/// Damages segment 2, plans, and checks the plan against a start sealing the twin: the header and the kept batches
/// copied from the damaged file, zeros elsewhere (IG-7). Returns the re-sealed flags.
fn check(name: &str, shape: impl Fn(usize) -> Vec<Damage>) -> u16 {
    let n = damaged(shape);
    let p = plan(&n, &ID, &intervals()).unwrap();
    let rebuilt = p.bytes(&n);
    let (twin_fs, now) = unsealed();
    let open_len = twin_fs.read(&segment_2(false)).unwrap().len();
    let mut twin = vec![0u8; open_len];
    twin[..HEADER_LEN].copy_from_slice(&n[..HEADER_LEN]);
    for b in &p.batches {
        let r = b.offset as usize..b.end as usize;
        twin[r.clone()].copy_from_slice(&n[r]);
    }
    twin_fs.poke(&segment_2(false), 0, &twin);
    twin_fs.restart();
    let started = start_seals(&twin_fs, now);
    assert_eq!(rebuilt, started, "{name}");
    flags(&rebuilt)
}

type Shape = Box<dyn Fn(usize) -> Vec<Damage>>;

fn fixed(d: &[Damage]) -> impl Fn(usize) -> Vec<Damage> {
    let d = d.to_vec();
    move |_| d.clone()
}

/// Every batch but those `keep` names is lost, flipped or zeroed by turn.
fn lose_unless(keep: impl Fn(usize, usize) -> bool) -> impl Fn(usize) -> Vec<Damage> {
    move |n| {
        (0..n)
            .filter(|&k| !keep(k, n))
            .map(|k| {
                if k / 2 % 2 == 0 {
                    Damage::Flip(k)
                } else {
                    Damage::Zero(k)
                }
            })
            .collect()
    }
}

#[test]
fn the_rebuilt_seal_is_the_seal_a_start_writes() {
    use Damage::*;
    let mut flags_seen = vec![];
    for (name, d) in [
        ("none", vec![]),
        ("seal", vec![Seal]),
        ("flip 0", vec![Flip(0)]),
        ("zero 0", vec![Zero(0)]),
        ("flip 1", vec![Flip(1)]),
        ("zero 2", vec![Zero(2)]),
        ("flip last", vec![Flip(usize::MAX)]),
        ("zero last", vec![Zero(usize::MAX)]),
        ("three", vec![Flip(0), Zero(2), Flip(usize::MAX)]),
        ("zero 1 + seal", vec![Zero(1), Seal]),
        ("zero 0 + seal", vec![Zero(0), Seal]),
    ] {
        flags_seen.push((name, check(name, fixed(&d))));
    }
    assert_eq!(
        flags_seen[0].1,
        INDEX_HAS_ENTRIES | INDEX_HAS_LABELS,
        "segment 2 holds entries and label changes"
    );
    let shapes: Vec<(&str, Shape)> = vec![
        ("last two", Box::new(lose_unless(|k, n| k + 2 < n))),
        ("even lost", Box::new(lose_unless(|k, _| k % 2 == 1))),
        ("odd lost", Box::new(lose_unless(|k, _| k % 2 == 0))),
        ("only first", Box::new(lose_unless(|k, _| k == 0))),
        ("only middle", Box::new(lose_unless(|k, n| k == n / 2))),
        ("only last", Box::new(lose_unless(|k, n| k == n - 1))),
        ("first half", Box::new(|n| (0..n / 2).map(Zero).collect())),
    ];
    for (name, shape) in shapes {
        flags_seen.push((name, check(name, shape)));
    }
    let odd_seal = |n| {
        let mut d = lose_unless(|k, _| k % 2 == 0)(n);
        d.push(Seal);
        d
    };
    flags_seen.push(("odd lost + seal", check("odd lost + seal", odd_seal)));
    assert!(
        flags_seen.iter().any(|f| f.1 == 0),
        "some shape loses every entry: {flags_seen:?}"
    );
    assert!(
        flags_seen.iter().any(|f| f.1 == INDEX_HAS_ENTRIES),
        "some shape keeps an entry and loses every label change: {flags_seen:?}"
    );
}

/// P-5 (self-repair design, Amendment 2): the readers that match a found region against a recorded span's offsets
/// stay right across a re-seal, as every region the re-sealed file shows lies inside a region the damaged file
/// showed, which a start records as a span.
#[test]
fn every_region_of_a_resealed_file_lies_inside_a_region_of_the_damaged_file() {
    use Damage::*;
    let shapes: Vec<(&str, Shape)> = vec![
        ("zero 0", Box::new(fixed(&[Zero(0)]))),
        ("flip 1", Box::new(fixed(&[Flip(1)]))),
        ("zero last", Box::new(fixed(&[Zero(usize::MAX)]))),
        (
            "three",
            Box::new(fixed(&[Flip(0), Zero(2), Flip(usize::MAX)])),
        ),
        ("even lost", Box::new(lose_unless(|k, _| k % 2 == 1))),
        ("only middle", Box::new(lose_unless(|k, n| k == n / 2))),
        ("first half", Box::new(|n| (0..n / 2).map(Zero).collect())),
    ];
    let mut regions_seen = 0;
    for (name, shape) in shapes {
        let n = damaged(shape);
        let recorded: Vec<(u64, u64)> = scan(&n, &ID, ScanLimit::End)
            .unwrap()
            .regions
            .iter()
            .map(|r| (r.start, r.end))
            .collect();
        let rebuilt = plan(&n, &ID, &intervals()).unwrap().bytes(&n);
        for r in scan(&rebuilt, &ID, ScanLimit::End).unwrap().regions {
            regions_seen += 1;
            assert!(
                recorded.iter().any(|&(a, z)| a <= r.start && r.end <= z),
                "{name}: {r:?} outside {recorded:?}"
            );
        }
    }
    assert!(regions_seen > 0);
}
