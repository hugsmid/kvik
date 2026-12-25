//! Measurements, not tests (Q-13449): what a gate's start costs the writer. Each prints the time of a `watch` and the
//! longest `emit` of a second thread emitting throughout it, or a start of thirty gates. Run in release with
//! `--ignored --nocapture --test-threads=1`; the environment narrows the grid:
//! `GATE_SEED_DAYS` days of history, a reading a minute (0 is 25 hours); `GATE_SEED_WIDTHS`, `GATE_SEED_CADENCES` and
//! `GATE_SEED_HOLDS` comma lists of seconds, and `GATE_SEED_AWAY` of the time away before a start; `GATE_SEED_DIR` a scratch directory for a store on a disk, sealed and
//! compacted, with the page cache dropped before its cold row where the platform lets it.

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::durable::gauge;
use common::{block_on, config_on, start};
use kvik::env::{Env, ManualClock, StdFs};
use kvik::{
    Aggregate, Backend, CompactionConfig, Consumer, DeliveryKind, Gate, Input, Level, Reading,
    ReplayMax, Select, SeriesId, Start, Store, StoreConfig, Timestamp, Value,
};

const MINUTE: i64 = 60_000_000_000;
const DAY: u64 = 86_400;

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn list(name: &str, default: &[u64]) -> Vec<u64> {
    var(name).map_or_else(
        || default.to_vec(),
        |v| v.split(',').map(|x| x.parse().expect("seconds")).collect(),
    )
}

fn days() -> u64 {
    var("GATE_SEED_DAYS").map_or(0, |d| d.parse().expect("days"))
}

/// The store's configuration: in memory, or under `GATE_SEED_DIR`. Commits are not paced, so an `emit` alone costs what
/// it takes.
fn config(name: &str, clock: &ManualClock) -> StoreConfig {
    let Some(dir) = var("GATE_SEED_DIR") else {
        let mut c = config_on(Backend::Durable, name, clock);
        c.log.min_sync_interval = Duration::ZERO;
        return c;
    };
    let mut env = Env::system();
    env.fs = Arc::new(StdFs);
    env.clock = Arc::new(clock.clone());
    let mut c = StoreConfig::new(format!("{dir}/{name}"), "Etc/UTC")
        .create_if_missing(true)
        .env(env);
    c.log.min_sync_interval = Duration::ZERO;
    c.log.seal_interval = secs(1);
    c.compaction = CompactionConfig::default().enabled(true);
    c
}

/// A reading a minute for each series: all but the last 25 hours an hour to a batch, then a minute to a batch.
fn load(s: &Store, clock: &ManualClock, ids: &[SeriesId], minutes: u64) {
    let near = minutes.min(25 * 60);
    let mut m = 0u64;
    while m < minutes {
        let step = if minutes - m > near { 60 } else { 1 };
        clock.advance(secs(60 * step));
        let now = clock.wall().0;
        let batch: Vec<Reading> = (0..step)
            .flat_map(|k| {
                let t = Timestamp(now - (step - 1 - k) as i64 * MINUTE);
                let v = Value::F64(((m + k) % 100) as f64);
                ids.iter().map(move |id| Reading::new(*id, t, v.clone()))
            })
            .collect();
        block_on(s.emit(&batch)).unwrap();
        m += step;
    }
}

/// Waits, on a disk, until the sealed history is in chunks.
fn settle(s: &Store, other: SeriesId, clock: &ManualClock) {
    if var("GATE_SEED_DIR").is_none() {
        return;
    }
    let began = Instant::now();
    let mut last = (0, Instant::now());
    while began.elapsed() < secs(300) && last.1.elapsed() < secs(10) {
        block_on(s.emit(&[Reading::new(other, clock.wall(), Value::F64(0.0))])).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let rows = s.stats().maintenance.rows_compacted;
        if rows != last.0 {
            last = (rows, Instant::now());
        }
    }
    println!("rows in chunks: {}", last.0);
}

fn cold() -> bool {
    var("GATE_SEED_DIR").is_some()
        && std::process::Command::new("sh")
            .args(["-c", "sync; echo 3 > /proc/sys/vm/drop_caches"])
            .status()
            .is_ok_and(|s| s.success())
}

fn gate(id: SeriesId, width: u64, cadence: u64, hold: u64) -> Gate {
    let input = Input::window(id, secs(width), Aggregate::Avg).cadence(secs(cadence));
    Gate::levels(input, [Level::above(50.0).clear(40.0).hold_up(secs(hold))])
}

/// Milliseconds of `f`, and of the longest `emit` in flight during it or after its start.
fn beside(s: &Store, other: SeriesId, clock: &ManualClock, f: impl FnOnce()) -> (f64, f64) {
    let (stop, warm) = (AtomicBool::new(false), AtomicUsize::new(0));
    let emits = Mutex::new(Vec::new());
    let (began, took) = std::thread::scope(|sc| {
        sc.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                let t = Instant::now();
                block_on(s.emit(&[Reading::new(other, clock.wall(), Value::F64(1.0))])).unwrap();
                emits.lock().unwrap().push((t, Instant::now()));
                warm.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_micros(200));
            }
        });
        while warm.load(Ordering::SeqCst) < 20 {
            std::thread::yield_now();
        }
        let t = Instant::now();
        f();
        let took = t.elapsed();
        stop.store(true, Ordering::SeqCst);
        (t, took)
    });
    let worst = emits
        .into_inner()
        .unwrap()
        .into_iter()
        .filter(|(_, e)| *e >= began)
        .map(|(b, e)| e - b)
        .max()
        .unwrap_or_default();
    (ms(took), ms(worst))
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// The least time and the least and largest longest `emit` of three runs, or of the first when it is long.
fn best(mut run: impl FnMut() -> (f64, f64)) -> (f64, f64, f64) {
    let (took, emit) = run();
    let mut b = (took, emit, emit);
    for _ in 0..2 {
        if b.0 > 500.0 {
            break;
        }
        let r = run();
        b = (b.0.min(r.0), b.1.min(r.1), b.2.max(r.1));
    }
    b
}

#[test]
#[ignore = "a measurement"]
fn the_emit_held_back_by_a_watch_over_its_grid() {
    let clock = ManualClock::new(start());
    let s = block_on(Store::open(config("gate-seed-grid", &clock))).unwrap();
    let define = |n: &str| {
        let spec = gauge(n).expected_interval(secs(60));
        block_on(s.define_series(spec)).unwrap()
    };
    let (full, empty, other) = (
        define("hall/full/w"),
        define("hall/empty/w"),
        define("hall/other/w"),
    );
    let d = days();
    load(
        &s,
        &clock,
        &[full],
        if d == 0 { 25 * 60 } else { d * 1_440 },
    );
    settle(&s, other, &clock);
    let c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let (_, alone, most) = best(|| beside(&s, other, &clock, || std::thread::sleep(secs(1) / 50)));
    println!("history {d} d; an emit alone, longest in 20 ms: {alone:.1} to {most:.1} ms");
    let hour = 3_600;
    let widths = list("GATE_SEED_WIDTHS", &[900, hour, DAY, 7 * DAY, 30 * DAY]);
    let cadences = list("GATE_SEED_CADENCES", &[1, 60, hour]);
    let holds = list(
        "GATE_SEED_HOLDS",
        &[0, 600, 1_800, hour, 6 * hour, 12 * hour],
    );
    let watched = |g: &Gate| {
        let r = beside(&s, other, &clock, || {
            block_on(c.watch("g", g.clone())).unwrap();
        });
        block_on(c.unwatch("g")).unwrap();
        r
    };
    if cold() {
        let (w, e) = watched(&gate(full, hour, 60, hour));
        println!("cold: window 1 h, cadence 60 s, hold 1 h: watch {w:.1} ms, emit {e:.1} ms");
    }
    println!("| series | window s | cadence s | hold s | watch ms | emit ms | largest |");
    let series: &[_] = if var("GATE_SEED_FULL_ONLY").is_some() {
        &[(full, "readings")]
    } else {
        &[(full, "readings"), (empty, "empty")]
    };
    for (id, what) in series {
        for &w in &widths {
            for &cadence in &cadences {
                for &h in &holds {
                    let (watch, emit, most) = best(|| watched(&gate(*id, w, cadence, h)));
                    println!(
                        "| {what} | {w} | {cadence} | {h} | {watch:.1} | {emit:.1} | {most:.1} |"
                    );
                    if watch > 8_000.0 {
                        break;
                    }
                }
            }
        }
    }
    block_on(s.shutdown()).unwrap();
}

fn drain(c: &mut Consumer) {
    while let Some(d) = c.try_next().unwrap() {
        block_on(c.confirm(d.id)).unwrap();
    }
}

/// Thirty gates (a window of an hour, a hold of an hour, a cadence of a minute), each on a series of its own or all on
/// one: watched one after another, then started again after each time away by replay and by reseed.
#[test]
#[ignore = "a measurement"]
fn thirty_gates_watched_and_started_again() {
    let width = list("GATE_SEED_WIDTHS", &[3_600])[0];
    let hold = list("GATE_SEED_HOLDS", &[3_600])[0];
    let cadence = list("GATE_SEED_CADENCES", &[60])[0];
    let aways = list("GATE_SEED_AWAY", &[3_600, 21_600, 82_800]);
    let shapes = [(30, false), (30, true), (1, false), (1, true)];
    let runs = aways.iter().flat_map(|a| shapes.map(|(n, r)| (*a, n, r)));
    for (away, n, reseed) in runs {
        let name = format!("gate-seed-thirty-{n}-{reseed}-{away}");
        let clock = ManualClock::new(start());
        let open = || {
            let mut c = config(&name, &clock);
            if reseed {
                c.conditions = c.conditions.replay_max(ReplayMax::new(secs(1), 1_000_000));
            }
            block_on(Store::open(c)).unwrap()
        };
        let s = open();
        let ids: Vec<SeriesId> = (0..=n)
            .map(|i| {
                let spec = gauge(&format!("hall/s{i}/w")).expected_interval(secs(60));
                block_on(s.define_series(spec)).unwrap()
            })
            .collect();
        let (ids, other) = (&ids[..n], ids[n]);
        let d = days();
        load(&s, &clock, ids, if d == 0 { 25 * 60 } else { d * 1_440 });
        settle(&s, other, &clock);
        let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
        let (watches, emit) = beside(&s, other, &clock, || {
            for k in 0..30 {
                let g = gate(ids[k % n], width, cadence, hold);
                block_on(c.watch(&format!("g{k}"), g)).unwrap();
            }
        });
        drain(&mut c);
        // A checkpoint is written behind the engine's clock.
        clock.advance(secs(60));
        load(&s, &clock, ids, 2);
        drain(&mut c);
        drop(c);
        block_on(s.shutdown()).unwrap();
        let s = open();
        load(&s, &clock, ids, away / 60);
        block_on(s.shutdown()).unwrap();
        let was_cold = cold();
        let t = Instant::now();
        let s = open();
        let opened = t.elapsed();
        let mut first = String::new();
        let (attach, held) = beside(&s, other, &clock, || {
            let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
            first = match block_on(c.next()).unwrap().kind {
                DeliveryKind::Resync(_) => "a resync".into(),
                k => format!("{k:?}").chars().take(16).collect(),
            };
        });
        let st = s.stats().delivery;
        println!(
            "{away} s away, {n} series, reseed {reseed}, cold {was_cold}: 30 watches {watches:.0} ms (emit {emit:.1} ms); open {:.0} ms, \
             take to first delivery {attach:.0} ms (emit {held:.1} ms), first {first}, not replayed {}, reseeded {}",
            ms(opened),
            st.transitions_not_replayed,
            st.gates_reseeded,
        );
        block_on(s.shutdown()).unwrap();
        common::forget_env(&name);
    }
}
