//! Readers racing a writer's start and steady compaction on real files (design RC §8, RC-12, RC-16; repros 1 to 3).
//! Each loop stops at its first hit and fails with the iteration it reached.
#![cfg(unix)]
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik::env::Env;
use kvik::{
    Backend, CompactionConfig, Kind, LogConfig, MarkSync, QueryError, Reader, ReaderConfig,
    Reading, SeriesId, SeriesSpec, Store, StoreConfig, TimeRange, Timestamp, TreeConfig, Value,
    ValueType, View,
};

mod common;
use common::block_on;

const T0: i64 = 1_767_225_600_000_000_000;
const DAY: i64 = 86_400_000_000_000;

fn config(dir: &Path, create: bool, compaction: bool, seal_ms: u64) -> StoreConfig {
    config_with(dir, create, compaction, seal_ms, MarkSync::EveryCommit)
}

fn config_with(
    dir: &Path,
    create: bool,
    compaction: bool,
    seal_ms: u64,
    mark_sync: MarkSync,
) -> StoreConfig {
    let mut log = LogConfig::default();
    log.segment_size = 16 << 20;
    log.seal_interval = Duration::from_millis(seal_ms);
    log.mark_sync = mark_sync;
    log.min_sync_interval = Duration::ZERO;
    let mut comp = CompactionConfig::default();
    comp.enabled = compaction;
    comp.run_bytes = 1;
    let mut tree = TreeConfig::default();
    tree.enabled = true;
    StoreConfig::new(dir, "UTC")
        .create_if_missing(create)
        .backend(Backend::Durable)
        .log(log)
        .compaction(comp)
        .tree(tree)
        .env(Env::system())
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kvik-races-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn define(store: &Store, n: usize) -> Vec<SeriesId> {
    (0..n)
        .map(|i| {
            let spec = SeriesSpec::new(
                format!("s/d{i}/v"),
                Kind::Gauge {
                    value: ValueType::F64,
                },
                "u",
            );
            block_on(store.define_series(spec)).unwrap()
        })
        .collect()
}

/// The `k`-th reading of series `s`: its value encodes `k`, so a reader can tell a prefix from a hole.
fn reading(id: SeriesId, s: usize, k: usize) -> Reading {
    let day = (k as i64 / 15).min(3);
    let t = T0 + day * DAY + (k as i64 - day * 15) * 1_000_000_000 + s as i64 * 1_000_000;
    Reading::new(
        id,
        Timestamp(t),
        Value::F64(s as f64 * 1e6 + k as f64 + 0.25),
    )
}

fn index(v: &Value) -> Option<usize> {
    match v {
        Value::F64(f) => Some(((f - 0.25) as u64 % 1_000_000) as usize),
        _ => None,
    }
}

/// A shut-down store of `series` series over `segments` sealed segments, ten readings each, with no series directory
/// (the start rebuilds it). Returns the ids and each series' fact count.
fn seed(dir: &Path, series: usize, segments: usize) -> (Vec<SeriesId>, Vec<usize>) {
    let store = block_on(Store::open(config(dir, true, false, 15))).unwrap();
    let ids = define(&store, series);
    let mut counts = vec![0; series];
    for seg in 0..segments {
        let batch: Vec<_> = (0..10)
            .map(|j| {
                let s = (seg * 10 + j) % series;
                counts[s] += 1;
                reading(ids[s], s, counts[s] - 1)
            })
            .collect();
        block_on(store.emit(&batch)).unwrap();
        std::thread::sleep(Duration::from_millis(22));
    }
    block_on(store.emit(&[reading(ids[0], 0, counts[0])])).unwrap();
    counts[0] += 1;
    block_on(store.shutdown()).unwrap();
    for e in std::fs::read_dir(dir.join("derived"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if e.file_name().to_string_lossy().contains(".sdir") {
            std::fs::remove_file(e.path()).unwrap();
        }
    }
    (ids, counts)
}

fn copy_tree(from: &Path, to: &Path) {
    let _ = std::fs::remove_dir_all(to);
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &target);
        } else {
            std::fs::copy(e.path(), target).unwrap();
        }
    }
}

fn all() -> TimeRange {
    TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX))
}

fn history(r: &Reader, id: SeriesId) -> Option<Vec<usize>> {
    let rows: Result<Vec<_>, _> = r.facts(id, all(), View::History).ok()?.collect();
    Some(rows.ok()?.iter().filter_map(|f| index(&f.value)).collect())
}

/// What one reader thread saw that the contract forbids, or `None`.
type Check = dyn Fn(&Reader, &[SeriesId], &[usize]) -> Option<String> + Send + Sync;

/// Per iteration: a fresh copy of the seed, `readers` threads opening a reader, refreshing and running `check` in a
/// loop, while the writer starts, runs briefly and shuts down. Returns the first hit.
fn start_race(name: &str, iterations: usize, segments: usize, check: Arc<Check>) -> Option<String> {
    let base = scratch(name);
    let seed_dir = base.join("seed");
    std::fs::create_dir_all(&seed_dir).unwrap();
    let (ids, counts) = seed(&seed_dir, 7, segments);
    let (ids, counts) = (Arc::new(ids), Arc::new(counts));
    let run = base.join("run");
    let mut hit = None;
    for iter in 0..iterations {
        copy_tree(&seed_dir, &run);
        let stop = Arc::new(AtomicBool::new(false));
        let found = Arc::new(Mutex::new(None::<String>));
        let threads: Vec<_> = (0..3)
            .map(|_| {
                let (run, stop, found) = (run.clone(), stop.clone(), found.clone());
                let (ids, counts, check) = (ids.clone(), counts.clone(), check.clone());
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) && found.lock().unwrap().is_none() {
                        let Ok(r) = Reader::open(ReaderConfig::new(&run).env(Env::system())) else {
                            continue;
                        };
                        if r.refresh().is_err() {
                            continue;
                        }
                        if let Some(what) = check(&r, &ids, &counts) {
                            found.lock().unwrap().get_or_insert(what);
                        }
                    }
                })
            })
            .collect();
        if let Ok(store) = block_on(Store::open(config(&run, false, false, 25))) {
            std::thread::sleep(Duration::from_millis(20));
            let _ = block_on(store.shutdown());
        }
        stop.store(true, Ordering::Relaxed);
        for t in threads {
            t.join().unwrap();
        }
        if let Some(what) = found.lock().unwrap().take() {
            hit = Some(format!("iteration {iter} of {iterations}: {what}"));
            break;
        }
    }
    let _ = std::fs::remove_dir_all(&base);
    hit
}

/// Repro 1: every series was defined before the writer started, so a refreshed reader knows each of them. Against
/// the unfixed code this fails in 5 runs of 6: one green run proves little.
#[test]
fn a_reader_opened_during_a_start_knows_every_series_once_the_start_ends() {
    let check: Arc<Check> = Arc::new(|r, ids, _| {
        let unknown: Vec<_> = ids
            .iter()
            .filter(|&&id| {
                matches!(r.series(id), Err(QueryError::UnknownSeries))
                    || matches!(r.live(id), Err(QueryError::UnknownSeries))
                    || matches!(
                        r.facts(id, all(), View::History),
                        Err(QueryError::UnknownSeries)
                    )
            })
            .collect();
        (!unknown.is_empty()).then(|| format!("UnknownSeries for {unknown:?}"))
    });
    let hit = start_race("unknown", 200, 8, check);
    assert!(hit.is_none(), "{}", hit.unwrap_or_default());
}

/// Repro 2: an Ok range read holds exactly the facts written; any other must be an error instead. Against the
/// unfixed code this fails in 5 runs of 6: one green run proves little.
#[test]
fn a_range_read_racing_a_start_returns_the_sealed_prefix_or_an_error() {
    let check: Arc<Check> = Arc::new(|r, ids, counts| {
        ids.iter().zip(counts).find_map(|(&id, &n)| {
            r.series(id).ok()?;
            r.live(id).ok()?;
            let got = history(r, id)?;
            (got != (0..n).collect::<Vec<_>>()).then(|| {
                format!(
                    "{id:?}: Ok with {} of {n}, first {:?}",
                    got.len(),
                    got.first()
                )
            })
        })
    });
    let hit = start_race("prefix", 150, 8, check);
    assert!(hit.is_none(), "{}", hit.unwrap_or_default());
}

/// Repro 3: under steady compaction (a settle every 12 batches publishes while readers read), an Ok history holds at
/// least every batch acknowledged before the reader refreshed, with no index missing.
#[test]
fn a_range_read_under_steady_compaction_has_no_interior_hole() {
    const BATCHES: usize = 250;
    const TRIALS: usize = 6;
    let mut hit = None;
    for trial in 1..=TRIALS {
        let dir = scratch("compaction");
        let store = block_on(Store::open(config(&dir, true, true, 15))).unwrap();
        let ids = define(&store, 5);
        let acked = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let found = Arc::new(Mutex::new(None::<String>));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let (dir, acked, stop, found, first) = (dir.clone(), acked.clone(), stop.clone(), found.clone(), ids[0]);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) && found.lock().unwrap().is_none() {
                        let Ok(r) = Reader::open(ReaderConfig::new(&dir).env(Env::system())) else {
                            continue;
                        };
                        let floor = acked.load(Ordering::Acquire);
                        if r.refresh().is_err() {
                            continue;
                        }
                        let Some(got) = history(&r, first) else {
                            continue;
                        };
                        if got.len() < floor || got.iter().enumerate().any(|(i, &k)| i != k) {
                            found.lock().unwrap().get_or_insert(format!(
                                "trial {trial}: Ok with {} facts below the {floor} acknowledged, first {:?} last {:?}",
                                got.len(),
                                got.first(),
                                got.last()
                            ));
                        }
                    }
                })
            })
            .collect();
        for b in 0..BATCHES {
            let batch: Vec<_> = ids
                .iter()
                .enumerate()
                .map(|(s, &id)| reading(id, s, b))
                .collect();
            if block_on(store.emit(&batch)).is_ok() {
                acked.fetch_add(1, Ordering::Release);
            }
            if b % 4 == 3 {
                std::thread::sleep(Duration::from_millis(20));
            }
            if b % 12 == 11 {
                let _ = store.settle();
            }
            if found.lock().unwrap().is_some() {
                break;
            }
        }
        stop.store(true, Ordering::Relaxed);
        for t in threads {
            t.join().unwrap();
        }
        let _ = block_on(store.shutdown());
        let _ = std::fs::remove_dir_all(&dir);
        hit = found.lock().unwrap().take();
        if hit.is_some() {
            break;
        }
    }
    assert!(hit.is_none(), "{}", hit.unwrap_or_default());
}

#[test]
fn a_quiescent_reader_never_sees_cut_expired_under_load() {
    const BATCHES: usize = 250;
    let dir = scratch("quiescent");
    // The default mark sync overwrites one slot in place between syncs (spec §3 Durable mark), the case Q-4601
    // names; the loop has not met it at the base, so it is a guard, not evidence of the cause (Q-7721).
    let mark_sync = LogConfig::default().mark_sync;
    let store = block_on(Store::open(config_with(&dir, true, true, 15, mark_sync))).unwrap();
    let ids = define(&store, 5);
    let stop = Arc::new(AtomicBool::new(false));
    let found = Arc::new(Mutex::new(None::<String>));
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let (dir, stop, found, first) = (dir.clone(), stop.clone(), found.clone(), ids[0]);
            std::thread::spawn(move || {
                let r = Reader::open(ReaderConfig::new(&dir).env(Env::system())).unwrap();
                let mut calls = 0usize;
                while !stop.load(Ordering::Relaxed) && found.lock().unwrap().is_none() {
                    calls += 1;
                    let refreshed = r.refresh().err();
                    let read = match r.facts(first, all(), View::History) {
                        Ok(f) => f.filter_map(Result::err).next(),
                        Err(e) => Some(e),
                    };
                    for e in [refreshed, read].into_iter().flatten() {
                        if matches!(e, QueryError::CutExpired) {
                            found
                                .lock()
                                .unwrap()
                                .get_or_insert(format!("CutExpired at call {calls}"));
                        }
                    }
                }
            })
        })
        .collect();
    for b in 0..BATCHES {
        let batch: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(s, &id)| reading(id, s, b))
            .collect();
        block_on(store.emit(&batch)).unwrap();
        if b % 4 == 3 {
            std::thread::sleep(Duration::from_millis(5));
        }
        if found.lock().unwrap().is_some() {
            break;
        }
    }
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }
    let _ = block_on(store.shutdown());
    let _ = std::fs::remove_dir_all(&dir);
    let hit = found.lock().unwrap().take();
    assert!(hit.is_none(), "{}", hit.unwrap_or_default());
}
