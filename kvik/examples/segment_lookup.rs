//! What a read of a few segments costs in a store of very many: one hour of one series (`facts`) and the fact at a
//! time (`at`), at a recent, a middle and an old time, warm and with the page cache dropped, the first read of a new
//! reader, and the first after a seal.
//!
//! ```sh
//! cargo run --release -p kvik --example segment_lookup -- --dir <scratch dir> [--seals 105120] [--runs 50] \
//!     [--cold 10] [--build-only]
//! ```
//!
//! The store is `segment-lookup-<seals>` under `--dir`, built once and kept; a build that was stopped goes on from
//! where it was. It holds that many sealed segments and an open one: 400 gauges with one reading each in every
//! segment, one call, 300 s of event time and of the wall clock after the one before, so that a year at the default
//! seal interval is 105,120. Nothing is compacted, and syncs are left out while building. `--dir` is to be on a disk:
//! the cold runs write `3` to `/proc/sys/vm/drop_caches` after a `sync`, which needs root, and are left out where that
//! fails.
//!
//! A warm run finds the whole log in the page cache, which the store must fit in, and has what its reader keeps; a cold
//! one, the latter only; a first read is the first of a new process, cold or not. Each run reads another series, and at
//! the middle and the old time another hour. The last figure writes to the store: a segment a run, sealed before it.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use kvik::env::{DirEntry, Env, Fs, FsFile, ManualClock, OpenMode, StdFs};
use kvik::{
    CompactionConfig, Kind, Reader, ReaderConfig, Reading, SeriesId, SeriesSpec, Store,
    StoreConfig, Timestamp, Value, ValueType, View,
};

const SERIES: usize = 400;
/// Nanoseconds between two segments.
const STEP: i64 = 300 * 1_000_000_000;
const HOUR: i64 = 12 * STEP;
/// Where event time starts.
const ORIGIN: i64 = 1_700_000_000 * 1_000_000_000;
/// Real time after which a segment is sealed, and how long a build waits for it.
const SEAL: Duration = Duration::from_millis(1);
const WAIT: Duration = Duration::from_millis(2);

fn block_on<F: Future>(f: F) -> F::Output {
    struct Unpark(Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let mut f = std::pin::pin!(f);
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        thread::park_timeout(Duration::from_millis(100));
    }
}

/// The operating system's file system with syncs left out.
#[derive(Debug)]
struct NoSync(StdFs);

#[derive(Debug)]
struct NoSyncFile(Box<dyn FsFile>);

impl Fs for NoSync {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        Ok(Box::new(NoSyncFile(self.0.open(path, mode)?)))
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.0.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.0.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.0.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.0.remove_file(path)
    }
    fn sync_dir(&self, _: &Path) -> io::Result<()> {
        Ok(())
    }
    fn space(&self, path: &Path) -> io::Result<kvik_log::fs::Space> {
        self.0.space(path)
    }
}

impl FsFile for NoSyncFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.0.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.0.write_at(buf, offset)
    }
    fn sync_data(&self) -> io::Result<()> {
        Ok(())
    }
    fn sync_all(&self) -> io::Result<()> {
        Ok(())
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.0.len()
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.0.try_lock_exclusive()
    }
}

struct Args {
    dir: PathBuf,
    seals: usize,
    runs: usize,
    cold: usize,
    build_only: bool,
    /// In a process of its own: the first read there, at the segment given.
    first: Option<i64>,
}

fn args() -> Args {
    let mut a = Args {
        dir: PathBuf::new(),
        seals: 105_120,
        runs: 50,
        cold: 10,
        build_only: false,
        first: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut number = |what: &str| -> usize {
            let n = it.next().and_then(|v| v.parse().ok());
            n.unwrap_or_else(|| panic!("{what} takes a number"))
        };
        match k.as_str() {
            "--dir" => a.dir = PathBuf::from(it.next().expect("a directory")),
            "--seals" => a.seals = number("--seals"),
            "--runs" => a.runs = number("--runs"),
            "--cold" => a.cold = number("--cold"),
            "--first" => a.first = Some(number("--first") as i64),
            "--build-only" => a.build_only = true,
            other => panic!("unknown argument {other}"),
        }
    }
    assert!(!a.dir.as_os_str().is_empty(), "--dir is required");
    a
}

fn open(dir: &Path, clock: &ManualClock, seal: Duration) -> (Store, Vec<SeriesId>) {
    let mut env = Env::system();
    env.fs = Arc::new(NoSync(StdFs));
    env.clock = Arc::new(clock.clone());
    let mut c = StoreConfig::new(dir, "Etc/UTC")
        .create_if_missing(true)
        .env(env)
        .compaction(CompactionConfig::default().enabled(false));
    c.log.min_sync_interval = Duration::ZERO;
    c.log.segment_size = 16 << 20;
    c.log.seal_interval = seal;
    let store = block_on(Store::open(c)).expect("open");
    let ids = (0..SERIES).map(|k| {
        let value = ValueType::F64;
        let spec = SeriesSpec::new(format!("bench/s{k}/v"), Kind::Gauge { value }, "W");
        block_on(store.define_series(spec)).expect("define")
    });
    let ids = ids.collect();
    (store, ids)
}

/// Segment `k`: a reading of every series.
fn segment(store: &Store, ids: &[SeriesId], clock: &ManualClock, k: i64) {
    let t = ORIGIN + k * STEP;
    let behind = t - clock.wall().0;
    clock.advance(Duration::from_nanos(u64::try_from(behind).unwrap_or(0)));
    let rows: Vec<Reading> = ids
        .iter()
        .enumerate()
        .map(|(s, id)| Reading::new(*id, Timestamp(t), Value::F64((k + s as i64) as f64)))
        .collect();
    block_on(store.emit(&rows)).expect("emit");
    thread::sleep(WAIT);
}

fn sealed(dir: &Path) -> (usize, u64) {
    let log = std::fs::read_dir(dir.join("log"));
    let files = log.into_iter().flatten().flatten();
    let sealed = files.filter(|e| e.path().extension().is_some_and(|x| x == "kvl"));
    sealed.fold((0, 0), |(n, b), e| {
        (n + 1, b + e.metadata().map_or(0, |m| m.len()))
    })
}

fn number(path: &Path) -> Option<i64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Builds the store unless it is there; how many segments of readings it holds, kept beside it.
fn build(dir: &Path, seals: usize) -> i64 {
    let (built, going) = (dir.with_extension("built"), dir.with_extension("going"));
    if let Some(n) = number(&built) {
        return n;
    }
    // What a stopped build wrote past its last note is passed over.
    let mut k = number(&going).map_or(0, |n| n + 1_000);
    let clock = ManualClock::new(Timestamp(ORIGIN + (k - 1).max(0) * STEP));
    if k == 0 {
        // The definitions, in one segment.
        block_on(open(dir, &clock, Duration::from_secs(300)).0.shutdown()).expect("shutdown");
    }
    let (store, ids) = open(dir, &clock, SEAL);
    let began = Instant::now();
    let mut have = sealed(dir).0;
    while have < seals {
        for _ in 0..(seals - have).min(1_000) {
            segment(&store, &ids, &clock, k);
            k += 1;
        }
        std::fs::write(&going, k.to_string()).expect("a note");
        have = sealed(dir).0;
        let spent = began.elapsed().as_secs_f64();
        eprintln!("building: {have} sealed, {spent:.0} s");
    }
    block_on(store.shutdown()).expect("shutdown");
    std::fs::write(&built, k.to_string()).expect("a marker");
    k
}

/// The name of the newest sealed segment.
fn newest(dir: &Path) -> Option<std::ffi::OsString> {
    let log = std::fs::read_dir(dir.join("log"));
    let names = log.into_iter().flatten().flatten().map(|e| e.file_name());
    names
        .filter(|n| Path::new(n).extension().is_some_and(|x| x == "kvl"))
        .max()
}

/// Reads every file of the log, so that the page cache holds them.
fn fill_cache(dir: &Path) {
    for e in std::fs::read_dir(dir.join("log"))
        .expect("the log")
        .flatten()
    {
        let _ = std::fs::read(e.path());
    }
}

fn drop_cache() -> bool {
    let synced = Command::new("sync").status().is_ok_and(|s| s.success());
    synced && std::fs::write("/proc/sys/vm/drop_caches", "3").is_ok()
}

fn report(what: &str, mut runs: Vec<f64>) {
    if runs.is_empty() {
        println!("{what:<44} not run");
        return;
    }
    runs.sort_by(f64::total_cmp);
    let (median, worst) = (runs[runs.len() / 2], runs[runs.len() - 1]);
    let n = runs.len();
    println!("{what:<44} median {median:>9.2} ms, worst {worst:>9.2} ms, {n} runs");
}

fn timed(f: impl FnOnce()) -> f64 {
    let began = Instant::now();
    f();
    began.elapsed().as_secs_f64() * 1e3
}

fn reader(dir: &Path) -> Reader {
    Reader::open(ReaderConfig::new(dir)).expect("a reader")
}

/// The hour of `id` that ends with segment `k`.
fn hour(r: &Reader, id: SeriesId, k: i64) {
    let to = ORIGIN + k * STEP + 1;
    let range = Timestamp(to - HOUR)..Timestamp(to);
    let facts = r.facts(id, range, View::Current).expect("facts");
    assert_eq!(facts.map(Result::unwrap).count(), 12, "segment {k}");
}

fn at(r: &Reader, id: SeriesId, k: i64) {
    let t = Timestamp(ORIGIN + k * STEP + STEP / 2);
    let fact = r.at(id, t, View::Current).expect("at").expect("a fact");
    assert_eq!(fact.t.0, ORIGIN + k * STEP);
}

fn rss_kib() -> u64 {
    let text = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = text.lines().find_map(|l| l.strip_prefix("VmRSS:"));
    line.and_then(|v| v.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

/// The first read of a new process: `<milliseconds> <KiB its resident memory grew by>`.
fn first(dir: &Path, k: i64) {
    let r = reader(dir);
    // The view a read takes is not what is measured here.
    r.refresh().expect("a refresh");
    let before = rss_kib();
    let ms = timed(|| hour(&r, SeriesId(7), k));
    println!("{ms} {}", rss_kib().saturating_sub(before));
}

fn first_apart(a: &Args, k: i64) -> (f64, u64) {
    let out = Command::new(std::env::current_exe().expect("this program"))
        .arg("--dir")
        .arg(&a.dir)
        .args(["--seals", &a.seals.to_string()])
        .args(["--first", &k.to_string()])
        .output()
        .expect("a new process");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).expect("text");
    let mut of = text.split_whitespace();
    let mut next = || of.next().expect("two figures");
    (next().parse().unwrap(), next().parse().unwrap())
}

fn main() {
    let a = args();
    let dir = a.dir.join(format!("segment-lookup-{}", a.seals));
    if let Some(k) = a.first {
        return first(&dir, k);
    }
    let held = build(&dir, a.seals);
    let (n, bytes) = sealed(&dir);
    println!("store: {n} sealed segments, {} MB", bytes / 1_000_000);
    if a.build_only {
        return;
    }
    let last = held - 1;
    let id = |i: usize| SeriesId(1 + (i * 7 % SERIES) as u32);
    type Call = fn(&Reader, SeriesId, i64);
    let calls: [(&str, Call); 2] = [("one hour of one series", hour), ("at", at)];
    // The hours read lie apart, so that no run finds an index the one before read; a small store has few.
    let apart = |i: usize| 12 * (i as i64 % (last / 48).max(1));
    let middle = |i: usize| last / 2 + apart(i);
    let old = |i: usize| 24 + apart(i);
    let times: [(&str, &dyn Fn(usize) -> i64); 3] =
        [("recent", &|_| last), ("middle", &middle), ("old", &old)];

    // Every warm figure comes before the first drop of the page cache.
    fill_cache(&dir);
    let r = reader(&dir);
    hour(&r, id(0), last);
    for (what, call) in calls {
        for (when, k) in times {
            let warm = (1..=a.runs).map(|i| timed(|| call(&r, id(i), k(i))));
            report(&format!("{what}, {when}, warm"), warm.collect());
        }
    }
    let mut grew = 0;
    let mut first_reads = |n: usize, drop: bool| -> Vec<f64> {
        let runs = (0..n).map(|_| {
            assert!(!drop || drop_cache());
            let (ms, kib) = first_apart(&a, last);
            grew = grew.max(kib);
            ms
        });
        runs.collect()
    };
    report(
        "first read of a new process, warm",
        first_reads(a.runs.min(10), false),
    );

    let cold = if drop_cache() { a.cold } else { 0 };
    for (what, call) in calls {
        for (when, k) in times {
            let runs = (a.runs + 1..=a.runs + cold).map(|i| {
                assert!(drop_cache());
                timed(|| call(&r, id(i), k(i)))
            });
            report(&format!("{what}, {when}, cold"), runs.collect());
        }
    }
    drop(r);
    report("first read of a new process, cold", first_reads(cold, true));
    println!("resident memory it added, at most: {grew} KiB");

    fill_cache(&dir);
    let clock = ManualClock::new(Timestamp(ORIGIN + last * STEP));
    let (store, ids) = open(&dir, &clock, SEAL);
    let r = reader(&dir);
    hour(&r, ids[0], last);
    let mut k = last;
    let mut after = |i: usize, drop: bool| {
        k += 1;
        let before = newest(&dir);
        segment(&store, &ids, &clock, k);
        while newest(&dir) == before {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!drop || drop_cache());
        timed(|| hour(&r, ids[i % SERIES], k - 24))
    };
    let warm: Vec<f64> = (0..a.runs).map(|i| after(i, false)).collect();
    let runs: Vec<f64> = (0..cold).map(|i| after(i, true)).collect();
    report("first read after a seal, warm", warm);
    report("first read after a seal, cold", runs);
    block_on(store.shutdown()).expect("shutdown");
    std::fs::write(dir.with_extension("built"), (k + 1).to_string()).expect("a marker");
}
