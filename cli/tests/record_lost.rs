//! `record-lost` and `lost-check` over a store a real writer compacted: exits 1, 2 and 3. A recordable state needs
//! release on, which the public API cannot reach yet; the output of a success is pinned in `src/lost.rs`.

mod common;

use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use common::{T0, block_on};
use kvik::env::{Env, ManualClock, MemFs};
use kvik::{
    CompactionConfig, Kind, Reading, SeriesSpec, Store, StoreConfig, Timestamp, Value, ValueType,
};

struct Compacted {
    env: Env,
    fs: MemFs,
    dir: PathBuf,
    /// The generation and file id of the first compacted file, as the command line takes them.
    file: String,
    path: PathBuf,
}

fn kvc(fs: &MemFs, dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<_> = fs
        .paths()
        .into_iter()
        .filter(|p| p.starts_with(dir.join("data")) && p.extension().is_some_and(|e| e == "kvc"))
        .collect();
    v.sort();
    v
}

/// A store with one compacted file and the log segment under it.
fn compacted() -> Compacted {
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
    while kvc(&fs, &dir).is_empty() {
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
    let path = kvc(&fs, &dir).remove(0);
    let name = path.file_stem().unwrap().to_str().unwrap();
    let (g, f) = name.split_once('-').unwrap();
    let file = format!(
        "{} {}",
        u32::from_str_radix(g, 16).unwrap(),
        u64::from_str_radix(f, 16).unwrap()
    );
    Compacted {
        env,
        fs,
        dir,
        file,
        path,
    }
}

impl Compacted {
    fn run(&self, args: &str) -> (String, Result<(), kvik_cli::Error>) {
        let v: Vec<String> = args.split_whitespace().map(String::from).collect();
        let mut out = Vec::new();
        let done = kvik_cli::run(&v, Some(self.dir.clone()), self.env.clone(), &mut out);
        (String::from_utf8(out).unwrap(), done)
    }

    fn damage(&self) {
        let len = self.fs.read(&self.path).unwrap().len();
        let at = len / 2;
        let b = self.fs.read(&self.path).unwrap()[at];
        self.fs.poke(&self.path, at, &[!b]);
    }

    /// What the command wrote with the file's numbers replaced, and its exit status.
    fn shown(&self, args: &str) -> (String, u8) {
        let (out, done) = self.run(&args.replace("FILE", &self.file));
        let code = done
            .as_ref()
            .map_or_else(kvik_cli::Error::exit_code, |()| 0);
        let err = done
            .err()
            .map(|e| format!("stderr: {e}\n"))
            .unwrap_or_default();
        (format!("{out}{err}"), code)
    }
}

#[test]
fn a_damaged_file_a_log_segment_still_holds_is_refused_with_exit_three_and_its_listing_unchanged() {
    let s = compacted();
    s.damage();
    let before = kvc(&s.fs, &s.dir);
    let (check, code) = s.shown("lost-check FILE");
    assert_eq!(code, kvik_cli::EXIT_REFUSED, "{check}");
    insta::assert_snapshot!("lost_check_refused", check);
    let (rec, code) = s.shown("record-lost FILE");
    assert_eq!(code, kvik_cli::EXIT_REFUSED, "{rec}");
    assert_eq!(rec, check.replace("lost-check", "record-lost"));
    let (health, _) = s.shown("health");
    assert!(!health.contains("recorded"), "{health}");
    assert_eq!(kvc(&s.fs, &s.dir), before);
}

#[test]
fn a_file_that_reads_back_clean_is_refused_with_exit_three() {
    let s = compacted();
    let (rec, code) = s.shown("record-lost FILE --abandon-sources");
    assert_eq!(code, kvik_cli::EXIT_REFUSED, "{rec}");
    insta::assert_snapshot!("record_lost_reads_clean", rec);
}

#[test]
fn an_unknown_file_is_refused_with_exit_three_in_jsonl() {
    let s = compacted();
    let (out, code) = s.shown("lost-check 9 999 --format jsonl");
    assert_eq!(code, 3);
    insta::assert_snapshot!("lost_check_unknown_jsonl", out);
}

#[test]
fn a_directory_with_no_store_exits_one() {
    let s = compacted();
    let v: Vec<String> = ["record-lost", "0", "1", "--store", "elsewhere"]
        .map(String::from)
        .into();
    let e = kvik_cli::run(&v, None, s.env.clone(), &mut Vec::new()).unwrap_err();
    assert!(matches!(e, kvik_cli::Error::Writer(_)), "{e:?}");
    assert_eq!(e.exit_code(), 1);
}

#[test]
fn a_bad_command_line_exits_two() {
    let s = compacted();
    for args in [
        "record-lost 1",
        "record-lost 1 2 3",
        "lost-check x 2",
        "lost-check 1 -2",
        "lost-check 1 2 --accept-unreadable",
        "health --abandon-sources",
    ] {
        let (out, done) = s.run(args);
        let e = done.unwrap_err();
        assert!(matches!(e, kvik_cli::Error::Usage(_)), "{args}: {e:?}");
        assert_eq!((out.as_str(), e.exit_code()), ("", 2), "{args}");
    }
}

/// Q-9341: the check is the read-only half of `record-lost`, so it changes no file outside `leases/` (as every
/// read-only command, `writes.rs`) on a damaged store, refused or not.
#[test]
fn lost_check_writes_nothing_outside_leases_on_a_damaged_store() {
    let s = compacted();
    s.damage();
    let leases = s.dir.join("leases");
    let files = |s: &Compacted| -> Vec<(PathBuf, Vec<u8>)> {
        let mut v: Vec<_> =
            s.fs.paths()
                .into_iter()
                .filter(|p| p.starts_with(&s.dir) && !p.starts_with(&leases))
                .map(|p| (p.clone(), s.fs.read(&p).unwrap_or_default()))
                .collect();
        v.sort();
        v
    };
    let before = files(&s);
    for args in ["lost-check FILE", "lost-check FILE --abandon-sources"] {
        let rec = common::Recording::new(s.env.fs.clone());
        let mut env = s.env.clone();
        env.fs = std::sync::Arc::new(rec.clone());
        let v: Vec<String> = args
            .replace("FILE", &s.file)
            .split_whitespace()
            .map(String::from)
            .collect();
        let done = kvik_cli::run(&v, Some(s.dir.clone()), env, &mut Vec::new());
        assert_eq!(
            done.as_ref()
                .map_or_else(kvik_cli::Error::exit_code, |()| 0),
            kvik_cli::EXIT_REFUSED,
            "{args}: {done:?}"
        );
        let outside: Vec<_> = rec
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| !p.starts_with(&leases))
            .cloned()
            .collect();
        assert!(outside.is_empty(), "{args}: {outside:?}");
        assert!(files(&s) == before, "{args}: a store file changed");
    }
}
