//! `kvik verify` over stores a real writer made: compaction on, pinned with `insta`; a loss its start recorded in an
//! open segment (Q-11533).

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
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

fn verify_rows(f: &common::Fixture) -> (Vec<String>, bool) {
    let (out, done) = f.run_both("verify --no-lease --format csv", f.env.clone());
    let rows = out
        .lines()
        .skip(1)
        .filter(|r| !r.contains(",ok,"))
        .map(String::from)
        .collect();
    (rows, done.is_ok())
}

/// Damage the running store finds, recorded by its next start, then a clean shutdown; the segment stays open.
fn recorded_after_damage(f: &mut common::Fixture) {
    f.damage(1_204.25);
    f.await_status();
    f.await_segments();
    f.store.as_ref().unwrap().reader().snapshot().unwrap();
    f.shut();
    f.reopen();
    f.await_segments();
    f.shut();
}

/// The rows, in csv, of a verify whose listing still holds the first file ending in `end`, removed before its read,
/// and that file's own row.
fn rows_after_a_vanished_file(end: &str) -> (String, Option<String>, bool) {
    let mut f = common::Fixture::new();
    f.await_status();
    f.await_leases(3);
    f.await_segments();
    let paths = f.fs.paths();
    let path = paths
        .iter()
        .find(|p| p.to_string_lossy().ends_with(end))
        .unwrap();
    let kept = f.fs.read(path).unwrap();
    f.shut();
    if f.fs.read(path).is_none() {
        let file = Fs::open(&f.fs, path, kvik::env::OpenMode::CreateNew).unwrap();
        file.write_at(&kept, 0).unwrap();
    }
    f.env.fs = Arc::new(common::Recording::vanishing(
        f.env.fs.clone(),
        vec![path.clone()],
    ));
    let (out, done) = f.run_both("verify --no-lease --format csv", f.env.clone());
    assert!(f.fs.read(path).is_none(), "{path:?} was not removed");
    let name = path.file_name().unwrap().to_string_lossy();
    let own = out.lines().find(|r| r.contains(&*name)).map(String::from);
    (out, own, done.is_ok())
}

#[test]
fn a_derived_file_or_a_lease_removed_between_the_listing_and_its_read_has_no_row() {
    for end in [".stat", ".lease"] {
        let (out, own, ok) = rows_after_a_vanished_file(end);
        assert!(ok && own.is_none(), "{end}: {out}");
    }
}

/// Of four temporary files of one listing, one is gone at the next look, one is renamed and one grows while verify
/// watches it, as a running writer's do; the last stays.
#[test]
fn a_temporary_file_that_moves_on_has_no_row_and_one_that_stays_is_a_warning() {
    let mut f = common::Fixture::new();
    f.shut();
    let [gone, renamed, grows, stays] = [
        "derived/disk-samples.tmp",
        "SCRUB.tmp",
        "derived/status-00000000000000ff.stat.tmp",
        "BUCKET-CHECK.tmp",
    ]
    .map(|n| f.dir.join(n));
    for p in [&gone, &renamed, &grows, &stays] {
        if f.fs.read(p).is_none() {
            let file = Fs::open(&f.fs, p, kvik::env::OpenMode::CreateNew).unwrap();
            file.write_at(b"half", 0).unwrap();
        }
    }
    let inner: Arc<dyn Fs> = Arc::new(common::Recording::vanishing(
        f.env.fs.clone(),
        vec![gone.clone()],
    ));
    f.env.fs = Arc::new(common::Recording::at_third_open(
        inner,
        vec![
            (renamed.clone(), |fs, p| {
                fs.rename(p, &p.with_extension("")).unwrap();
            }),
            (grows.clone(), |fs, p| {
                let file = fs.open(p, kvik::env::OpenMode::ReadWrite).unwrap();
                file.write_at(b"more", 4).unwrap();
            }),
        ],
    ));
    let (rows, ok) = verify_rows(&f);
    assert_eq!(
        rows,
        ["BUCKET-CHECK.tmp,temp,warning,A.12,leftover temporary file in store directory"]
    );
    assert!(!ok);
    for p in [&gone, &renamed] {
        assert!(f.fs.read(p).is_none(), "{p:?}");
    }
    assert_eq!(f.fs.read(&grows).unwrap(), b"halfmore");
}

#[test]
fn a_log_segment_removed_between_the_listing_and_its_read_is_an_error() {
    let (out, own, ok) = rows_after_a_vanished_file("01.open");
    assert!(!ok && own.is_some_and(|r| r.contains(",error,")), "{out}");
}

fn open_segment_note(f: &common::Fixture) -> String {
    let (out, _) = f.run_both("verify --no-lease --format csv", f.env.clone());
    out.lines()
        .find(|r| r.contains("log-open,ok,A.4,") && r.contains("covered by recorded losses"))
        .unwrap_or_else(|| panic!("no covered open segment: {out}"))
        .to_owned()
}

#[test]
fn verify_is_clean_after_a_start_recorded_a_loss_of_an_open_segments_last_batch() {
    let mut f = common::Fixture::new();
    recorded_after_damage(&mut f);
    let (bad, ok) = verify_rows(&f);
    assert!(bad.is_empty() && ok, "{bad:#?}");
    open_segment_note(&f);
}

#[test]
fn verify_is_clean_after_a_start_recorded_a_loss_between_kept_batches_of_an_open_segment() {
    let mut f = common::Fixture::new();
    let (a, t) = (f.ids[0], f.at(-5));
    f.emit(&[Reading::new(a, t, Value::F64(433.0))]);
    recorded_after_damage(&mut f);
    let (bad, ok) = verify_rows(&f);
    assert!(bad.is_empty() && ok, "{bad:#?}");
    open_segment_note(&f);
}

#[test]
fn verify_fails_an_open_segments_damage_below_the_mark_that_no_start_recorded() {
    let mut f = common::Fixture::new();
    f.shut();
    f.damage(1_204.25);
    let (bad, ok) = verify_rows(&f);
    assert!(!ok, "{bad:#?}");
    assert!(
        bad.iter().any(|r| r.contains("log-open,error,A.2,")),
        "{bad:#?}"
    );
}
