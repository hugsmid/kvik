//! Reader-cuts design 3.6: a checked seed and a first round that latches nothing (RC-10, RC-11, B-8).

use kvik_log::directory::DERIVED_DIR;
use kvik_log::fs::{FaultOp, Fs, MemFs};
use kvik_log::registry::REGISTRY_DIR;

use super::*;

const T0: i64 = 1_767_225_600_000_000_000;
const S: i64 = 1_000_000_000;

fn store(dir: &Path) -> (Env, MemFs) {
    let fs = MemFs::new();
    let mut env = Env::test(ManualClock::new(Timestamp(T0 + 4_000 * S)));
    env.fs = Arc::new(fs.clone());
    let config = StoreConfig::new(dir, "Etc/UTC")
        .create_if_missing(true)
        .env(env.clone());
    let s = crate::durable::tests::block_on(Store::open(config.clone())).unwrap();
    for (i, name) in ["a/b/v", "a/b/w", "a/c/v"].into_iter().enumerate() {
        let spec = SeriesSpec::new(
            name,
            Kind::Gauge {
                value: ValueType::F64,
            },
            "W",
        );
        crate::durable::tests::block_on(s.define_series(spec)).unwrap();
        let id = SeriesId(i as u32 + 1);
        let n = kvik_log::directory::cadence::SHUTDOWN_POSITIONS as i64 / 3 + 10;
        let rs: Vec<Reading> = (0..n)
            .map(|k| Reading::new(id, Timestamp(T0 + k * S), Value::F64(k as f64)))
            .collect();
        crate::durable::tests::block_on(s.emit(&rs)).unwrap();
    }
    crate::durable::tests::block_on(s.shutdown()).unwrap();
    // A stop before the start's work has ended writes no series directory: another run does.
    let named =
        |p: PathBuf| p.starts_with(dir.join(DERIVED_DIR)) && p.to_string_lossy().contains("series");
    let mut runs = 0;
    while !fs.paths().into_iter().any(named) {
        runs += 1;
        assert!(runs < 100, "no series directory");
        let s = crate::durable::tests::block_on(Store::open(config.clone())).unwrap();
        std::thread::sleep(Duration::from_millis(5 * runs));
        crate::durable::tests::block_on(s.shutdown()).unwrap();
    }
    (env, fs)
}

fn reader(dir: &Path, env: &Env) -> DurableReader {
    DurableReader::open(dir, env, Duration::from_secs(60), Duration::from_secs(60)).unwrap()
}

type Seen = Vec<Result<String, String>>;

fn every_series(r: &DurableReader) -> Seen {
    let range = TimeRange::new(Timestamp(T0), Timestamp(T0 + 4_000 * S));
    (1..=3)
        .map(|id| {
            r.with(|i, _| i.facts(SeriesId(id as u32), range, Shown::History))
                .map(|f| format!("{:x}", seahash(&format!("{f:?}"))))
                .map_err(|e| e.to_string())
        })
        .collect()
}

fn unseed(fs: &MemFs, dir: &Path) {
    for sub in [DERIVED_DIR, REGISTRY_DIR] {
        for e in fs.read_dir(&dir.join(sub)).unwrap_or_default() {
            fs.remove_file(&dir.join(sub).join(&e.name)).unwrap();
        }
    }
}

#[test]
fn a_seed_whose_registry_file_vanishes_is_read_again_not_empty() {
    let dir = Path::new("seed-reg-vanishes");
    let (env, fs) = store(dir);
    let fresh = reader(dir, &env);
    let want = every_series(&fresh);
    assert!(fresh.seeded(), "the store leaves a directory to seed from");
    fs.fail_nth(FaultOp::Read, REGISTRY_DIR, 0, std::io::ErrorKind::NotFound);
    let r = reader(dir, &env);
    assert_eq!(every_series(&r), want);
    assert!(
        r.seeded(),
        "seeded on the second try, not from the log's start"
    );
}

#[test]
fn a_seed_whose_directory_listing_fails_twice_settles_within_three_tries() {
    let dir = Path::new("seed-void-two-faults");
    let (env, fs) = store(dir);
    let want = every_series(&reader(dir, &env));
    for _ in 0..2 {
        fs.fail_nth(FaultOp::ReadDir, DERIVED_DIR, 0, std::io::ErrorKind::Other);
    }
    assert_eq!(every_series(&reader(dir, &env)), want);
}

#[test]
fn a_round_unsettled_three_times_publishes_no_view_and_returns_cut_expired() {
    let dir = Path::new("seed-void-unsettled");
    let (env, fs) = store(dir);
    let want = every_series(&reader(dir, &env));
    let r = reader(dir, &env);
    // Each planned fault fires once, on the next listing.
    for _ in 0..3 {
        fs.fail_nth(FaultOp::ReadDir, DERIVED_DIR, 0, std::io::ErrorKind::Other);
    }
    let range = TimeRange::new(Timestamp(T0), Timestamp(T0 + 4_000 * S));
    let got = r.with(|i, _| i.facts(SeriesId(1), range, Shown::History));
    assert!(
        matches!(got, Err(QueryError::CutExpired)),
        "{:?}",
        got.map(|f| f.len())
    );
    assert_eq!(every_series(&r), want, "the next call seeds again");
}

#[test]
fn a_first_round_that_failed_leaves_nothing_behind() {
    let dir = Path::new("first-round-fails");
    let (env, fs) = store(dir);
    unseed(&fs, dir);
    let want = every_series(&reader(dir, &env));
    let r = reader(dir, &env);
    // A segment, not the mark: the fault lands in the first pass, after the seed.
    fs.fail_nth(FaultOp::Read, "log/0", 0, std::io::ErrorKind::Other);
    let range = TimeRange::new(Timestamp(T0), Timestamp(T0 + 4_000 * S));
    assert!(
        r.with(|i, _| i.facts(SeriesId(1), range, Shown::History))
            .is_err()
    );
    assert!(r.lock().latest.is_none(), "nothing latched");
    assert_eq!(every_series(&r), want);
}

fn seahash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

#[test]
fn a_void_marker_that_cannot_be_told_is_unsettled_not_absent() {
    let dir = Path::new("seed-void-untold");
    let (env, fs) = store(dir);
    let want = every_series(&reader(dir, &env));
    let r = reader(dir, &env);
    fs.fail_opens(Some("series.void"));
    let range = TimeRange::new(Timestamp(T0), Timestamp(T0 + 4_000 * S));
    let got = r.with(|i, _| i.facts(SeriesId(1), range, Shown::History));
    assert!(
        matches!(got, Err(QueryError::CutExpired)),
        "{:?}",
        got.map(|f| f.len())
    );
    fs.fail_opens(None);
    assert_eq!(every_series(&r), want);
}

/// Read again, it answers the same: no `CutExpired`, which says to.
#[test]
fn a_file_the_account_may_not_read_is_reported_as_itself() {
    let dir = Path::new("seed-denied");
    let (env, fs) = store(dir);
    let denied = std::io::ErrorKind::PermissionDenied;
    let range = TimeRange::new(Timestamp(T0), Timestamp(T0 + 4_000 * S));
    for (op, at) in [
        (FaultOp::Read, REGISTRY_DIR),
        (FaultOp::ReadDir, REGISTRY_DIR),
        (FaultOp::Read, "derived/series"),
        (FaultOp::ReadDir, DERIVED_DIR),
    ] {
        fs.fail_nth(op, at, 0, denied);
        let r = reader(dir, &env);
        match r.with(|i, _| i.facts(SeriesId(1), range, Shown::History)) {
            Err(QueryError::Io { path, source }) => {
                assert_eq!(source.kind(), denied);
                assert!(path.starts_with(dir), "{}", path.display());
            }
            got => panic!("{op:?} {at}: {:?}", got.map(|f| f.len())),
        }
    }
}
