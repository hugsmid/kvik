//! Makes a store to keep under `tests/kept` (`docs/format.md` A.3; Q-13277), in a directory that must not exist:
//! `cargo run -p kvik-cli --example keep_store -- cli/tests/kept/v1-<year>-<month>`. No test runs it.

#[path = "../tests/kept_support/mod.rs"]
mod kept_support;

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use kept_support::*;
use kvik::env::{Env, Fs, ManualClock, MemFs};
use kvik::{
    ChangedAtKind, CompactionConfig, IntervalLength, Kind, Quality, Reader, ReaderConfig, Reading,
    Select, SeriesId, SeriesSpec, Span, Start, StateValues, Store, StoreConfig, Timestamp, Value,
    ValueType, ZoneName,
};

/// Rounds of readings are an hour apart.
const STEP: i64 = 3_600;
/// Rounds of readings: four days, then the last ones, which stay in the segment in use.
const ROUNDS: i64 = DAYS * 86_400 / STEP;
const LAST: i64 = 15;
/// Deliveries confirmed of those of the first third.
const CONFIRMED: usize = 12;

fn main() {
    let to = std::env::args()
        .nth(1)
        .expect("usage: keep_store <new directory>");
    let to = Path::new(&to);
    assert!(!to.exists(), "{} exists", to.display());
    let clock = ManualClock::new(T0);
    let fs = MemFs::new();
    let store = make(&fs, &clock);
    let until = clock.wall();
    let facts = dump(&store.reader(), until);
    let image = quiet_image(&fs, &clock);
    let copy = image.load();
    let config = ReaderConfig::new(DIR).env(env(&copy, &clock, 1 << 40));
    let seen = dump(&Reader::open(config).unwrap(), until);
    assert!(seen == facts, "a reader of the image reads other facts");
    drop(store);

    let list = image.list();
    for (name, f) in &image.files {
        let path = to.join("store").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &f.bytes).unwrap();
    }
    std::fs::write(to.join("FILES"), &list).unwrap();
    std::fs::write(to.join("facts.txt"), &facts).unwrap();
    println!("until {}", until.0);
    println!("FILES {}", sha256(list.as_bytes()));
    println!("facts.txt {}", sha256(facts.as_bytes()));
}

fn config(env: &Env, zone: &str) -> StoreConfig {
    let mut c = StoreConfig::new(DIR, zone)
        .create_if_missing(true)
        .compaction(CompactionConfig::default().enabled(true).run_bytes(1))
        .env(env.clone());
    c.log.segment_size = 16 << 20;
    c.log.release_after = None;
    c
}

fn sealed(fs: &MemFs) -> usize {
    fs.read_dir(&Path::new(DIR).join("log"))
        .unwrap()
        .iter()
        .filter(|e| e.name.ends_with(".kvl"))
        .count()
}

/// The store, open: three sealed and compacted segments, then a restart and readings in the segment in use.
fn make(fs: &MemFs, clock: &ManualClock) -> Store {
    let env = env(fs, clock, 1);
    let mut c = config(&env, FIRST_ZONE);
    c.log.seal_interval = Duration::from_secs(1);
    let store = block_on(Store::open(c)).unwrap();
    let ids = define(&store);
    block_on(store.alias(ids[0], ALIAS)).unwrap();
    let mut consumer = block_on(store.consumer(CONSUMER, Start::Now, Select::None)).unwrap();
    block_on(consumer.route(funnel(ids[3]))).unwrap();
    block_on(consumer.watch(GATE, gate(ids[0]))).unwrap();
    let third = ROUNDS / 3;
    for part in 0..3 {
        if part == 2 {
            let zone = ZoneName::new(ZONE);
            block_on(store.set_site_zone(&zone, clock.wall())).unwrap();
        }
        emit(&store, clock, &ids, part * third..(part + 1) * third);
        let deadline = Instant::now() + Duration::from_secs(60);
        while sealed(fs) <= part as usize {
            assert!(Instant::now() < deadline, "no sealed segment");
            thread::sleep(Duration::from_millis(50));
            store.tick().unwrap();
        }
        if part == 0 {
            for _ in 0..CONFIRMED {
                let d = consumer.try_next().unwrap().expect("a delivery");
                block_on(consumer.confirm(d.id)).unwrap();
            }
        }
        store.settle().unwrap();
    }
    drop(consumer);
    block_on(store.shutdown()).unwrap();
    drop(store);

    let mut c = config(&env, ZONE);
    c.log.seal_interval = Duration::from_secs(3_600);
    let store = block_on(Store::open(c)).unwrap();
    emit(&store, clock, &ids, ROUNDS..ROUNDS + LAST);
    store.settle().unwrap();
    store
}

fn define(store: &Store) -> Vec<SeriesId> {
    let f64 = ValueType::F64;
    let named = ["off", "low", "high"].map(String::from).to_vec();
    let length = IntervalLength::Fixed {
        d: Duration::from_secs(STEP as u64),
        phase: Duration::ZERO,
    };
    let specs = [
        (Kind::Gauge { value: f64 }, "°C"),
        (Kind::Counter { value: f64 }, "kWh"),
        (Kind::Gauge { value: f64 }, "m"),
        (
            Kind::State {
                values: StateValues::Bool,
            },
            "",
        ),
        (
            Kind::State {
                values: StateValues::Named(named),
            },
            "",
        ),
        (Kind::Text, ""),
        (Kind::Interval { value: f64, length }, "kWh"),
        (Kind::Gauge { value: f64 }, "W"),
    ];
    NAMES
        .into_iter()
        .zip(specs)
        .map(|(name, (kind, unit))| {
            let mut s =
                SeriesSpec::new(name, kind, unit).lateness_bound(Duration::from_secs(30 * 86_400));
            if name == REVISED {
                s = s.versioned(ChangedAtKind::Version);
            }
            block_on(store.define_series(s)).unwrap()
        })
        .collect()
}

fn at(k: i64) -> Timestamp {
    T0 + Span::from_secs(k * STEP)
}

/// A call a round of eight series, and in every eighth round corrections of the round before.
fn emit(store: &Store, clock: &ManualClock, ids: &[SeriesId], rounds: std::ops::Range<i64>) {
    for k in rounds {
        let t = at(k);
        let mut b = vec![
            Reading::new(ids[0], t, Value::F64(18.0 + (k % 23) as f64 / 4.0)),
            Reading::new(ids[1], t, Value::F64(k as f64 * 1.5)),
            Reading::new(ids[2], t, Value::F64((100 + k) as f64 * 0.03)),
            Reading::new(ids[3], t, Value::Bool(k % 13 < 6)),
            Reading::new(ids[4], t, Value::State((k % 3) as u16)),
            Reading::new(ids[6], at(k - 1), Value::F64((k % 7) as f64 / 4.0)),
            Reading::new(ids[7], t, Value::F64(k as f64)).changed_at(1),
        ];
        if k % 6 == 0 {
            b.push(Reading::new(ids[5], t, Value::Text(format!("note {k} é"))));
        }
        if k % 8 == 7 {
            let before = at(k - 1);
            b.push(Reading::new(ids[0], before, Value::F64(30.0)).with_quality(Quality::Estimated));
            b.push(Reading::new(ids[7], before, Value::F64(-1.0)).changed_at(2));
            b.push(Reading::new(ids[1], before, Value::Absent));
        }
        let ack = block_on(store.emit(&b)).unwrap();
        assert_eq!(ack.refused().count(), 0, "round {k}");
        clock.advance(Duration::from_secs(STEP as u64));
        store.tick().unwrap();
    }
}

/// The store's files at a moment when `kvik verify` finds only `ok` rows: nothing in flight, no temporary file.
fn quiet_image(fs: &MemFs, clock: &ManualClock) -> Image {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        thread::sleep(Duration::from_secs(2));
        let image = Image::of(&fs.snapshot());
        let (rows, ok) = verify(env(&image.load(), clock, 1 << 41));
        if ok && not_ok(&rows).is_empty() {
            eprintln!("{rows}");
            return image;
        }
        assert!(Instant::now() < deadline, "verify: {:#?}", not_ok(&rows));
    }
}
