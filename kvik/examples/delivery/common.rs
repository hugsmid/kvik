//! What the cells share: a small executor, the W1 load's shape and pacing, `/proc` readings and summaries.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kvik::{Consumer, Delivery, Kind, Limits, SeriesId, SeriesSpec, Store, StoreConfig, ValueType};

/// Calling threads of a load.
pub const CALLERS: usize = 8;
/// Series of the W1 load.
pub const W1_SERIES: usize = 400;

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Polls `f` on this thread until it is ready or `until` passes.
fn poll_until<F: Future>(f: F, until: Option<Instant>) -> Option<F::Output> {
    let mut f = std::pin::pin!(f);
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return Some(v);
        }
        match until {
            None => thread::park(),
            Some(u) => {
                let left = u.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return None;
                }
                thread::park_timeout(left);
            }
        }
    }
}

pub fn block_on<F: Future>(f: F) -> F::Output {
    poll_until(f, None).expect("no deadline")
}

/// The next delivery before `until`; `None` at the deadline or when the store closed.
pub fn next_before(c: &mut Consumer, until: Instant) -> Option<Delivery> {
    poll_until(c.next(), Some(until)).flatten()
}

pub fn wall_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// A small deterministic generator.
pub struct Lcg(pub u64);

impl Lcg {
    pub fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    /// A number in `lo..hi`.
    pub fn within(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo)
    }
}

/// A store directory of one cell, removed when dropped.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(under: &Path, what: &str) -> Scratch {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = under.join(format!("delivery-{what}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Opens the store in `dir` with the default configuration but for `delivery_memory`.
pub fn open(dir: &Path, delivery_memory: Option<u64>) -> Store {
    let mut limits = Limits::default();
    if let Some(m) = delivery_memory {
        limits.delivery_memory = m;
    }
    block_on(Store::open(
        StoreConfig::new(dir, "Etc/UTC")
            .create_if_missing(true)
            .limits(limits),
    ))
    .unwrap()
}

pub fn gauge(name: String) -> SeriesSpec {
    SeriesSpec::new(
        name,
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    )
}

/// Defines the W1 series: 20 at 1 Hz, 300 at one a minute, 80 at one in ten minutes.
pub fn define_w1(store: &Store) -> Vec<SeriesId> {
    (0..W1_SERIES)
        .map(|i| block_on(store.define_series(gauge(format!("w1/s{i}/power")))).unwrap())
        .collect()
}

/// The seconds between two readings of a W1 series.
fn w1_period(i: usize) -> f64 {
    match i {
        0..20 => 1.0,
        20..320 => 60.0,
        _ => 600.0,
    }
}

/// W1's readings a second.
pub fn w1_rate() -> f64 {
    (0..W1_SERIES).map(|i| 1.0 / w1_period(i)).sum()
}

/// When each reading is due, in nanoseconds from the start: the W1 mix sped up to `rate` readings a second, each
/// series at a fixed interval from a drawn phase.
pub struct Schedule {
    due: BinaryHeap<Reverse<(u64, usize)>>,
    period: Vec<u64>,
}

impl Schedule {
    /// The part of caller `c` of `callers`.
    pub fn new(rate: f64, seed: u64, c: usize, callers: usize) -> Schedule {
        let speed = rate / w1_rate();
        let period: Vec<u64> = (0..W1_SERIES)
            .map(|i| (w1_period(i) / speed * 1e9) as u64)
            .collect();
        let mut g = Lcg(seed);
        let phases: Vec<u64> = period
            .iter()
            .map(|p| (g.next() as f64 / f64::from(1u32 << 31) * *p as f64) as u64)
            .collect();
        Schedule {
            due: (c..W1_SERIES)
                .step_by(callers)
                .map(|i| Reverse((phases[i], i)))
                .collect(),
            period,
        }
    }

    /// The next reading due: its time and series index.
    pub fn peek(&self) -> (u64, usize) {
        self.due.peek().expect("a caller has a series").0
    }

    pub fn pop(&mut self) -> (u64, usize) {
        let Reverse((at, i)) = self.due.pop().expect("a caller has a series");
        self.due.push(Reverse((at + self.period[i], i)));
        (at, i)
    }
}

/// User and system time in a `stat` file, in steps of 10 ms.
fn stat_cpu(stat: PathBuf) -> Option<Duration> {
    let s = std::fs::read_to_string(stat).ok()?;
    let f: Vec<&str> = s[s.rfind(')')? + 2..].split_whitespace().collect();
    let ticks = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
    Some(Duration::from_millis(ticks * 10))
}

/// CPU time of this process, its ended threads included.
pub fn process_cpu() -> Duration {
    stat_cpu("/proc/self/stat".into()).unwrap_or_default()
}

/// CPU time of this process's thread of the given name.
pub fn thread_cpu(name: &str) -> Duration {
    let of = |t: PathBuf| {
        let comm = std::fs::read_to_string(t.join("comm")).ok()?;
        (comm.trim() == name).then(|| stat_cpu(t.join("stat")))?
    };
    std::fs::read_dir("/proc/self/task")
        .ok()
        .and_then(|d| d.filter_map(|t| of(t.ok()?.path())).next())
        .unwrap_or_default()
}

/// The value at quantile `q` of a sorted slice.
pub fn at_quantile(sorted: &[u64], q: f64) -> Option<u64> {
    let last = sorted.len().checked_sub(1)?;
    Some(sorted[(last as f64 * q).round() as usize])
}

/// The median and range over the runs of one figure.
pub fn spread(mut v: Vec<f64>, digits: usize) -> String {
    v.sort_by(f64::total_cmp);
    match v.len() {
        0 => "-".into(),
        1 => format!("{:.digits$}", v[0]),
        n => format!(
            "{:.digits$} ({:.digits$}–{:.digits$})",
            v[n / 2],
            v[0],
            v[n - 1]
        ),
    }
}

/// Quantile `q` of each run's nanoseconds, in milliseconds: the median and range of the runs, or one figure over all
/// runs together, marked `*`, where a run holds fewer than ten samples beyond it (Q-3612).
pub fn quantile_cell(runs: &[Vec<u64>], q: f64) -> String {
    let enough = |n: usize| n as f64 * (1.0 - q) >= 9.99;
    let ms = |s: &[u64]| at_quantile(s, q).unwrap_or(0) as f64 / 1e6;
    let sorted = |mut v: Vec<u64>| {
        v.sort_unstable();
        v
    };
    if runs.iter().all(|r| enough(r.len())) {
        return spread(runs.iter().map(|r| ms(&sorted(r.clone()))).collect(), 2);
    }
    let all = sorted(runs.concat());
    if enough(all.len()) {
        return format!("{:.2}*", ms(&all));
    }
    "-".into()
}

/// Appends rows to the raw sample file, if one is kept.
pub fn raw(path: Option<&Path>, rows: impl Iterator<Item = String>) {
    let Some(path) = path else { return };
    let f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    let mut f = std::io::BufWriter::new(f);
    for r in rows {
        writeln!(f, "{r}").unwrap();
    }
    f.flush().unwrap();
}

/// Kernel, cores, file system, commit and seed, as the benchmark plan's rules 1 and 8 ask.
pub fn environment(dir: &Path, seed: u64, runs: usize) -> String {
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let cores = thread::available_parallelism().map_or(0, usize::from);
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let fs = mounts
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(' ').collect();
            dir.starts_with(f.get(1)?)
                .then(|| (f[1].len(), format!("{} ({})", f[2], f[3])))
        })
        .max_by_key(|(n, _)| *n)
        .map_or_else(|| "unknown".into(), |(_, s)| s);
    let commit = std::process::Command::new("git")
        .args(["describe", "--always", "--dirty", "--abbrev=12"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    format!(
        "kernel {}; {cores} cores; file system {fs}; commit {commit}; seed {seed}; {runs} runs; default store \
         configuration unless a row says otherwise",
        kernel.trim()
    )
}
