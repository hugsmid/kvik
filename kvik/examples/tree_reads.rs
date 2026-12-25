//! Chart reads served by the summary tree (design 7.1b section 6, budget S7): the time of a chart after a reader
//! opens and warm, on a store whose tree was checkpointed at a clean shutdown.
//!
//! ```sh
//! cargo run --release -p kvik --example tree_reads -- --dir <scratch dir> [--shape years --years 1 [--merge]] \
//!     [--shape day37 --days 1] [--runs 3] [--windows | --calendar] [--quiet-ms N]
//! ```
//!
//! Shape `years`: one gauge, a reading every 60 s (so it stores the 15-minute level) for `--years`, event time ending
//! at the build's wall clock; charts of ten years (when built), two years, a year, a week, a day and ten minutes at
//! `Auto { max_points: 2_000 }`. `--merge` merges the tree's day parts up the ladder (day, week, 13 and 52 weeks)
//! with roll-ups before reading, as the writer's merges will. Shape `day37`: 37 series (gauges, counters and states)
//! at a reading a second for `--days`; a year and a week chart of every series in one `buckets_of` call, and a day at
//! `Auto { max_points: 1_500 }` (a one-minute step) for one series, for every series a call each and in one call.
//! The store is
//! built once under `--dir` and kept; it waits for the first interval checkpoint to publish a root, as a clean
//! shutdown starts no checkpoint longer than `CLOSE_WORK` (Q-2380).
//! Each line: the chart, the first read on a fresh reader (its open and refresh separately), then the best of
//! `--runs` more, with the bytes the process read (`rchar`) and its peak resident memory (`VmHWM`).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kvik::env::{Env, ManualClock, StdFs};
use kvik::{
    Kind, Reader, ReaderConfig, Reading, Resolution, SeriesId, SeriesSpec, Span, StateValues,
    Store, StoreConfig, Timestamp, TreeConfig, Value, ValueType,
};

const NS: i64 = 1_000_000_000;
const DAY: i64 = 86_400;
const POINTS: usize = 2_000;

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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shape {
    Years,
    Day37,
}

pub(crate) struct Args {
    pub(crate) dir: PathBuf,
    pub(crate) shape: Shape,
    pub(crate) years: i64,
    pub(crate) days: i64,
    pub(crate) merge: bool,
    pub(crate) windows: bool,
    pub(crate) calendar: bool,
    pub(crate) quiet_ms: u64,
    pub(crate) runs: usize,
}

fn args() -> Args {
    let mut a = Args {
        dir: PathBuf::new(),
        shape: Shape::Years,
        years: 1,
        days: 1,
        merge: false,
        windows: false,
        calendar: false,
        quiet_ms: 0,
        runs: 3,
    };
    let mut it = std::env::args().skip(1);
    let num = |v: Option<String>| v.and_then(|v| v.parse().ok()).expect("a number");
    while let Some(k) = it.next() {
        match k.as_str() {
            "--dir" => a.dir = PathBuf::from(it.next().expect("a directory")),
            "--shape" => {
                a.shape = match it.next().as_deref() {
                    Some("years") => Shape::Years,
                    Some("day37") => Shape::Day37,
                    other => panic!("unknown shape {other:?}"),
                }
            }
            "--years" => a.years = num(it.next()),
            "--days" => a.days = num(it.next()),
            "--runs" => a.runs = num(it.next()) as usize,
            "--merge" => a.merge = true,
            "--windows" => a.windows = true,
            "--calendar" => a.calendar = true,
            "--quiet-ms" => a.quiet_ms = num(it.next()) as u64,
            other => panic!("unknown argument {other}"),
        }
    }
    assert!(!a.dir.as_os_str().is_empty(), "--dir is required");
    a
}

fn proc_field(file: &str, key: &str) -> u64 {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .and_then(|v| v.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

fn spec(shape: Shape, k: usize) -> SeriesSpec {
    let kind = match (shape, k % 3) {
        (Shape::Years, _) | (_, 0) => Kind::Gauge {
            value: ValueType::F64,
        },
        (_, 1) => Kind::Counter {
            value: ValueType::F64,
        },
        _ => Kind::State {
            values: StateValues::Named(vec!["off".into(), "on".into(), "auto".into()]),
        },
    };
    let every = if shape == Shape::Years { 60 } else { 1 };
    SeriesSpec::new(format!("bench/s{k}/v"), kind, "").expected_interval(Duration::from_secs(every))
}

fn value(k: usize, sec: i64) -> Value {
    match k % 3 {
        0 => Value::F64((sec % 3_600) as f64 + k as f64),
        1 => Value::F64((sec / 10) as f64),
        _ => Value::State(((sec / 600) % 3) as u16),
    }
}

fn config(dir: &Path, clock: &ManualClock) -> StoreConfig {
    let mut env = Env::system();
    env.fs = Arc::new(StdFs);
    env.clock = Arc::new(clock.clone());
    let mut c = StoreConfig::new(dir.to_string_lossy().into_owned(), "Etc/UTC")
        .create_if_missing(true)
        .tree(TreeConfig::default().enabled(true))
        .env(env);
    c.log.min_sync_interval = Duration::ZERO;
    // The log's timers run on the process clock, not the manual one (`env` module docs).
    c.log.seal_interval = Duration::from_secs(1);
    c
}

/// Builds the store unless it exists; the second its event time ends at.
pub(crate) fn build(dir: &Path, a: &Args, series: usize, span: i64, every: i64) -> i64 {
    let end_file = dir.join("end-second");
    if let Ok(s) = std::fs::read_to_string(&end_file) {
        return s.trim().parse().expect("end second");
    }
    let end = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    // The first checkpoint waits, in process time, for 20 s past the manual wall's next quarter-hour.
    let end = end - end.rem_euclid(900) + 15;
    let clock = ManualClock::new(Timestamp((end + 1) * NS));
    let store = block_on(Store::open(config(&dir.join("store"), &clock))).expect("open");
    let ids: Vec<SeriesId> = (0..series)
        .map(|k| block_on(store.define_series(spec(a.shape, k))).expect("define"))
        .collect();
    let t0 = Instant::now();
    let mut batch = Vec::with_capacity(10_000);
    let mut sec = end - span;
    while sec < end {
        for (k, id) in ids.iter().enumerate() {
            batch.push(Reading::new(*id, Timestamp(sec * NS), value(k, sec)));
        }
        sec += every;
        if batch.len() >= 10_000 || sec >= end {
            block_on(store.emit(&batch)).expect("emit");
            batch.clear();
        }
    }
    let written = t0.elapsed();
    let t1 = Instant::now();
    let _ = store.reader().buckets(
        ids[0],
        Timestamp((end - 60) * NS)..Timestamp((end + 1) * NS),
        Resolution::Auto { max_points: 10 },
    );
    let opened = t1.elapsed();
    let t2 = Instant::now();
    let store_dir = dir.join("store");
    let rooted = |d: &Path| {
        kvik_tree::read::newest_root(&kvik_log::fs::StdFs, d, |_| true)
            .is_some_and(|r| !r.parts.is_empty())
    };
    // Seals and the checkpoint wait in process time; the manual clock stands still here, as a step's work is metered
    // on it and a jump under a running step reads as minutes of work to rest for.
    while !rooted(&store_dir) {
        block_on(store.emit(&[Reading::new(ids[0], Timestamp(end * NS), value(0, end))]))
            .expect("emit");
        thread::sleep(Duration::from_millis(200));
    }
    block_on(store.shutdown()).expect("shutdown");
    println!(
        "build: written {:.1} s, reader opened {:.1} s, checkpoint and shutdown {:.1} s",
        written.as_secs_f64(),
        opened.as_secs_f64(),
        t2.elapsed().as_secs_f64()
    );
    std::fs::write(&end_file, end.to_string()).expect("end file");
    end
}

/// Merges the tree's parts as far as the planner goes, roll-ups included.
fn merge(store: &Path) -> usize {
    use kvik_tree::part::Part;
    use kvik_tree::read::newest_root;
    use kvik_tree::set::{Policy, merge, next_root, plan};
    use kvik_tree::write::{Identity, Opening, TreeFiles};
    let fs: Arc<dyn kvik_log::fs::Fs> = Arc::new(kvik_log::fs::StdFs);
    let root = newest_root(&*fs, store, |_| true).expect("a root");
    let id = Identity {
        generation: root.header.generation,
        reset: root.reset,
        store_id: root.header.store_id,
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos() as i64
        + 30 * DAY * NS;
    let at = Opening {
        mark: root.checkpoint,
        fresh: false,
        wall: now,
        now: Duration::ZERO,
        reset_after: None,
        lost: &kvik_tree::left_out::LeftOut::default(),
        released: false,
    };
    let (mut files, _) = TreeFiles::start(fs, store, id, at, |_| false).expect("start");
    let policy = Policy {
        late_window: 0,
        minute_keep: i64::MAX / 4,
    };
    let params = kvik_tree::Params::new(kvik_tree::Kind::Gauge, None);
    // Decoded once; each merge is given the live parts that overlap its periods, as the root it checks against.
    let mut decoded: std::collections::BTreeMap<u64, Part> = files
        .read_parts()
        .into_iter()
        .map(|(r, p)| (r.file_id, p.expect("a part")))
        .collect();
    let mut n = 0;
    while let Some(p) = plan(files.root(), now, &policy).into_iter().next() {
        let root = files.root().clone();
        let mut near = root.clone();
        near.parts.retain(|r| {
            p.inputs.contains(&r.file_id)
                || p.periods.iter().any(|&(s, l)| {
                    r.period_start < s + l as i64 && s < r.period_start + r.period_len as i64
                })
        });
        let parts: Vec<Part> = near
            .parts
            .iter()
            .map(|r| decoded[&r.file_id].clone())
            .collect();
        let mut out = merge(&near, &parts, &p, &root.header, |_| Some(params)).expect("merge");
        for o in &mut out {
            o.header.file_id = files.take_file_id();
        }
        for i in &p.inputs {
            decoded.remove(i);
        }
        for o in &out {
            decoded.insert(o.header.file_id, o.clone());
        }
        let written = files.write_parts(&out).expect("write parts");
        files
            .publish(next_root(&root, &p, &[], now), written, now, Duration::ZERO)
            .expect("publish");
        n += 1;
    }
    let unlinked = files.remove_retired(kvik_tree::write::GRACE * 2);
    let root = files.root();
    println!(
        "merged (unlinked {unlinked} retired parts, as a writer past GRACE does): {n} merges, {} live parts, {} covered ranges",
        root.parts.len(),
        root.covered.len()
    );
    n
}

fn main() {
    let a = args();
    let (series, span, every, name) = match a.shape {
        Shape::Years => (1, a.years * 365 * DAY, 60, format!("years-{}", a.years)),
        Shape::Day37 => (37, a.days * DAY, 1, format!("day37-{}", a.days)),
    };
    let dir = a.dir.join(format!("tree-reads-{name}"));
    std::fs::create_dir_all(&dir).expect("dir");
    let end = build(&dir, &a, series, span, every);
    let store = dir.join("store");
    if a.merge {
        merge(&store);
    }
    let to = Timestamp((end + 1) * NS);
    if a.calendar {
        calendar(&store, &name, a.runs, a.quiet_ms);
        return;
    }
    if a.windows {
        windows(&store, &name, to, a.runs, a.quiet_ms);
        return;
    }
    let mut charts: Vec<(&str, i64)> = Vec::new();
    if a.shape == Shape::Years {
        if a.years >= 10 {
            charts.push(("ten years", 10 * 365 * DAY));
        }
        if a.years >= 2 {
            charts.push(("two years", 2 * 365 * DAY));
        }
    }
    charts.extend([("year", 365 * DAY), ("week", 7 * DAY)]);
    if a.shape == Shape::Years {
        charts.extend([("day", DAY), ("ten minutes", 600)]);
    }
    let auto = Resolution::Auto { max_points: POINTS };
    if a.shape == Shape::Day37 {
        day_charts(&store, &name, series, to, a.runs);
    }
    for (label, len) in charts {
        let range = to + Span::from_secs(-len)..to;
        let t0 = Instant::now();
        let reader =
            Reader::open(ReaderConfig::new(store.to_string_lossy().into_owned())).expect("reader");
        let ids: Vec<SeriesId> = (0..series)
            .map(|k| reader.series(format!("bench/s{k}/v")).expect("a series").id)
            .collect();
        let opened = t0.elapsed();
        let read0 = proc_field("/proc/self/io", "rchar:");
        let t1 = Instant::now();
        let charts = reader.buckets_of(&ids, range.clone(), auto).expect("chart");
        let first = t1.elapsed();
        let first_read = proc_field("/proc/self/io", "rchar:") - read0;
        let mut best = Duration::MAX;
        let mut best_read = 0;
        for _ in 0..a.runs {
            let r0 = proc_field("/proc/self/io", "rchar:");
            let t = Instant::now();
            reader.buckets_of(&ids, range.clone(), auto).expect("chart");
            let e = t.elapsed();
            if e < best {
                best = e;
                best_read = proc_field("/proc/self/io", "rchar:") - r0;
            }
        }
        let points = match &charts[0] {
            kvik::ChartData::Buckets { buckets, .. } => buckets.len(),
            kvik::ChartData::Facts(f) => f.len(),
            _ => 0,
        };
        println!(
            "{name} {label}: open+refresh {:.1} ms; first {:.1} ms ({:.1} MB read); warm best of {} {:.2} ms ({:.1} MB read); {points} points a series; peak {} MiB",
            opened.as_secs_f64() * 1e3,
            first.as_secs_f64() * 1e3,
            first_read as f64 / 1e6,
            a.runs,
            best.as_secs_f64() * 1e3,
            best_read as f64 / 1e6,
            proc_field("/proc/self/status", "VmHWM:") / 1024,
        );
    }
}

/// The dashboard's day: `Auto { max_points: 1_500 }` over the last 24 h, one series, every series a call each, and
/// every series in one call; each first on a fresh reader, then the best of `runs`.
fn day_charts(store: &Path, name: &str, series: usize, to: Timestamp, runs: usize) {
    let auto = Resolution::Auto { max_points: 1_500 };
    let range = to + Span::from_secs(-DAY)..to;
    type Read<'a> = &'a dyn Fn(&Reader, &[SeriesId]);
    let one: Read<'_> = &|r, ids| {
        r.buckets(ids[0], range.clone(), auto).expect("chart");
    };
    let each: Read<'_> = &|r, ids| {
        for id in ids {
            r.buckets(*id, range.clone(), auto).expect("chart");
        }
    };
    let all: Read<'_> = &|r, ids| {
        r.buckets_of(ids, range.clone(), auto).expect("chart");
    };
    for (label, read) in [
        ("day 1 series", one),
        ("day all series a call each", each),
        ("day all series one call", all),
    ] {
        let reader =
            Reader::open(ReaderConfig::new(store.to_string_lossy().into_owned())).expect("reader");
        let ids: Vec<SeriesId> = (0..series)
            .map(|k| reader.series(format!("bench/s{k}/v")).expect("a series").id)
            .collect();
        let r0 = proc_field("/proc/self/io", "rchar:");
        let t = Instant::now();
        read(&reader, &ids);
        let first = t.elapsed();
        let first_read = proc_field("/proc/self/io", "rchar:") - r0;
        let (mut best, mut best_read) = (Duration::MAX, 0);
        for _ in 0..runs {
            let r0 = proc_field("/proc/self/io", "rchar:");
            let t = Instant::now();
            read(&reader, &ids);
            let e = t.elapsed();
            if e < best {
                best = e;
                best_read = proc_field("/proc/self/io", "rchar:") - r0;
            }
        }
        println!(
            "{name} {label}: first {:.1} ms ({:.1} MB read); warm best of {runs} {:.2} ms ({:.2} MB read)",
            first.as_secs_f64() * 1e3,
            first_read as f64 / 1e6,
            best.as_secs_f64() * 1e3,
            best_read as f64 / 1e6,
        );
    }
}

/// Window reads (`window_of`, `Aggregate::Avg`, one series) ending a quarter of a minute off the minutes, from five
/// minutes to 30 days: the crossover between the fact path and the tree, and budget S8 at 30 days. With `quiet_ms`
/// the reader sleeps that long before every call, so none is served from a held root (`LIST_EVERY`).
fn windows(store: &Path, name: &str, to: Timestamp, runs: usize, quiet_ms: u64) {
    let reader =
        Reader::open(ReaderConfig::new(store.to_string_lossy().into_owned())).expect("reader");
    let ids = vec![reader.series("bench/s0/v").expect("a series").id];
    let end = to + Span::from_secs(-(DAY + 15));
    for (label, len) in [
        ("5 min", 300),
        ("30 min", 1_800),
        ("1 h", 3_600),
        ("2 h", 7_200),
        ("6 h", 6 * 3_600),
        ("1 day", DAY),
        ("30 days", 30 * DAY),
    ] {
        let w = kvik::Window::Absolute((end + Span::from_secs(-len)..end).into());
        std::thread::sleep(Duration::from_millis(quiet_ms));
        let t1 = Instant::now();
        reader
            .window_of(&ids, w.clone(), kvik::Aggregate::Avg)
            .expect("window");
        let first = t1.elapsed();
        let mut best = Duration::MAX;
        for _ in 0..runs.max(1) * 5 {
            std::thread::sleep(Duration::from_millis(quiet_ms));
            let t = Instant::now();
            reader
                .window_of(&ids, w.clone(), kvik::Aggregate::Avg)
                .expect("window");
            best = best.min(t.elapsed());
        }
        println!(
            "{name} window {label}: first {:.2} ms; warm best {:.3} ms",
            first.as_secs_f64() * 1e3,
            best.as_secs_f64() * 1e3,
        );
    }
}

/// A year of monthly results (`calendar`, `Aggregate::Avg`, one series, the twelve months before this one, in the
/// site zone), timed as one set: budget S9. `quiet_ms` as in [`windows`].
fn calendar(store: &Path, name: &str, runs: usize, quiet_ms: u64) {
    let reader =
        Reader::open(ReaderConfig::new(store.to_string_lossy().into_owned())).expect("reader");
    let id = reader.series("bench/s0/v").expect("a series").id;
    let year = || {
        std::thread::sleep(Duration::from_millis(quiet_ms));
        let t = Instant::now();
        for k in 1..=12 {
            let w = kvik::Window::calendar(kvik::CalendarWindow::Month(-k));
            reader
                .window(id, w, kvik::Aggregate::Avg)
                .expect("a monthly result");
        }
        t.elapsed()
    };
    let first = year();
    let last = reader.window(
        id,
        kvik::Window::calendar(kvik::CalendarWindow::Month(-1)),
        kvik::Aggregate::Avg,
    );
    println!("{name} last month: {:?}", last.map(|r| r.value));
    let best = (0..runs.max(1) * 5).map(|_| year()).min().expect("a run");
    println!(
        "{name} calendar year of months: first {:.2} ms; warm best {:.3} ms",
        first.as_secs_f64() * 1e3,
        best.as_secs_f64() * 1e3,
    );
}
