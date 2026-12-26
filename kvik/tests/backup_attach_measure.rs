//! A measurement, not a test (Q-12793): the first upload of a store of many sealed segments, from the attach call to
//! rest. Figures and how to repeat them: `docs/measurements/backup-attach.md`.
//!
//! `KVIK_ATTACH_SEGMENTS` sets the size (10,000 by default); `KVIK_ATTACH_BEFORE` is run through `sh -c` just before
//! the attach, to drop the page cache.

mod common;
#[allow(dead_code)]
#[path = "restore_drill/support.rs"]
mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use common::durable::{gauge, num};
use kvik::env::Env;
use kvik::{BackupStats, CompactionConfig, LogConfig, ScrubConfig, Store, StoreConfig};
use kvik_files::desc::kind;
use kvik_sink::fake::{FakeBucket, FakeOp};

use support::{Rig, attach, block_on, copies, state};

/// How long the store must stay at rest: longer than the upload thread's idle wait of 5 s (Q-10245).
const STABLE: Duration = Duration::from_secs(12);

const READINGS: i64 = 4;

fn config(r: &Rig, seal_interval: Duration, compact: bool) -> StoreConfig {
    let mut log = LogConfig::default();
    log.segment_size = 16 << 20;
    log.seal_interval = seal_interval;
    log.release_after = None;
    let mut scrub = ScrubConfig::default();
    scrub.period = None;
    StoreConfig::new(r.dir("a"), "Etc/UTC")
        .create_if_missing(true)
        .env(Env::system())
        .log(log)
        .scrub(scrub)
        .compaction(CompactionConfig::default().enabled(compact))
}

/// User and system time of a `/proc` stat file, in ticks of 10 ms.
fn cpu_of(path: &str) -> Option<Duration> {
    let s = std::fs::read_to_string(path).ok()?;
    let mut f = s.rsplit_once(')')?.1.split_whitespace().skip(11);
    let ticks = f.next()?.parse::<u64>().ok()? + f.next()?.parse::<u64>().ok()?;
    Some(Duration::from_millis(ticks * 10))
}

fn cpu() -> Duration {
    cpu_of("/proc/self/stat").unwrap_or_default()
}

/// CPU of the live threads, by thread name.
fn cpu_by_thread() -> BTreeMap<String, Duration> {
    let mut by = BTreeMap::new();
    for t in std::fs::read_dir("/proc/self/task")
        .into_iter()
        .flatten()
        .flatten()
    {
        let t = t.path();
        let name = std::fs::read_to_string(t.join("comm")).unwrap_or_default();
        let spent = cpu_of(&t.join("stat").to_string_lossy()).unwrap_or_default();
        *by.entry(name.trim().to_owned()).or_default() += spent;
    }
    by
}

/// A field of `/proc/self/status`, in MiB.
fn memory(field: &str) -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|l| {
            l.strip_prefix(field)?
                .trim_matches([':', ' ', '\t', 'k', 'B'])
                .parse::<f64>()
                .ok()
        })
        .map_or(f64::NAN, |kib| kib / 1024.0)
}

fn requests(b: &FakeBucket) -> [usize; 4] {
    [FakeOp::Put, FakeOp::Head, FakeOp::Get, FakeOp::List].map(|op| b.count(op))
}

fn build(r: &Rig, target: usize) {
    let started = Instant::now();
    let s = block_on(Store::open(config(r, Duration::from_millis(1), false))).unwrap();
    let id = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    let mut t = 0;
    let mut sealed = 0;
    while sealed < target {
        for _ in 0..(target - sealed).clamp(1, 200) {
            let batch: Vec<_> = (t..t + READINGS)
                .map(|t| num(id, t, (t * 3 % 17) as f64))
                .collect();
            block_on(s.emit(&batch)).unwrap();
            t += READINGS;
            thread::sleep(Duration::from_millis(3));
        }
        sealed = r.sealed("a").len();
        println!(
            "build: {sealed} sealed, {} calls, {:.1} s",
            t / READINGS,
            started.elapsed().as_secs_f64()
        );
    }
    block_on(s.shutdown()).unwrap();
}

#[test]
#[ignore = "a measurement"]
fn attaching_to_a_store_of_10_000_sealed_segments_reaches_idle() {
    let target: usize =
        std::env::var("KVIK_ATTACH_SEGMENTS").map_or(10_000, |v| v.parse().unwrap());
    let r = Rig::new("attach-measure");
    build(&r, target);

    let opened = Instant::now();
    let s: Store = block_on(Store::open(config(&r, Duration::from_secs(86_400), true))).unwrap();
    println!("open: {:.1} s", opened.elapsed().as_secs_f64());
    let settled = Instant::now();
    s.settle().unwrap();
    let mut runs = (s.stats().maintenance.runs, Instant::now());
    while runs.1.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(100));
        let now = s.stats().maintenance.runs;
        if now != runs.0 {
            runs = (now, Instant::now());
        }
    }
    println!(
        "settle: {:.1} s, {} runs",
        settled.elapsed().as_secs_f64(),
        runs.0
    );
    let sealed = r.sealed("a");
    assert!(sealed.len() >= target, "{} sealed", sealed.len());
    let last = r.sealed_through("a").unwrap();

    if let Ok(c) = std::env::var("KVIK_ATTACH_BEFORE") {
        let ok = std::process::Command::new("sh").args(["-c", &c]).status();
        assert!(ok.unwrap().success(), "{c}");
    }
    // Starts the peak afresh, so that it is the upload's.
    let _ = std::fs::write("/proc/self/clear_refs", "5");
    let resident = memory("VmRSS");
    let threads = cpu_by_thread();
    let bucket = FakeBucket::new();
    let sink = Arc::new(bucket.sink());
    let (cpu0, wall0) = (cpu(), Instant::now());
    attach(&s, &sink).unwrap();
    let (call, call_cpu) = (wall0.elapsed(), cpu() - cpu0);
    println!(
        "attach call: {:.3} s, CPU {:.2} s",
        call.as_secs_f64(),
        call_cpu.as_secs_f64()
    );

    let mut rest: Option<(BackupStats, Duration, Duration, [usize; 4])> = None;
    let mut told = Instant::now();
    loop {
        let b = s.stats().backup;
        let (wall, spent) = (wall0.elapsed(), cpu() - cpu0);
        let done =
            b.queued_files == 0 && b.queued_records <= 1 && b.backed_up_through >= Some(last);
        if !done || rest.as_ref().is_some_and(|(at, ..)| *at != b) {
            rest = None;
        }
        if told.elapsed() >= Duration::from_secs(5) {
            told = Instant::now();
            println!(
                "upload: {:.1} s, CPU {:.2} s, {} files up, {} queued, {} records queued, peak {:.0} MiB",
                wall.as_secs_f64(),
                spent.as_secs_f64(),
                b.uploaded_files,
                b.queued_files,
                b.queued_records,
                memory("VmHWM"),
            );
        }
        if done {
            let (_, at, ..) = rest.get_or_insert_with(|| (b, wall, spent, requests(&bucket)));
            if wall - *at >= STABLE {
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    let (b, wall, spent, [put, head, get, list]) = rest.unwrap();
    let peak = memory("VmHWM");
    let id = r.store_id("a");
    let copied = copies(&bucket, id, kind::LOG_SEGMENT);
    let compacted = copies(&bucket, id, kind::COMPACTED).len();
    let keys = bucket.keys();
    let stored: usize = keys
        .iter()
        .filter_map(|k| Some(bucket.object(k)?.len()))
        .sum();
    println!(
        "result: segments {}, compacted {compacted}, wall {:.1} s, CPU {:.2} s, attach call {:.3} s, resident before \
         {resident:.0} MiB, peak {peak:.0} MiB, uploaded files {} bytes {}, objects {} bytes {stored}, put {put} \
         head {head} get {get} list {list}, retries {}",
        sealed.len(),
        wall.as_secs_f64(),
        spent.as_secs_f64(),
        call.as_secs_f64(),
        b.uploaded_files,
        b.uploaded_bytes,
        keys.len(),
        b.retries,
    );
    for (name, spent) in cpu_by_thread() {
        let own = spent.saturating_sub(threads.get(&name).copied().unwrap_or_default());
        if !own.is_zero() {
            println!("thread {name}: CPU {:.2} s", own.as_secs_f64());
        }
    }
    assert!(sealed.is_subset(&copied), "{}", state(&s));
    assert!(b.backed_up_through >= Some(last), "{}", state(&s));
    block_on(s.shutdown()).unwrap();
}
