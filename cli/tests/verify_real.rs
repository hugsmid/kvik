//! `kvik verify` over stores a real writer made: compaction on, pinned with `insta`; a loss its start recorded in an
//! open segment (Q-11533).

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use common::{Swap, block_on};
use kvik::env::{Env, Fs, ManualClock, MemFs};
use kvik::{
    CompactionConfig, Kind, Reading, SeriesSpec, Store, StoreConfig, Timestamp, Value, ValueType,
};
use kvik_log::directory::{self, Family};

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
    // The writer may have written a newer one before it shut.
    let left = f.fs.paths().into_iter();
    for other in left.filter(|p| p != path && p.to_string_lossy().ends_with(end)) {
        Fs::remove_file(&f.fs, &other).unwrap();
    }
    let gone = Swap {
        gone: path.clone(),
        put: None,
    };
    f.env.fs = Arc::new(common::Recording::swapping(f.env.fs.clone(), vec![gone]));
    let (out, done) = f.run_both("verify --no-lease --format csv", f.env.clone());
    assert!(f.fs.read(path).is_none(), "{path:?} was not removed");
    let name = path.file_name().unwrap().to_string_lossy();
    let own = out.lines().find(|r| r.contains(&*name)).map(String::from);
    (out, own, done.is_ok())
}

#[test]
fn a_lease_removed_between_the_listing_and_its_read_has_no_row() {
    let (out, own, ok) = rows_after_a_vanished_file(".lease");
    assert!(ok && own.is_none(), "{out}");
}

#[test]
fn a_status_file_gone_with_no_newer_one_is_an_error() {
    let (out, own, ok) = rows_after_a_vanished_file(".stat");
    let own = own.unwrap_or_else(|| panic!("no row: {out}"));
    assert!(!ok && own.contains(",derived-status,error,A.18,"), "{out}");
}

/// A shut store and two status files its writer wrote, the older first; neither is on disk.
fn two_status_files() -> (common::Fixture, [(PathBuf, Vec<u8>); 2]) {
    let mut f = common::Fixture::new();
    f.await_status();
    f.await_segments();
    f.shut();
    let newest = |f: &common::Fixture| {
        let found = directory::generations(&f.fs, &f.dir, Family::Status);
        found[0].1.clone()
    };
    let path = newest(&f);
    let older = (path.clone(), f.fs.read(&path).unwrap());
    f.reopen();
    let deadline = Instant::now() + Duration::from_secs(60);
    while f.fs.read(&older.0).is_some() {
        assert!(Instant::now() < deadline, "no second status file");
        thread::sleep(Duration::from_millis(5));
    }
    f.await_segments();
    f.shut();
    let path = newest(&f);
    let newer = (path.clone(), f.fs.read(&path).unwrap());
    assert!(older.0 < newer.0);
    Fs::remove_file(&f.fs, &newer.0).unwrap();
    (f, [older, newer])
}

fn put(f: &common::Fixture, (path, bytes): &(PathBuf, Vec<u8>)) {
    let file = Fs::open(&f.fs, path, kvik::env::OpenMode::CreateNew).unwrap();
    file.write_at(bytes, 0).unwrap();
}

/// What a verify writes, in csv, over `f` with `swaps` made at the listings, and whether it found nothing.
fn verify_swapping(f: &common::Fixture, swaps: Vec<Swap>) -> (String, bool) {
    let mut env = f.env.clone();
    env.fs = Arc::new(common::Recording::swapping(env.fs.clone(), swaps));
    let (out, done) = f.run_both("verify --no-lease --format csv", env);
    (out, done.is_ok())
}

fn row_of(out: &str, path: &Path) -> Option<String> {
    let name = path.file_name().unwrap().to_string_lossy();
    out.lines().find(|r| r.contains(&*name)).map(String::from)
}

#[test]
fn a_status_file_replaced_between_the_listing_and_its_read_is_verified_in_its_newer_form() {
    let (f, [older, newer]) = two_status_files();
    put(&f, &older);
    let swap = Swap {
        gone: older.0.clone(),
        put: Some(newer.clone()),
    };
    let (out, ok) = verify_swapping(&f, vec![swap]);
    assert!(ok && row_of(&out, &older.0).is_none(), "{out}");
    let row = row_of(&out, &newer.0).unwrap_or_else(|| panic!("no row: {out}"));
    assert!(row.contains(",derived-status,ok,"), "{out}");
}

#[test]
fn a_damaged_newer_status_file_is_an_error() {
    let (f, [older, mut newer]) = two_status_files();
    put(&f, &older);
    *newer.1.last_mut().unwrap() ^= 0xFF;
    let swap = Swap {
        gone: older.0.clone(),
        put: Some(newer.clone()),
    };
    let (out, ok) = verify_swapping(&f, vec![swap]);
    assert!(!ok && row_of(&out, &older.0).is_none(), "{out}");
    let row = row_of(&out, &newer.0).unwrap_or_else(|| panic!("no row: {out}"));
    assert!(row.contains(",derived-status,error,"), "{out}");
}

#[test]
fn a_status_file_gone_beside_a_newer_listed_one_has_no_row() {
    let (f, [older, newer]) = two_status_files();
    put(&f, &older);
    put(&f, &newer);
    let swap = Swap {
        gone: older.0.clone(),
        put: None,
    };
    let (out, ok) = verify_swapping(&f, vec![swap]);
    assert!(ok && row_of(&out, &older.0).is_none(), "{out}");
    assert!(row_of(&out, &newer.0).is_some(), "{out}");
}

#[test]
fn a_newer_status_file_that_is_gone_too_ends_the_relisting_with_no_row_and_no_error() {
    let (f, [older, newer]) = two_status_files();
    put(&f, &older);
    let swaps = vec![
        Swap {
            gone: older.0.clone(),
            put: Some(newer.clone()),
        },
        Swap {
            gone: newer.0.clone(),
            put: None,
        },
    ];
    let (out, ok) = verify_swapping(&f, swaps);
    assert!(ok, "{out}");
    assert!(!out.contains(".stat"), "{out}");
}

#[test]
fn a_temporary_file_has_a_row_only_if_it_is_still_there_after_the_walk() {
    let mut f = common::Fixture::new();
    f.await_status();
    f.shut();
    let path = f.dir.join("derived/disk-samples.tmp");
    put(&f, &(path.clone(), b"half".to_vec()));
    let (out, ok) = verify_swapping(&f, Vec::new());
    let row = row_of(&out, &path).unwrap_or_else(|| panic!("no row: {out}"));
    assert!(!ok && row.contains(",temp,warning,A.12,"), "{out}");
    let swap = Swap {
        gone: path.clone(),
        put: None,
    };
    let (out, ok) = verify_swapping(&f, vec![swap]);
    assert!(ok && row_of(&out, &path).is_none(), "{out}");
}

#[test]
fn a_temporary_file_that_cannot_be_opened_keeps_its_row() {
    let mut f = common::Fixture::new();
    f.await_status();
    f.shut();
    let path = f.dir.join("derived/disk-samples.tmp");
    put(&f, &(path.clone(), b"half".to_vec()));
    let mut env = f.env.clone();
    env.fs = Arc::new(common::Recording::denying(env.fs.clone(), path.clone()));
    let (out, done) = f.run_both("verify --no-lease --format csv", env);
    let row = row_of(&out, &path).unwrap_or_else(|| panic!("no row: {out}"));
    assert!(
        done.is_err() && row.contains(",temp,warning,A.12,"),
        "{out}"
    );
}

/// A sound writer removes these with nothing in their place (Q-13600).
#[test]
fn a_series_directory_or_a_group_file_gone_with_no_newer_one_has_no_row() {
    let mut f = common::Fixture::new();
    f.await_status();
    f.shut();
    for family in [Family::Series, Family::Group(7)] {
        let path = f.dir.join("derived").join(family.file_name(u64::MAX));
        put(&f, &(path.clone(), b"never read".to_vec()));
        let swap = Swap {
            gone: path.clone(),
            put: None,
        };
        let (out, ok) = verify_swapping(&f, vec![swap]);
        assert!(ok && row_of(&out, &path).is_none(), "{family:?}: {out}");
        assert!(f.fs.read(&path).is_none());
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
    let inner: Arc<dyn Fs> = Arc::new(common::Recording::swapping(
        f.env.fs.clone(),
        vec![Swap {
            gone: gone.clone(),
            put: None,
        }],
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

#[test]
fn verify_is_clean_after_a_start_over_a_segment_cut_below_the_mark_and_after_the_next_commit() {
    let mut f = common::Fixture::new();
    let (a, t) = (f.ids[0], f.at(-5));
    f.emit(&[Reading::new(a, t, Value::F64(433.0))]);
    f.shut();
    let id = f.store_id();
    let mark = f.fs.read(&f.dir.join("log/MARK")).unwrap();
    let mark = kvik_log::mark::read_mark(&mark, &id).unwrap().unwrap().1;
    let open = f
        .dir
        .join(format!("log/00000000-{:016x}.open", mark.file_id));
    let file = f.fs.open(&open, kvik::env::OpenMode::ReadWrite).unwrap();
    file.set_len(mark.offset - 40).unwrap();
    f.reopen();
    f.shut();
    let (bad, ok) = verify_rows(&f);
    assert!(bad.is_empty() && ok, "{bad:#?}");

    f.reopen();
    let t = f.at(-4);
    f.emit(&[Reading::new(a, t, Value::F64(434.0))]);
    let sealed = open.with_extension("kvl");
    let deadline = Instant::now() + Duration::from_secs(60);
    while f.fs.read(&sealed).is_none() {
        assert!(Instant::now() < deadline, "the cut segment is not sealed");
        thread::sleep(Duration::from_millis(5));
    }
    f.shut();
    let (bad, ok) = verify_rows(&f);
    assert!(bad.is_empty() && ok, "{bad:#?}");
}
