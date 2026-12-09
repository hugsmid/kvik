//! The binary racing a writer's start on real files (design RC §8, RC-15, RC-16; repro 4): `series` and `latest`
//! either exit non-zero or print every series.
#![cfg(unix)]
#![forbid(unsafe_code)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::block_on;
use kvik::env::Env;
use kvik::{
    Backend, CompactionConfig, Kind, LogConfig, MarkSync, Reading, SeriesSpec, Store, StoreConfig,
    Timestamp, TreeConfig, Value, ValueType,
};

const SERIES: usize = 7;
const ITERATIONS: usize = 250;
const T0: i64 = 1_767_225_600_000_000_000;

fn config(dir: &Path, create: bool, compaction: bool, seal_ms: u64) -> StoreConfig {
    let mut log = LogConfig::default();
    log.segment_size = 16 << 20;
    log.seal_interval = Duration::from_millis(seal_ms);
    log.mark_sync = MarkSync::EveryCommit;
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

/// Seven series over ten sealed segments, shut down, without the series directory the start rebuilds.
fn seed(dir: &Path) {
    let store = block_on(Store::open(config(dir, true, false, 15))).unwrap();
    let ids: Vec<_> = (0..SERIES)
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
        .collect();
    for seg in 0..10i64 {
        let batch: Vec<_> = (0..10i64)
            .map(|j| {
                let s = ((seg * 10 + j) as usize) % SERIES;
                Reading::new(
                    ids[s],
                    Timestamp(T0 + (seg * 10 + j) * 1_000_000_000),
                    Value::F64(j as f64),
                )
            })
            .collect();
        block_on(store.emit(&batch)).unwrap();
        std::thread::sleep(Duration::from_millis(22));
    }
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

#[test]
#[ignore = "RC4a"]
fn series_and_latest_during_a_start_exit_non_zero_or_print_every_series() {
    let base: PathBuf = std::env::temp_dir().join(format!("kvik-cli-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let seed_dir = base.join("seed");
    std::fs::create_dir_all(&seed_dir).unwrap();
    seed(&seed_dir);
    let run = base.join("run");
    let mut hit = None;
    for iter in 0..ITERATIONS {
        copy_tree(&seed_dir, &run);
        let stop = Arc::new(AtomicBool::new(false));
        let found = Arc::new(Mutex::new(None::<String>));
        let threads: Vec<_> = (0..4)
            .map(|t| {
                let (run, stop, found) = (run.clone(), stop.clone(), found.clone());
                let command = if t % 2 == 0 { "series" } else { "latest" };
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) && found.lock().unwrap().is_none() {
                        let Ok(out) = Command::new(env!("CARGO_BIN_EXE_kvik"))
                            .args([command, "--store"])
                            .arg(&run)
                            .args(["--format", "jsonl"])
                            .output()
                        else {
                            continue;
                        };
                        let text = String::from_utf8_lossy(&out.stdout);
                        let lines = text.lines().filter(|l| !l.trim().is_empty()).count();
                        if out.status.success() && lines < SERIES {
                            found.lock().unwrap().get_or_insert(format!(
                                "`{command}` exited 0 with {lines} of {SERIES} series"
                            ));
                        }
                    }
                })
            })
            .collect();
        if let Ok(store) = block_on(Store::open(config(&run, false, iter % 2 == 1, 25))) {
            std::thread::sleep(Duration::from_millis(25));
            let _ = block_on(store.shutdown());
        }
        stop.store(true, Ordering::Relaxed);
        for t in threads {
            t.join().unwrap();
        }
        if let Some(what) = found.lock().unwrap().take() {
            hit = Some(format!("iteration {iter} of {ITERATIONS}: {what}"));
            break;
        }
    }
    let _ = std::fs::remove_dir_all(&base);
    assert!(hit.is_none(), "{}", hit.unwrap_or_default());
}
