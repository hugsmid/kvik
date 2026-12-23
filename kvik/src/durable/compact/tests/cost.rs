//! What a run over one default-size segment costs in CPU time, on a synthetic segment of a sensor mix: 235 series
//! at 1 to 10 s, about 1 % of the gauge readings late and about 1 % revised. The segment is built once per directory
//! and the outputs stay there, so two builds can be compared on the same file with `sha256sum`:
//!
//! `KVIK_COST_DIR=<dir> cargo test --release -p kvik --lib one_default_segments_run_cost -- --ignored --nocapture`

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kvik_log::batch::SegmentIdentity;
use kvik_log::body::IndexRecord;
use kvik_log::content::{BatchContent, Item};
use kvik_log::entries::{CounterRules, Entry, Kind};
use kvik_log::facts::{Value, ValueType};
use kvik_log::name::SegmentName;
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::segment::SegmentImage;
use kvik_log::setaside::SetAside;
use kvik_log::store::LOG_DIR;

use super::super::plan::Candidate;
use super::super::run::MINIMAL_MEMORY;
use super::super::task::RunTask;
use super::{DAY, STORE, TestBatch, batch, gauge, input, put_segment, reading, seal};

const NS: i64 = 1_000_000_000;
const BATCHES: i64 = 33_173;
/// 06:00 on a day, so the segment's nine hours lie in one daily period.
const START: i64 = 20_600 * DAY + 6 * 3_600 * NS;
const GAUGES: u32 = 200;
const COUNTERS: u32 = 20;
const STATES: u32 = 10;
const TEXTS: u32 = 5;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) % n
    }
}

fn late(item: Item) -> Item {
    match item {
        Item::Fact(mut f) => {
            f.flags.late = true;
            Item::Fact(f)
        }
        e => e,
    }
}

fn definitions() -> Vec<Item> {
    (1..=GAUGES + COUNTERS + STATES + TEXTS)
        .map(|id| {
            let (tag, kind, value_type) = match id {
                _ if id <= GAUGES => ("g", Kind::Gauge, ValueType::F64),
                _ if id <= GAUGES + COUNTERS => ("c", Kind::Counter, ValueType::F64),
                _ if id <= GAUGES + COUNTERS + STATES => ("s", Kind::State, ValueType::State),
                _ => ("t", Kind::Text, ValueType::Text),
            };
            let mut d = gauge(&format!("site/{tag}{id}/value"));
            (d.id, d.kind, d.value_type) = (id, kind, value_type);
            if kind == Kind::Counter {
                d.counter = Some(CounterRules {
                    wrap_at: None,
                    reset_ceiling_ppm: 0,
                });
            }
            if kind == Kind::State {
                d.state_names = ["off", "idle", "on", "fault"].map(String::from).to_vec();
            }
            Item::Entry(Box::new(Entry::Definition(Box::new(d))))
        })
        .collect()
}

/// A batch a second; the first also carries every series' definition.
fn batches() -> Vec<TestBatch> {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut gauges: Vec<i64> = (0..GAUGES).map(|i| 2_000 + 37 * i64::from(i)).collect();
    let mut counters = [0i64; COUNTERS as usize];
    let mut states = [0u16; STATES as usize];
    let mut held: BTreeMap<i64, Vec<Item>> = BTreeMap::new();
    let mut first = 1;
    let mut out = Vec::new();
    for s in 0..BATCHES {
        let now = START + s * NS;
        let mut items = if s == 0 { definitions() } else { Vec::new() };
        items.extend(held.remove(&s).unwrap_or_default());
        for (i, units) in gauges.iter_mut().enumerate() {
            if (s + i as i64) % [1, 2, 5, 10][i % 4] != 0 {
                continue;
            }
            *units += rng.below(3) as i64 - 1;
            let jitter = (i as i64 % 2) * rng.below(20) as i64 * 1_000_000;
            let t = now - (i as i64 * 4_567_891) % 900_000_000 - jitter;
            let step = [0.01, 0.1, 0.5, 1.0][(i / 4) % 4];
            let at = |v: f64| reading(i as u32 + 1, t, Value::F64(v.to_bits()));
            let v = *units as f64 * step;
            match rng.below(100) {
                0 => {
                    let due = s + 400 + rng.below(600) as i64;
                    held.entry(due).or_default().push(late(at(v)));
                }
                1 => {
                    let due = s + 20 + rng.below(100) as i64;
                    held.entry(due).or_default().push(at(v + step));
                    items.push(at(v));
                }
                _ => items.push(at(v)),
            }
        }
        for (i, units) in counters.iter_mut().enumerate() {
            if (s + i as i64) % 10 == 0 {
                *units += rng.below(5) as i64;
                let v = Value::F64((*units as f64 / 1_000.0).to_bits());
                items.push(reading(GAUGES + 1 + i as u32, now, v));
            }
        }
        for (i, state) in states.iter_mut().enumerate() {
            if rng.below(120) == 0 {
                *state = (*state + 1 + rng.below(3) as u16) % 4;
                let id = GAUGES + COUNTERS + 1 + i as u32;
                items.push(reading(id, now, Value::State(*state)));
            }
        }
        for i in 0..TEXTS {
            if rng.below(300) == 0 {
                let word = ["low", "normal", "away", "boost"][rng.below(4) as usize];
                let text = Value::Text(format!("{word} {}", rng.below(100)));
                items.push(reading(GAUGES + COUNTERS + STATES + 1 + i, now, text));
            }
        }
        let n = items.len() as u64;
        out.push(batch(first, now, items));
        first += n;
    }
    out
}

/// The sealed segment of [`batches`]; [`super::segment_bytes`] stops at 4 MiB.
fn built() -> Vec<u8> {
    let id = SegmentIdentity {
        store_id: STORE,
        file_id: 1,
        generation: 0,
    };
    let batches = batches();
    let mut img = SegmentImage::create_ahead(id, 1, 128 << 20).unwrap();
    img.take_into_use(batches[0].first).unwrap();
    let mut index: BTreeMap<u32, IndexRecord> = BTreeMap::new();
    for b in batches {
        for item in &b.items {
            if let Item::Fact(f) = item {
                let r = index.entry(f.series_id).or_insert(IndexRecord {
                    series_id: f.series_id,
                    fact_count: 0,
                    min_t: f.t,
                    max_t: f.t,
                });
                r.fact_count += 1;
                r.min_t = r.min_t.min(f.t);
                r.max_t = r.max_t.max(f.t);
            }
        }
        let content = BatchContent {
            first_sequence: b.first,
            received_at: b.received_at,
            items: b.items,
        };
        img.append(&content.builder().unwrap(), b.commit_time)
            .unwrap();
    }
    seal(img, index.into_values().collect())
}

/// The directory's segment, built if it is not there yet.
fn segment(dir: &Path) -> Candidate {
    let name = SegmentName {
        generation: 0,
        file_id: 1,
        sealed: true,
    };
    std::fs::create_dir_all(dir.join(LOG_DIR)).unwrap();
    let bytes = std::fs::read(dir.join(LOG_DIR).join(name.to_string())).unwrap_or_else(|_| built());
    let id = SegmentIdentity {
        store_id: STORE,
        file_id: 1,
        generation: 0,
    };
    let report = scan(&bytes, &id, ScanLimit::End).unwrap();
    let index = report.seal.as_ref().unwrap().index.clone().flatten();
    let index = index.unwrap().records;
    println!(
        "segment: {} bytes, {} batches, {} facts, {} series",
        bytes.len(),
        report.batches.len(),
        index.iter().map(|r| u64::from(r.fact_count)).sum::<u64>(),
        index.len()
    );
    put_segment(dir, 0, 1, &bytes)
}

/// This thread's CPU time (user and system), in clock ticks of 10 ms.
fn cpu() -> Duration {
    let s = std::fs::read_to_string("/proc/thread-self/stat").expect("a Linux /proc");
    let rest = s.rsplit_once(')').map_or("", |r| r.1);
    let ticks: u64 = rest
        .split_whitespace()
        .skip(11)
        .take(2)
        .map(|f| f.parse::<u64>().unwrap())
        .sum();
    Duration::from_millis(ticks * 10)
}

#[test]
#[ignore = "a measurement: run alone, in release (see the module's documentation)"]
fn one_default_segments_run_cost() {
    let dir = PathBuf::from(std::env::var("KVIK_COST_DIR").expect("KVIK_COST_DIR"));
    let candidate = segment(&dir);
    let set_aside = SetAside::new(vec![]);
    let weeks = BTreeSet::new();
    let mut task = RunTask::new(
        input(&dir, &set_aside, &weeks),
        vec![candidate],
        MINIMAL_MEMORY,
    );
    let mut stages: BTreeMap<&'static str, Duration> = BTreeMap::new();
    let (mut steps, mut passes) = (0u64, 0u64);
    let (wall, began) = (Instant::now(), cpu());
    let (mut stage, mut since) = (task.stage(), began);
    loop {
        let ended = task.step_run();
        steps += 1;
        let now = task.stage();
        if now != stage {
            let at = cpu();
            *stages.entry(stage).or_default() += at - since;
            passes += u64::from(now == "collect");
            (stage, since) = (now, at);
        }
        if ended {
            break;
        }
    }
    let total = cpu() - began;
    println!(
        "run: {:.2} s CPU, {:.2} s wall, {steps} steps, {passes} passes, peak {} bytes",
        total.as_secs_f64(),
        wall.elapsed().as_secs_f64(),
        task.peak()
    );
    for (stage, d) in stages {
        println!("  {stage}: {:.2} s CPU", d.as_secs_f64());
    }
    for o in task.outcome().unwrap().unwrap() {
        println!("output: {}", o.path.strip_prefix(&dir).unwrap().display());
    }
}
