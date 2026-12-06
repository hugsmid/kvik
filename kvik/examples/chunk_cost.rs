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

use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kvik::{
    CompactionConfig, Kind, Reading, SeriesId, SeriesSpec, Store, StoreConfig, Timestamp, Value,
    ValueType,
};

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

struct Args {
    dir: PathBuf,
    series: usize,
    seconds: u64,
    seal: u64,
    reps: usize,
}

fn args() -> Args {
    let mut a = Args {
        dir: std::env::temp_dir(),
        series: 38,
        seconds: 1_800,
        seal: 300,
        reps: 3,
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let v = it.next().expect("a value");
        match k.as_str() {
            "--dir" => a.dir = v.into(),
            "--series" => a.series = v.parse().unwrap(),
            "--seconds" => a.seconds = v.parse().unwrap(),
            "--seal" => a.seal = v.parse().unwrap(),
            "--reps" => a.reps = v.parse().unwrap(),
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
