//! `kvik verify` over a store a real writer made with compaction on, pinned with `insta`.

mod common;

use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use common::block_on;
use kvik::env::{Env, Fs, ManualClock, MemFs};
use kvik::{
    CompactionConfig, Kind, Reading, SeriesSpec, Store, StoreConfig, Timestamp, Value, ValueType,
};

const T0: i64 = 1_767_225_600_000_000_000;

fn names(fs: &MemFs, dir: &Path, sub: &str, ext: &str) -> usize {
    fs.read_dir(&dir.join(sub))
        .map(|v| v.iter().filter(|e| e.name.ends_with(ext)).count())
        .unwrap_or(0)
}

/// A store with several sealed segments and at least one compacted file, and the env it lives in.
fn compacted_store() -> (Env, PathBuf) {
    let clock = ManualClock::new(Timestamp(T0));
    let fs = MemFs::new();
    let mut env = Env::test(clock.clone());
    env.fs = std::sync::Arc::new(fs.clone());
    let dir = PathBuf::from("store");
    let mut config = StoreConfig::new(&dir, "Etc/UTC")
        .create_if_missing(true)
        .tree(kvik::TreeConfig::default().enabled(false))
        .compaction(CompactionConfig::default().enabled(true).run_bytes(1))
        .env(env.clone());
    config.log.seal_interval = Duration::from_secs(1);
    let store = block_on(Store::open(config)).unwrap();
    let id = block_on(store.define_series(SeriesSpec::new(
        "site/meter/power",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    )))
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut i = 0i64;
    while names(&fs, &dir, "data", ".kvc") == 0 || names(&fs, &dir, "log", ".kvl") < 3 {
        assert!(Instant::now() < deadline, "no compacted file");
        block_on(store.emit(&[Reading::new(
            id,
            Timestamp(clock.wall().0),
            Value::F64(i as f64),
        )]))
        .unwrap();
        clock.advance(Duration::from_secs(2));
        let _ = store.tick();
        thread::sleep(Duration::from_millis(20));
        i += 1;
    }
    block_on(store.shutdown()).unwrap();
    (env, dir)
}

/// The one row that depends on how far the writer got by shutdown: a compaction output still in
/// flight (Q-7661). The newest sealed segment not yet listed is ok (Q-7660).
const TIMING: [&str; 1] = ["temp,warning,A.12,leftover temporary file in store directory"];

/// The distinct (kind, result, clause, detail) rows: file counts depend on how far the writer got.
fn shape(csv: &str) -> String {
    let rows: std::collections::BTreeSet<_> = csv
        .lines()
        .skip(1)
        .map(|l| l.split_once(',').map_or(l, |(_, rest)| rest).to_owned())
        .filter(|r| !TIMING.contains(&r.as_str()))
        .collect();
    rows.into_iter().collect::<Vec<_>>().join("\n")
}

#[test]
fn verify_over_a_compacted_store_from_a_real_writer_is_clean_but_for_rows_shutdown_timing_leaves() {
    let (env, dir) = compacted_store();
    let mut out = Vec::new();
    let args: Vec<String> = ["verify", "--no-lease", "--format", "csv"]
        .map(String::from)
        .to_vec();
    let res = kvik_cli::run(&args, Some(dir), env, &mut out);
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains(",compacted,ok,"), "{out}");
    insta::assert_snapshot!(shape(&out));
    let not_ok: Vec<&str> = out
        .lines()
        .skip(1)
        .map(|l| l.split_once(',').map_or(l, |(_, rest)| rest))
        .filter(|r| !r.contains(",ok,"))
        .collect();
    assert!(not_ok.iter().all(|r| TIMING.contains(r)), "{out}");
    assert_eq!(res.is_ok(), not_ok.is_empty(), "{out}");
}
