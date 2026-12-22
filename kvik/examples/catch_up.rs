//! How fast consumers take the readings of an outage: 38 series at 1 Hz for `--seconds`, through 20 consumers.
//!
//! ```sh
//! cargo run --release -p kvik --example catch_up -- --dir <scratch dir> [--mode sent|log] [--consumers 20] \
//!     [--callers 8] [--seconds 600] [--per-call 1] [--interval-us <n>]
//! ```
//!
//! `--mode sent`: the store is up and its consumers are registered, then `--callers` threads emit the readings,
//! `--per-call` a call, each waiting for its acknowledgement. Timed from the first call to the last confirmation.
//! `--mode log`: every consumer confirms one second of readings, so that it has a cursor file; the store is opened
//! again and takes the readings in calls of 1,000 with no consumer taken; it is opened once more and the consumers
//! drain the log. Timed from the end of that open.
//!
//! Consumers select overlapping sets of 1 to 12 series, 62 for 20 consumers, and call `next` then `confirm` for
//! every delivery. `--interval-us` fixes the interval of the sync budget (`docs/spec.md` §3 Group commit): it sets
//! both `log.min_sync_interval` and `log.sync_interval_floor`, and 0 turns the budget off; without it the defaults
//! hold. Prints one row: the rates, the writer's batches and its waits for the budget, and the CPU seconds of each
//! thread name (Linux). The store is created in a directory of its own under `--dir` and removed afterwards.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kvik::{
    Consumer, DeliveryKind, Funnel, Kind, Position, Reading, Select, SeriesId, SeriesSpec, Start,
    Store, StoreConfig, Timestamp, Value, ValueType,
};

const SERIES: usize = 38;
const SECOND: i64 = 1_000_000_000;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// The readings are sent once the consumers are registered.
    Sent,
    /// The readings are in the log when the store is opened.
    Log,
}

pub(crate) struct Args {
    pub(crate) dir: PathBuf,
    pub(crate) mode: Mode,
    pub(crate) consumers: usize,
    pub(crate) callers: usize,
    pub(crate) seconds: usize,
    pub(crate) per_call: usize,
    /// The interval of the sync budget; the defaults hold without it.
    pub(crate) interval_us: Option<u64>,
}

/// What one consumer was handed.
pub(crate) struct Received {
    /// Readings of the backlog on its series.
    pub(crate) owed: usize,
    /// The last position it had confirmed before the backlog.
    pub(crate) confirmed: Option<Position>,
    /// The positions handed out, in order, each confirmed before the next.
    pub(crate) positions: Vec<Position>,
}

pub(crate) struct Report {
    pub(crate) readings: usize,
    /// The open before the drain; zero in [`Mode::Sent`].
    pub(crate) opened: Duration,
    /// Until the last call was acknowledged; zero in [`Mode::Log`].
    pub(crate) sent: Duration,
    /// Until the last consumer confirmed its last delivery.
    pub(crate) took: Duration,
    pub(crate) batches: u64,
    pub(crate) sync_holds: u64,
    pub(crate) sync_hold_time: Duration,
    pub(crate) sync_interval: Duration,
    pub(crate) sync_time: Option<Duration>,
    /// CPU seconds by thread name.
    pub(crate) cpu: BTreeMap<String, f64>,
    pub(crate) consumers: Vec<Received>,
}

/// The series of each consumer.
fn routes(n: usize) -> Vec<Vec<usize>> {
    const WIDE: [usize; 12] = [0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14];
    (0..n)
        .map(|i| match (i % 5, i / 5) {
            (0, 0) => WIDE.to_vec(),
            (0, k) => (0..=k % 3)
                .flat_map(|g| WIDE.chunks(3).nth((k + g) % 4).unwrap().to_vec())
                .collect(),
            (1, _) => vec![16, 17],
            (2, _) => vec![20, 22, 30],
            (3, _) => vec![36, 37],
            _ => vec![32],
        })
        .collect()
}

/// CPU seconds of this process's threads, by name.
fn cpu() -> BTreeMap<String, f64> {
    let mut m = BTreeMap::new();
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return m;
    };
    for t in tasks.flatten() {
        let Ok(s) = std::fs::read_to_string(t.path().join("stat")) else {
            continue;
        };
        let (Some(a), Some(b)) = (s.find('('), s.rfind(')')) else {
            continue;
        };
        let ticks: f64 = s[b + 2..]
            .split_whitespace()
            .skip(11)
            .take(2)
            .filter_map(|v| v.parse::<f64>().ok())
            .sum();
        *m.entry(s[a + 1..b].to_string()).or_default() += ticks / 100.0;
    }
    m
}

fn open(dir: &Path, a: &Args) -> Store {
    let mut c = StoreConfig::new(dir, "Etc/UTC").create_if_missing(true);
    if let Some(us) = a.interval_us {
        c.log.min_sync_interval = Duration::from_micros(us);
        c.log.sync_interval_floor = c.log.min_sync_interval;
    }
    block_on(Store::open(c)).unwrap()
}

fn attach(store: &Store, k: usize, sel: &[SeriesId]) -> Consumer {
    let c = block_on(store.consumer(&format!("c{k}"), Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(sel.to_vec())))).unwrap();
    c
}

fn take(c: &mut Consumer, n: usize, into: &mut Vec<Position>) {
    while into.len() < n {
        let d = block_on(c.next()).expect("the store is open");
        if let DeliveryKind::Fact(f) = &d.kind {
            into.push(f.position);
        }
        block_on(c.confirm(d.id)).unwrap();
    }
}

pub(crate) fn run(a: &Args) -> Report {
    let dir = a.dir.join(format!("catch-up-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut store = open(&dir, a);
    let ids: Vec<SeriesId> = (0..SERIES)
        .map(|i| {
            let kind = Kind::Gauge {
                value: ValueType::F64,
            };
            let spec = SeriesSpec::new(format!("load/s{i}/power"), kind, "W");
            block_on(store.define_series(spec)).unwrap()
        })
        .collect();
    let selected: Vec<Vec<SeriesId>> = routes(a.consumers)
        .iter()
        .map(|r| r.iter().map(|&i| ids[i]).collect())
        .collect();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64);
    // The readings of the `ago`th second before now.
    let second = |ago: usize| {
        let t = now - ago as i64 * SECOND;
        ids.iter().enumerate().map(move |(i, id)| {
            let at = Timestamp(t + i as i64 * SECOND / 1_000);
            Reading::new(*id, at, Value::F64((ago * 7 % 31) as f64))
        })
    };
    let backlog: Vec<Reading> = (1..=a.seconds).rev().flat_map(second).collect();

    let mut confirmed = vec![None; a.consumers];
    let mut opened = Duration::ZERO;
    if a.mode == Mode::Log {
        let cs: Vec<Consumer> = selected
            .iter()
            .enumerate()
            .map(|(k, s)| attach(&store, k, s))
            .collect();
        block_on(store.emit(&second(a.seconds + 1).collect::<Vec<_>>())).unwrap();
        for (k, mut c) in cs.into_iter().enumerate() {
            let mut first = Vec::new();
            take(&mut c, selected[k].len(), &mut first);
            confirmed[k] = first.last().copied();
        }
        block_on(store.shutdown()).unwrap();
        store = open(&dir, a);
        for c in backlog.chunks(1_000) {
            block_on(store.emit(c)).unwrap();
        }
        block_on(store.shutdown()).unwrap();
        let t = Instant::now();
        store = open(&dir, a);
        opened = t.elapsed();
    }

    let callers = if a.mode == Mode::Sent { a.callers } else { 0 };
    let ready = Arc::new(Barrier::new(a.consumers + 1));
    // Threads stay until their CPU is read.
    let done = Arc::new(Barrier::new(a.consumers + callers + 1));
    let leave = Arc::new(Barrier::new(a.consumers + callers + 1));
    let (cpu0, mut start) = (cpu(), Instant::now());
    let consumers: Vec<_> = selected
        .into_iter()
        .enumerate()
        .map(|(k, sel)| {
            let (store, owed) = (store.clone(), sel.len() * a.seconds);
            let (ready, done, leave) = (ready.clone(), done.clone(), leave.clone());
            let wait = a.mode == Mode::Sent;
            let work = move || {
                let mut c = attach(&store, k, &sel);
                if wait {
                    ready.wait();
                }
                let mut positions = Vec::with_capacity(owed);
                take(&mut c, owed, &mut positions);
                let end = Instant::now();
                done.wait();
                leave.wait();
                while let Some(d) = c.try_next().unwrap() {
                    if let DeliveryKind::Fact(f) = &d.kind {
                        positions.push(f.position);
                    }
                    block_on(c.confirm(d.id)).unwrap();
                }
                (owed, positions, end)
            };
            thread::Builder::new()
                .name("consumer".into())
                .spawn(work)
                .unwrap()
        })
        .collect();
    if a.mode == Mode::Sent {
        ready.wait();
        start = Instant::now();
    }
    let before = store.stats().ingest;
    let backlog = Arc::new(backlog);
    let next = Arc::new(AtomicUsize::new(0));
    let callers: Vec<_> = (0..callers)
        .map(|_| {
            let (store, backlog, next) = (store.clone(), backlog.clone(), next.clone());
            let (done, leave, n) = (done.clone(), leave.clone(), a.per_call);
            let work = move || {
                loop {
                    let i = next.fetch_add(n, Ordering::Relaxed);
                    if i >= backlog.len() {
                        break;
                    }
                    let call = &backlog[i..(i + n).min(backlog.len())];
                    block_on(store.emit(call)).unwrap();
                }
                let end = Instant::now();
                done.wait();
                leave.wait();
                end
            };
            thread::Builder::new()
                .name("caller".into())
                .spawn(work)
                .unwrap()
        })
        .collect();
    done.wait();
    let (mut used, stats) = (cpu(), store.stats());
    for (k, v) in &mut used {
        *v -= cpu0.get(k).copied().unwrap_or(0.0);
    }
    leave.wait();
    let sent = callers
        .into_iter()
        .map(|c| c.join().unwrap() - start)
        .max()
        .unwrap_or_default();
    let mut took = sent;
    let consumers = consumers
        .into_iter()
        .zip(confirmed)
        .map(|(c, confirmed)| {
            let (owed, positions, end) = c.join().unwrap();
            took = took.max(end - start);
            Received {
                owed,
                confirmed,
                positions,
            }
        })
        .collect();
    block_on(store.shutdown()).unwrap();
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Report {
        readings: backlog.len(),
        opened,
        sent,
        took,
        batches: stats.ingest.batches - before.batches,
        sync_holds: stats.ingest.sync_holds - before.sync_holds,
        sync_hold_time: stats
            .ingest
            .sync_hold_time
            .saturating_sub(before.sync_hold_time),
        sync_interval: stats.log.sync_interval,
        sync_time: stats.log.sync_time,
        cpu: used,
        consumers,
    }
}

fn args() -> Args {
    let mut a = Args {
        dir: std::env::temp_dir(),
        mode: Mode::Sent,
        consumers: 20,
        callers: 8,
        seconds: 600,
        per_call: 1,
        interval_us: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let v = it.next().unwrap_or_else(|| panic!("{k} needs a value"));
        let n = || {
            v.parse::<usize>()
                .unwrap_or_else(|_| panic!("{k}: a number"))
        };
        match k.as_str() {
            "--dir" => a.dir = PathBuf::from(&v),
            "--mode" => {
                a.mode = match v.as_str() {
                    "sent" => Mode::Sent,
                    "log" => Mode::Log,
                    _ => panic!("--mode is sent or log"),
                }
            }
            "--consumers" => a.consumers = n(),
            "--callers" => a.callers = n(),
            "--seconds" => a.seconds = n(),
            "--per-call" => a.per_call = n(),
            "--interval-us" => a.interval_us = Some(n() as u64),
            _ => panic!("unknown argument {k}"),
        }
    }
    assert!(a.callers > 0 && a.per_call > 0 && a.seconds > 0);
    a
}

fn main() {
    let a = args();
    let r = run(&a);
    for c in &r.consumers {
        let from = c.positions.first().copied();
        assert!(c.positions.len() == c.owed && from > c.confirmed);
    }
    let deliveries: usize = r.consumers.iter().map(|c| c.positions.len()).sum();
    let took = r.took.as_secs_f64();
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let cpu: Vec<String> = r.cpu.iter().map(|(k, v)| format!("{k} {v:.2}")).collect();
    println!(
        "| mode | consumers | callers | readings a call | readings | deliveries | open s | sent s | took s \
         | readings/s | deliveries/s | batches | sync holds | hold s | hold % | interval ms | sync ms | CPU s |"
    );
    println!(
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|"
    );
    println!(
        "| {:?} | {} | {} | {} | {} | {deliveries} | {:.3} | {:.3} | {took:.3} | {:.0} | {:.0} | {} | {} | {:.3} \
         | {:.0} | {:.2} | {} | {} |",
        a.mode,
        a.consumers,
        a.callers,
        a.per_call,
        r.readings,
        r.opened.as_secs_f64(),
        r.sent.as_secs_f64(),
        r.readings as f64 / took,
        deliveries as f64 / took,
        r.batches,
        r.sync_holds,
        r.sync_hold_time.as_secs_f64(),
        100.0 * r.sync_hold_time.as_secs_f64() / took,
        ms(r.sync_interval),
        r.sync_time.map_or("-".into(), |d| format!("{:.3}", ms(d))),
        cpu.join(", "),
    );
}
