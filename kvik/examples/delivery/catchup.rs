//! Catch-up rate: a consumer handed every fact above a point it had reached, from taking its handle until it is live
//! again with its last delivery confirmed.
//!
//! Catch-up applies the routes in force at each position (spec §4 Routing), so a name registered for the first time at
//! a saved point is handed nothing from before its first route. The saved-point cells therefore route the consumer
//! first and lose its cursor file, the case `Start` is for: the start is the saved point, after a `NoCursor` resync.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use kvik::{
    Consumer, Delivery, DeliveryKind, Funnel, Position, Reading, Select, SeriesId, Start, Store,
    Timestamp, Value,
};

use super::common::{
    CALLERS, Schedule, Scratch, block_on, define_w1, next_before, open, raw, spread, w1_rate,
    wall_ns,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum From {
    /// The consumer stopped and is taken again in the same run: from its confirmed cursor.
    Stopped,
    /// The store was opened again, the cursor file lost: from a saved point.
    SavedPoint,
    /// As [`From::SavedPoint`], with the page cache dropped before the open.
    SavedPointCold,
}

#[derive(Clone, Debug)]
pub struct Cell {
    pub facts: usize,
    pub from: From,
    /// Route one series at one reading a minute instead of all.
    pub narrow: bool,
    /// `limits.delivery_memory`, where not the default.
    pub memory: Option<u64>,
    /// Readings a second sent while the consumer catches up; 0 for an idle store.
    pub live: f64,
    /// Deliveries confirmed at once.
    pub confirm: usize,
    pub seed: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Caught {
    /// Facts of the selection above the start, as acknowledged before the handle was taken.
    pub expected: Vec<Position>,
    /// Facts handed over until live, with their `replayed` flag.
    pub handed: Vec<(Position, bool)>,
    /// From taking the handle until live and confirmed.
    pub took: Duration,
    pub first: Duration,
    /// The open before it, where the store was opened again.
    pub opened: Duration,
    /// Reads of the log for records no longer in memory.
    pub slow_path: u64,
    /// Whether the last state seen was live.
    pub live: bool,
}

/// Loads `n` readings in W1's order, stamped so that the last is about now; returns the positions of the routed ones.
fn load(
    store: &Store,
    ids: &[SeriesId],
    n: usize,
    seed: u64,
    routed: Option<SeriesId>,
) -> Vec<Position> {
    let mut schedule = Schedule::new(w1_rate(), seed, 0, 1);
    let start = wall_ns() - (n as f64 / w1_rate() * 1e9) as i64;
    let mut out = Vec::new();
    let mut left = n;
    while left > 0 {
        let readings: Vec<Reading> = (0..left.min(2_000))
            .map(|_| {
                let (at, i) = schedule.pop();
                Reading::new(ids[i], Timestamp(start + at as i64), Value::F64(i as f64))
            })
            .collect();
        left -= readings.len();
        let ack = block_on(store.emit(&readings)).unwrap();
        out.extend(
            readings
                .iter()
                .zip(&ack.outcomes)
                .filter_map(|(r, o)| match o {
                    kvik::Outcome::Recorded { position, .. } => {
                        routed.is_none_or(|s| s == r.series).then_some(*position)
                    }
                    _ => panic!("a reading was not recorded: {o:?}"),
                }),
        );
    }
    out
}

/// Drops the machine's clean page cache; false where the platform or the rights do not allow it.
pub fn drop_page_cache() -> bool {
    let _ = std::process::Command::new("sync").status();
    std::fs::write("/proc/sys/vm/drop_caches", "3").is_ok()
}

/// Takes deliveries until the consumer is live and everything handed over is confirmed.
fn drain(store: &Store, c: &mut Consumer, name: &str, cell: &Cell, out: &mut Caught) {
    let t0 = Instant::now();
    let deadline = t0 + Duration::from_secs(600);
    let mut held: Option<Delivery> = None;
    let mut since = 0;
    loop {
        assert!(Instant::now() < deadline, "the catch-up did not end");
        let Some(d) = c.try_next().unwrap() else {
            if let Some(d) = held.take() {
                block_on(c.confirm(d.id)).unwrap();
                since = 0;
                continue;
            }
            // With a load going on, the first live fact ends it.
            if cell.live == 0.0 && store.consumer_stats(name).is_some_and(|s| !s.catching_up) {
                break;
            }
            if let Some(d) = next_before(c, Instant::now() + Duration::from_millis(1))
                && take(d, c, &mut held, &mut since, cell, out, t0)
            {
                break;
            }
            continue;
        };
        if take(d, c, &mut held, &mut since, cell, out, t0) {
            break;
        }
    }
    out.took = t0.elapsed();
    out.live = store.consumer_stats(name).is_some_and(|s| !s.catching_up);
}

/// Notes a delivery and confirms when due; true once a fact committed live was confirmed.
fn take(
    d: Delivery,
    c: &Consumer,
    held: &mut Option<Delivery>,
    since: &mut usize,
    cell: &Cell,
    out: &mut Caught,
    t0: Instant,
) -> bool {
    let (mut now, mut live) = (false, false);
    match &d.kind {
        DeliveryKind::Fact(f) => {
            if out.handed.is_empty() {
                out.first = t0.elapsed();
            }
            out.handed.push((f.position, d.flags.replayed));
            live = !d.flags.replayed;
        }
        DeliveryKind::Resync(r) => now = r.last,
        _ => {}
    }
    *since += 1;
    if now || live || *since >= cell.confirm {
        block_on(c.confirm(d.id)).unwrap();
        *since = 0;
        *held = None;
    } else {
        *held = Some(d);
    }
    live
}

/// Runs one cell on a fresh store under `dir`.
pub fn run(dir: &Path, cell: &Cell) -> Caught {
    let name = "history";
    let scratch = Scratch::new(dir, "catch-up");
    let mut store = open(&scratch.0, cell.memory);
    let ids = define_w1(&store);
    let routed = cell.narrow.then(|| ids[20]);
    let mut c = block_on(store.consumer(name, Start::Now, Select::None)).unwrap();
    let sel = routed.map_or(Select::All, |s| Select::Ids(vec![s]));
    block_on(c.route(Funnel::facts(sel))).unwrap();
    while let Some(d) = next_before(&mut c, Instant::now() + Duration::from_millis(50)) {
        block_on(c.confirm(d.id)).unwrap();
    }
    drop(c);
    let point = store.reader().refresh().unwrap();
    let point = kvik::SavedPoint {
        position: point.durable,
        stamp: point.stamp,
    };
    let mut out = Caught {
        expected: load(&store, &ids, cell.facts, cell.seed, routed),
        ..Caught::default()
    };
    if cell.from != From::Stopped {
        block_on(store.shutdown()).unwrap();
        drop(store);
        // The cursor file: `docs/format.md` A.15.
        std::fs::remove_file(scratch.0.join("cursors").join(format!("{name}.cur"))).unwrap();
        if cell.from == From::SavedPointCold {
            assert!(drop_page_cache(), "the page cache cannot be dropped here");
        }
        let t = Instant::now();
        store = open(&scratch.0, cell.memory);
        out.opened = t.elapsed();
    }
    let slow = store.stats().delivery.slow_path;
    let stop = AtomicBool::new(false);
    let going = AtomicU64::new(0);
    thread::scope(|s| {
        if cell.live > 0.0 {
            for k in 0..CALLERS {
                let (store, ids, stop, going) = (&store, &ids, &stop, &going);
                s.spawn(move || ingest(store, ids, cell, k, stop, going));
            }
            while going.load(Ordering::Relaxed) < 100 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        let t = Instant::now();
        let mut c = block_on(store.consumer(name, Start::Position(point), Select::None)).unwrap();
        let taken = t.elapsed();
        drain(&store, &mut c, name, cell, &mut out);
        out.took += taken;
        out.first += taken;
        stop.store(true, Ordering::Relaxed);
    });
    out.slow_path = store.stats().delivery.slow_path - slow;
    block_on(store.shutdown()).unwrap();
    out
}

fn ingest(
    store: &Store,
    ids: &[SeriesId],
    cell: &Cell,
    k: usize,
    stop: &AtomicBool,
    going: &AtomicU64,
) {
    let mut schedule = Schedule::new(cell.live, cell.seed + 1, k, CALLERS);
    let (origin, wall) = (Instant::now(), wall_ns());
    while !stop.load(Ordering::Relaxed) {
        let (at, i) = schedule.pop();
        let at_ns = Duration::from_nanos(at);
        thread::sleep(at_ns.saturating_sub(origin.elapsed()));
        let r = Reading::new(ids[i], Timestamp(wall + at as i64), Value::F64(0.0));
        block_on(store.emit(&[r])).unwrap();
        going.fetch_add(1, Ordering::Relaxed);
    }
}

/// The command: every cell `runs` times, as markdown rows.
pub fn command(dir: &Path, runs: usize, seed: u64, raw_file: Option<&Path>) {
    let base = Cell {
        facts: 200_000,
        from: From::Stopped,
        narrow: false,
        memory: None,
        live: 0.0,
        confirm: 1_024,
        seed,
    };
    let million = Cell {
        facts: 1_000_000,
        ..base.clone()
    };
    let saved = |c: &Cell| Cell {
        from: From::SavedPoint,
        ..c.clone()
    };
    let cold = |c: &Cell| Cell {
        from: From::SavedPointCold,
        ..c.clone()
    };
    let narrow = |c: Cell| Cell { narrow: true, ..c };
    let mut cells = vec![
        base.clone(),
        Cell {
            confirm: 1,
            ..base.clone()
        },
        Cell {
            memory: Some(64 << 10),
            ..base.clone()
        },
        narrow(base.clone()),
        Cell {
            live: 1_000.0,
            ..base.clone()
        },
        saved(&base),
        million.clone(),
        narrow(million.clone()),
        Cell {
            live: 1_000.0,
            ..million.clone()
        },
        saved(&million),
        narrow(saved(&million)),
    ];
    if drop_page_cache() {
        cells.extend([cold(&base), cold(&million)]);
    } else {
        println!("Cold cells not run: the page cache cannot be dropped here.\n");
    }
    raw(
        raw_file,
        std::iter::once(
            "facts,from,selection,delivery_memory,live,confirm,run,expected,handed,took_ns,first_ns,opened_ns,\
             slow_path"
                .into(),
        ),
    );
    println!(
        "| facts above the start | from | selection | delivery memory | live readings/s | confirmed every | handed \
         over | open ms | first fact ms | until live ms | handed facts/s | log facts/s | log reads |"
    );
    println!("|---:|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    for cell in cells {
        let done: Vec<Caught> = (0..runs)
            .map(|r| {
                let c = run(
                    dir,
                    &Cell {
                        seed: seed + r as u64,
                        ..cell.clone()
                    },
                );
                check(&c).unwrap_or_else(|e| panic!("{cell:?}: {e}"));
                raw(
                    raw_file,
                    std::iter::once(format!(
                        "{},{:?},{},{:?},{},{},{r},{},{},{},{},{},{}",
                        cell.facts,
                        cell.from,
                        if cell.narrow { "one" } else { "all" },
                        cell.memory,
                        cell.live,
                        cell.confirm,
                        c.expected.len(),
                        c.handed.len(),
                        c.took.as_nanos(),
                        c.first.as_nanos(),
                        c.opened.as_nanos(),
                        c.slow_path
                    )),
                );
                c
            })
            .collect();
        let ms = |f: fn(&Caught) -> Duration| {
            spread(done.iter().map(|c| f(c).as_secs_f64() * 1e3).collect(), 1)
        };
        let per = |n: &dyn Fn(&Caught) -> usize| {
            spread(
                done.iter()
                    .map(|c| n(c) as f64 / c.took.as_secs_f64())
                    .collect(),
                0,
            )
        };
        println!(
            "| {} | {:?} | {} | {} | {:.0} | {} | {} | {} | {} | {} | {} | {} | {} |",
            cell.facts,
            cell.from,
            if cell.narrow { "1 of 400" } else { "all" },
            cell.memory
                .map_or("default".into(), |m| format!("{} KiB", m >> 10)),
            cell.live,
            cell.confirm,
            spread(done.iter().map(|c| c.handed.len() as f64).collect(), 0),
            if cell.from == From::Stopped {
                "-".into()
            } else {
                ms(|c| c.opened)
            },
            ms(|c| c.first),
            ms(|c| c.took),
            per(&|c| c.handed.len()),
            per(&|_| cell.facts),
            spread(done.iter().map(|c| c.slow_path as f64).collect(), 0),
        );
    }
}

/// Every expected fact was handed over once, in order, flagged; only facts committed since are not flagged.
pub fn check(c: &Caught) -> Result<(), String> {
    if !c.handed.windows(2).all(|w| w[0].0 < w[1].0) {
        return Err("facts out of order or repeated".into());
    }
    let n = c.expected.len();
    let first: Vec<Position> = c.handed.iter().take(n).map(|h| h.0).collect();
    if first != c.expected {
        return Err(format!("expected {n} facts, handed {}", c.handed.len()));
    }
    if let Some(i) = c.handed[..n].iter().position(|h| !h.1) {
        return Err(format!("fact {i} above the start came without its flag"));
    }
    c.live.then_some(()).ok_or("not live at the end".into())
}
