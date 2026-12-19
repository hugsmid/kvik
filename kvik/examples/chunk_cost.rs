//! What the chunk job costs a running store (chunk track design section 8, step 1): the W0 home shape (one reading a
//! call, each series at 1 Hz) with `compaction.enabled` off and then on, in fresh stores.
//!
//! ```sh
//! cargo run --release -p kvik --example chunk_cost -- --dir <scratch dir> \
//!     [--series 38] [--seconds 1800] [--seal 300] [--reps 3]
//! ```
//!
//! Per arm and repetition it prints: write calls, emit-to-acknowledge percentiles (each printed only with at least ten
//! samples beyond it, Q-3612, else the count and maximum), process CPU as a share of one core (from `/proc`), the job's
//! work time over wall time, log bytes, the job's bytes read and written and chunk bytes, each scaled to a day, the
//! added share, runs, facts compacted, lag at the end, the longest step, and the commit path's creation and seal waits
//! on maintenance (count, longest). Then the median of each column over the repetitions. Store directories are
//! removed afterwards.
//!
//! With `--reads`, it instead loads `--hours` of `--series` series at 1 Hz an hour at a time (calls of 10,000), a
//! sealed segment or so an hour, with compaction off and then on, adds a correction a minute to one hour of series 0,
//! and times the query design's read shapes S4 to S6, S10 and S11 through a reader opened after shutdown
//! (`docs/measurements/query-shapes.md`). A third arm runs compaction with `log.release_after` at 100 ms on a stepped
//! clock, waits until the hour segments are released, and times the same shapes over the released prefix.
//! `--before-open <command>` runs the command through `sh -c` before each reader is opened, after its store is shut down,
//! so a cold pass can drop the page cache there (Q-11090); a command that fails stops the run. Only the first call of the
//! first shape after each open starts cold (S4, and S6 on the 32 MiB reader); later shapes and every best and median
//! are warm repeats (Q-11180). `--before-open` without `--reads` is ignored.
//! A platform that cannot drop a file's cached pages releases nothing (spec §7 Release, Q-4331): the arm stops at its
//! first kept read-back and times the shapes over the log.

use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kvik::env::{Env, ManualClock};
use kvik::{
    CompactionConfig, Kind, Outcome, Position, Reader, ReaderConfig, Reading, SeriesId, SeriesSpec,
    Store, StoreConfig, Timestamp, Value, ValueType, View,
};

const NS: i64 = 1_000_000_000;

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
        thread::park();
    }
}

/// The rig's options.
pub struct Args {
    pub(crate) dir: PathBuf,
    pub(crate) series: usize,
    pub(crate) seconds: u64,
    pub(crate) seal: u64,
    pub(crate) reps: usize,
    pub(crate) reads: bool,
    pub(crate) hours: i64,
    pub(crate) runs: usize,
    pub(crate) before_open: Option<String>,
}

fn args() -> Args {
    parse(std::env::args().skip(1))
}

/// The options after the program name.
pub(crate) fn parse(mut it: impl Iterator<Item = String>) -> Args {
    let mut a = Args {
        dir: std::env::temp_dir(),
        series: 38,
        seconds: 1_800,
        seal: 300,
        reps: 3,
        reads: false,
        hours: 26,
        runs: 20,
        before_open: None,
    };
    while let Some(k) = it.next() {
        if k == "--reads" {
            a.reads = true;
            continue;
        }
        let v = it.next().expect("a value");
        match k.as_str() {
            "--dir" => a.dir = v.into(),
            "--series" => a.series = v.parse().unwrap(),
            "--seconds" => a.seconds = v.parse().unwrap(),
            "--seal" => a.seal = v.parse().unwrap(),
            "--reps" => a.reps = v.parse().unwrap(),
            "--hours" => a.hours = v.parse().unwrap(),
            "--runs" => a.runs = v.parse().unwrap(),
            "--before-open" => a.before_open = Some(v),
            other => panic!("unknown option {other}"),
        }
    }
    a
}

fn wall_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// The process's CPU time from `/proc/self/stat` (user and system), in clock ticks of 10 ms.
fn cpu() -> Duration {
    let s = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let rest = s.rsplit_once(')').map_or("", |r| r.1);
    let f: Vec<&str> = rest.split_whitespace().collect();
    let field = |i: usize| f.get(i).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
    let ticks = field(11) + field(12);
    Duration::from_millis(ticks * 10)
}

/// A percentile printed only with at least ten samples beyond it (Q-3612).
fn pct(sorted: &[Duration], p: f64) -> String {
    let beyond = (sorted.len() as f64 * (1.0 - p)).floor();
    if beyond < 10.0 {
        return "-".into();
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    format!("{:.2}", sorted[i].as_secs_f64() * 1e3)
}

fn per_day(bytes: u64, wall: Duration) -> f64 {
    bytes as f64 * 86_400.0 / wall.as_secs_f64() / f64::from(1 << 20)
}

type Row = Vec<f64>;

fn arm(a: &Args, on: bool, rep: usize) -> Row {
    let dir = a
        .dir
        .join(format!("chunk-cost-{on}-{rep}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut config = StoreConfig::new(&dir, "Etc/UTC").create_if_missing(true);
    config.log.seal_interval = Duration::from_secs(a.seal);
    config.compaction = CompactionConfig::default().enabled(on);
    let store = Arc::new(block_on(Store::open(config)).unwrap());
    let ids: Vec<SeriesId> = (0..a.series)
        .map(|i| {
            let spec = SeriesSpec::new(
                format!("w0/s{i}/power"),
                Kind::Gauge {
                    value: ValueType::F64,
                },
                "W",
            );
            block_on(store.define_series(spec)).unwrap()
        })
        .collect();
    let stop = Arc::new(AtomicBool::new(false));
    let lat = Arc::new(Mutex::new(Vec::new()));
    let (cpu0, t0) = (cpu(), Instant::now());
    let threads: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(i, &id)| {
            let (store, stop, lat) = (store.clone(), stop.clone(), lat.clone());
            let offset = Duration::from_millis((i as u64 * 1_000) / a.series as u64);
            thread::spawn(move || {
                thread::sleep(offset);
                let mut next = Instant::now();
                let mut mine = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let r = Reading::new(id, Timestamp(wall_ns()), Value::F64(i as f64));
                    let s = Instant::now();
                    if block_on(store.emit(&[r])).is_err() {
                        break;
                    }
                    mine.push(s.elapsed());
                    next += Duration::from_secs(1);
                    thread::sleep(next.saturating_duration_since(Instant::now()));
                }
                lat.lock().unwrap().extend(mine);
            })
        })
        .collect();
    thread::sleep(Duration::from_secs(a.seconds));
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        let _ = t.join();
    }
    let wall = t0.elapsed();
    let cpu_share = (cpu() - cpu0).as_secs_f64() / wall.as_secs_f64();
    let st = store.stats();
    let m = &st.maintenance;
    let mut l = lat.lock().unwrap().clone();
    l.sort_unstable();
    let max = l.last().copied().unwrap_or_default();
    let log_day = per_day(st.log.bytes, wall);
    let added = per_day(m.bytes_written, wall);
    println!(
        "| {} | {rep} | {} | {} | {} | {} | {:.2} | {:.3} | {:.4} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1}% | {} | {} | {} | {:.1} | {}/{:.2} | {}/{:.2} |",
        if on { "on" } else { "off" },
        l.len(),
        pct(&l, 0.5),
        pct(&l, 0.99),
        pct(&l, 0.999),
        max.as_secs_f64() * 1e3,
        cpu_share,
        m.work_time.as_secs_f64() / wall.as_secs_f64(),
        log_day,
        per_day(m.bytes_read, wall),
        added,
        per_day(m.chunk_bytes, wall),
        100.0 * added / log_day.max(f64::MIN_POSITIVE),
        m.runs,
        m.rows_compacted,
        m.lag.as_secs(),
        m.longest_step.as_secs_f64() * 1e3,
        m.creation_waits.count,
        m.creation_waits.longest.as_secs_f64() * 1e3,
        m.seal_waits.count,
        m.seal_waits.longest.as_secs_f64() * 1e3,
    );
    block_on(store.shutdown()).unwrap();
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    vec![
        l.len() as f64,
        max.as_secs_f64() * 1e3,
        cpu_share,
        log_day,
        added,
        m.runs as f64,
    ]
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn main() {
    let a = args();
    if a.reads {
        println!("{}", shapes_table(&a));
        return;
    }
    println!(
        "{} series at 1 Hz, one reading a call; {} s an arm, seal every {} s, {} repetition(s)\n",
        a.series, a.seconds, a.seal, a.reps
    );
    println!(
        "| Job | Rep | Calls | p50 ms | p99 ms | p99.9 ms | max ms | CPU (core) | job work/wall | log MiB/day | job read MiB/day | job written MiB/day | chunk MiB/day | added | runs | facts | lag s | longest step ms | creation waits n/max ms | seal waits n/max ms |"
    );
    println!(
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
    );
    for on in [false, true] {
        let rows: Vec<Row> = (0..a.reps).map(|r| arm(&a, on, r)).collect();
        let col = |i: usize| median(rows.iter().map(|r| r[i]).collect());
        println!(
            "| {} median | | {:.0} | | | | {:.2} | {:.3} | | {:.1} | | {:.1} | | | {:.0} | | | | | |",
            if on { "on" } else { "off" },
            col(0),
            col(1),
            col(2),
            col(3),
            col(4),
            col(5),
        );
    }
}

/// One read shape's timings: the first call on the reader, then the best and median of the rest.
pub struct Timed {
    /// The shape and its arm.
    pub what: String,
    /// The first call on a fresh reader.
    pub first: Duration,
    /// The best of the later calls.
    pub best: Duration,
    /// The median of the later calls.
    pub median: Duration,
    /// Rows the call returned.
    pub rows: u64,
    /// Rows holding a correction's value.
    pub corrected: u64,
    /// Parts read again after their shelf was emptied, over every call ([`kvik::pass_rereads`]).
    pub rereads: u64,
}

/// A store's compaction setting.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Arm {
    /// Compaction off: every read is served by the log.
    Off,
    /// Compaction on.
    On,
    /// Compaction on and the log under the corrections released (`log.release_after`).
    Released,
}

impl Arm {
    fn name(self) -> &'static str {
        match self {
            Arm::Off => "off",
            Arm::On => "on",
            Arm::Released => "released",
        }
    }
}

fn time(what: String, runs: usize, mut call: impl FnMut() -> (u64, u64)) -> Timed {
    let rereads = kvik::pass_rereads();
    let began = Instant::now();
    let (rows, corrected) = call();
    let first = began.elapsed();
    let mut later: Vec<Duration> = (0..runs.max(1))
        .map(|_| {
            let b = Instant::now();
            assert_eq!(call(), (rows, corrected), "{what}: a call's rows changed");
            b.elapsed()
        })
        .collect();
    later.sort_unstable();
    Timed {
        what,
        first,
        best: later[0],
        median: later[later.len() / 2],
        rows,
        corrected,
        rereads: kvik::pass_rereads() - rereads,
    }
}

fn note(what: String, rows: u64) -> Timed {
    Timed {
        what,
        first: Duration::ZERO,
        best: Duration::ZERO,
        median: Duration::ZERO,
        rows,
        corrected: 0,
        rereads: 0,
    }
}

fn count_facts(r: &Reader, id: SeriesId, from: i64, to: i64, view: View) -> (u64, u64) {
    r.facts(id, Timestamp(from)..Timestamp(to), view)
        .unwrap()
        .map(|f| f.unwrap())
        .fold((0, 0), |(n, c), f| {
            (n + 1, c + u64::from(f.value == Value::F64(-1.0)))
        })
}

fn last_position(ack: &kvik::Ack) -> Option<Position> {
    ack.outcomes.iter().rev().find_map(|o| match o {
        Outcome::Recorded { position, .. } => Some(*position),
        _ => None,
    })
}

/// Reopens the loaded store and steps its clock until `hours` segments are released, a read-back keeps its cache or
/// ten minutes pass; returns the released segments and kept read-backs. The reopen is for the registry seed (spec §7 Release item 8): a quiet running store holds every segment after
/// the first on it (Q-10196). Release retries a held segment after 60 s of process time, so each step waits that out.
/// A kept cache holds its holder for the process run (Q-4531), so waiting longer releases nothing.
fn release_hours(config: StoreConfig, clock: &ManualClock, hours: u64) -> (u64, u64) {
    let store = block_on(Store::open(config)).unwrap();
    clock.advance(Duration::from_secs(10 * 3_600));
    let began = Instant::now();
    let waiting =
        |m: &kvik::MaintenanceStats| m.released_segments < hours && m.read_back_cache_kept == 0;
    while waiting(&store.stats().maintenance) && began.elapsed() < Duration::from_secs(600) {
        block_on(store.emit(&[])).ok();
        thread::sleep(Duration::from_secs(61));
        clock.advance(Duration::from_secs(2 * 3_600));
    }
    let m = store.stats().maintenance;
    block_on(store.shutdown()).unwrap();
    (m.released_segments, m.read_back_cache_kept)
}

fn before_open(a: &Args) {
    if let Some(cmd) = &a.before_open {
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .status()
            .expect("the --before-open command starts");
        assert!(status.success(), "--before-open command failed: {status}");
    }
}

/// Loads a store and times S4 to S6, S10 and S11 on it at `arm`, then S5 and S6 again under the least memory cap.
pub fn shapes(a: &Args, arm: Arm) -> Vec<Timed> {
    let on = arm != Arm::Off;
    let dir = a
        .dir
        .join(format!("query-shapes-{}-{}", arm as u8, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // The released arm's engine clock is stepped past the hour of grace, the hold and the lease expiry (spec §7
    // Release, Leases); the lease table first sees a lease at a step, so the clock must move on after it.
    let clock = ManualClock::new(Timestamp(wall_ns()));
    let env = if arm == Arm::Released {
        let mut e = Env::system();
        e.clock = Arc::new(clock.clone());
        e
    } else {
        Env::system()
    };
    let config = || {
        let mut c = StoreConfig::new(&dir, "Etc/UTC")
            .create_if_missing(true)
            .env(env.clone());
        c.log.min_sync_interval = Duration::ZERO;
        c.log.seal_interval = Duration::from_millis(500);
        c.log.release_after = (arm == Arm::Released).then_some(Duration::from_millis(100));
        c.compaction = CompactionConfig::default().enabled(on);
        c
    };
    let store = block_on(Store::open(config())).unwrap();
    let ids: Vec<SeriesId> = (0..a.series)
        .map(|i| {
            let spec = SeriesSpec::new(
                format!("q/s{i}/power"),
                Kind::Gauge {
                    value: ValueType::F64,
                },
                "W",
            );
            block_on(store.define_series(spec)).unwrap()
        })
        .collect();
    let end = wall_ns() / NS - 60;
    let start = end - a.hours * 3_600;
    let mut before = None;
    for h in 0..a.hours {
        let mut batch = Vec::with_capacity(3_600 * ids.len());
        for s in start + h * 3_600..start + (h + 1) * 3_600 {
            for (i, id) in ids.iter().enumerate() {
                batch.push(Reading::new(
                    *id,
                    Timestamp(s * NS),
                    Value::F64((s + i as i64) as f64),
                ));
            }
        }
        for part in batch.chunks(10_000) {
            before = last_position(&block_on(store.emit(part)).unwrap()).or(before);
        }
        // Each hour batch in a segment of its own: the seal timer runs on process time.
        thread::sleep(Duration::from_millis(600));
    }
    let before = before.expect("a recorded reading");
    let before_time = if arm == Arm::Released {
        let t = clock.wall().0;
        clock.advance(Duration::from_secs(1));
        t
    } else {
        let t = wall_ns();
        thread::sleep(Duration::from_millis(5));
        t
    };
    let hour = end - 7_200;
    let fixes: Vec<Reading> = (hour..hour + 3_600)
        .step_by(60)
        .map(|s| Reading::new(ids[0], Timestamp(s * NS), Value::F64(-1.0)))
        .collect();
    block_on(store.emit(&fixes)).unwrap();
    thread::sleep(Duration::from_millis(600));
    let total = (a.hours * 3_600) as u64 * ids.len() as u64;
    let settled = |m: &kvik::MaintenanceStats| !on || m.rows_compacted >= total && m.lag.is_zero();
    let began = Instant::now();
    while !settled(&store.stats().maintenance) && began.elapsed() < Duration::from_secs(600) {
        block_on(store.emit(&[])).ok();
        thread::sleep(Duration::from_millis(200));
    }
    let m = store.stats().maintenance;
    // Rows compaction has not reached are served by the log: the table reports them beside the timings.
    let (compacted, lag) = (m.rows_compacted, m.lag);
    block_on(store.shutdown()).unwrap();
    drop(store);
    let released = (arm == Arm::Released).then(|| release_hours(config(), &clock, a.hours as u64));
    before_open(a);
    let r = Reader::open(ReaderConfig::new(&dir).env(env.clone())).unwrap();
    let arm = arm.name();
    let id = ids[0];
    let (h0, h1) = (hour * NS, (hour + 3_600) * NS - 1);
    let mut out = vec![
        time(format!("S4 one hour, compaction {arm}"), a.runs, || {
            count_facts(&r, id, h0, h1, View::Current)
        }),
        time(format!("S6 last 24 h, compaction {arm}"), a.runs, || {
            count_facts(
                &r,
                id,
                (end - 86_400).max(start) * NS,
                end * NS,
                View::Current,
            )
        }),
        time(
            format!("S5 whole series, compaction {arm}"),
            a.runs.min(5),
            || count_facts(&r, id, start * NS, end * NS, View::Current),
        ),
    ];
    let mut k = 0;
    out.push(time(format!("S10 at, compaction {arm}"), a.runs, || {
        k += 1;
        let t = start + (k * 7_919) % (end - start);
        (
            u64::from(
                r.at(id, Timestamp(t * NS), View::Current)
                    .unwrap()
                    .is_some(),
            ),
            0,
        )
    }));
    out.push(time(
        format!("S11 as-of position, compaction {arm}"),
        a.runs,
        || count_facts(&r, id, h0, h1, View::AsOf(before)),
    ));
    out.push(time(
        format!("S11 as-of time, compaction {arm}"),
        a.runs,
        || count_facts(&r, id, h0, h1, View::AsOfTime(Timestamp(before_time))),
    ));
    drop(r);
    before_open(a);
    let least = Reader::open(ReaderConfig::new(&dir).env(env.clone()).memory(32 << 20)).unwrap();
    out.push(time(
        format!("S6 last 24 h at 32 MiB, compaction {arm}"),
        a.runs,
        || {
            count_facts(
                &least,
                id,
                (end - 86_400).max(start) * NS,
                end * NS,
                View::Current,
            )
        },
    ));
    out.push(time(
        format!("S5 whole series at 32 MiB, compaction {arm}"),
        a.runs.min(5),
        || count_facts(&least, id, start * NS, end * NS, View::Current),
    ));
    out.push(note(format!("rows compacted, compaction {arm}"), compacted));
    if on {
        out.push(note(
            format!("rows not compacted, compaction {arm}"),
            total.saturating_sub(compacted),
        ));
        out.push(note(
            format!("compaction lag s, compaction {arm}"),
            lag.as_secs(),
        ));
    }
    if let Some((n, kept)) = released {
        out.push(note(format!("segments released, compaction {arm}"), n));
        out.push(note(
            format!("read-backs with the cache kept, compaction {arm}"),
            kept,
        ));
    }
    drop(least);
    let _ = std::fs::remove_dir_all(&dir);
    out
}

/// The markdown table of [`shapes`] at both compaction settings.
pub fn shapes_table(a: &Args) -> String {
    let mut t = format!(
        "{} series at 1 Hz, {} hours, about a sealed segment an hour; {} timed calls after the first\n\n\
         {}| Shape | Rows | Corrected | First ms | Best ms | Median ms | Best rows/s | Re-reads |\n|---|---:|---:|---:|---:|---:|---:|---:|\n",
        a.series,
        a.hours,
        a.runs,
        a.before_open.as_ref().map_or(String::new(), |c| format!(
            "`{c}` run before each reader open; only the first call of S4 and of S6 at 32 MiB starts cold, \
             later shapes and every best and median are warm\n\n"
        ))
    );
    for arm in [Arm::Off, Arm::On, Arm::Released] {
        for s in shapes(a, arm) {
            let ms = |d: Duration| d.as_secs_f64() * 1e3;
            let rate = if s.best.is_zero() {
                "-".to_string()
            } else {
                format!("{:.0}", s.rows as f64 / s.best.as_secs_f64())
            };
            t += &format!(
                "| {} | {} | {} | {:.3} | {:.3} | {:.3} | {} | {} |\n",
                s.what,
                s.rows,
                s.corrected,
                ms(s.first),
                ms(s.best),
                ms(s.median),
                rate,
                s.rereads
            );
        }
    }
    t
}
