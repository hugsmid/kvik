//! Routing cost: what a committed fact costs the writer and the deliverer as funnels, patterns and conditions are
//! added, and what one routing change or definition costs with many in force.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use kvik::{
    Condition, Consumer, DeliveryKind, Funnel, Reading, Select, SeriesId, Start, Store, Timestamp,
    Value,
};

use super::common::{
    CALLERS, Scratch, at_quantile, block_on, gauge, open, process_cpu, raw, spread, thread_cpu,
    wall_ns,
};

/// Series the load feeds; each caller sends to its own share.
pub const FED: usize = 64;
/// Readings a call carries at saturation.
const CALL: usize = 64;
/// Deliveries a saturated cell makes at most, over all consumers: one thread drains them all.
const DELIVERIES: u64 = 2_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// Plain fact funnels by id: a matching one selects every fed series.
    Ids,
    /// Plain fact funnels by name pattern, `*` in this segment: each fed series matches one of them.
    Pattern(usize),
    /// Threshold funnels that never cross, spread over the fed series.
    Condition,
}

#[derive(Clone, Copy, Debug)]
pub struct Cell {
    pub shape: Shape,
    pub funnels: usize,
    pub consumers: usize,
    /// Whether the funnels select what is fed.
    pub matching: bool,
    pub paced: Duration,
    pub saturated: Duration,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cost {
    /// Median latency of one reading sent alone.
    pub emit_p50: Duration,
    /// Facts a second at saturation.
    pub facts_per_s: f64,
    pub writer_ns: f64,
    pub deliver_ns: f64,
    /// The whole process, so the callers' and consumers' threads too.
    pub process_ns: f64,
    pub facts: u64,
    pub delivered: u64,
}

fn segments(k: usize) -> [String; 3] {
    [format!("r{k}"), format!("d{k}"), format!("m{k}")]
}

/// The funnel `k` of a cell. The fed series are `r{i}/d{i}/m{i}` for `i < FED`; series and names from `FED` on are
/// never fed.
fn funnel(cell: &Cell, k: usize, fed: &[SeriesId], idle: &[SeriesId]) -> Funnel {
    match cell.shape {
        Shape::Ids if cell.matching => {
            Funnel::facts(Select::Ids(fed.iter().copied().chain([idle[k]]).collect()))
        }
        Shape::Ids => Funnel::facts(Select::Ids(vec![idle[k]])),
        Shape::Pattern(star) => {
            let mut s = segments(if cell.matching { k } else { FED + k });
            s[star] = "*".into();
            Funnel::facts(Select::Names(s.join("/")))
        }
        Shape::Condition => Funnel {
            condition: Some(Condition::above(1e6 + k as f64)),
            ..Funnel::facts(Select::Ids(vec![if cell.matching {
                fed[k % fed.len()]
            } else {
                idle[k]
            }]))
        },
    }
}

fn define(store: &Store, from: usize, n: usize) -> Vec<SeriesId> {
    (from..from + n)
        .map(|k| block_on(store.define_series(gauge(segments(k).join("/")))).unwrap())
        .collect()
}

fn consumers(store: &Store, n: usize) -> Vec<Consumer> {
    (0..n)
        .map(|k| block_on(store.consumer(&format!("c{k}"), Start::Now, Select::None)).unwrap())
        .collect()
}

/// Takes and confirms what is delivered until told to stop; counts the facts.
fn drain(mut cs: Vec<Consumer>, stop: &AtomicBool) -> u64 {
    let mut facts = 0;
    loop {
        let last = stop.load(Ordering::Acquire);
        let mut idle = true;
        for c in &mut cs {
            let mut held = None;
            for _ in 0..1_024 {
                let Some(d) = c.try_next().unwrap() else {
                    break;
                };
                facts += u64::from(matches!(d.kind, DeliveryKind::Fact(_)));
                held = Some(d.id);
            }
            if let Some(id) = held {
                block_on(c.confirm(id)).unwrap();
                idle = false;
            }
        }
        if idle && last {
            return facts;
        }
        if idle {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Runs one cell on a fresh store under `dir`.
pub fn run(dir: &Path, cell: &Cell) -> Cost {
    let scratch = Scratch::new(dir, "routing");
    let store = open(&scratch.0, None);
    let fed = define(&store, 0, FED);
    // The matching patterns past the fed series select series that exist and are not fed.
    let idle = define(&store, FED, cell.funnels.max(1));
    // With fewer matching patterns than series, only those matched are fed.
    let feed = match cell.shape {
        Shape::Pattern(_) if cell.matching => &fed[..cell.funnels.min(FED)],
        _ => &fed[..],
    };
    let receiving = if cell.matching && cell.shape != Shape::Condition {
        cell.consumers.min(cell.funnels)
    } else {
        0
    };
    let most = match cell.shape {
        Shape::Ids if receiving > 0 => DELIVERIES / receiving as u64,
        _ => u64::MAX,
    };
    let cs = consumers(&store, cell.consumers);
    for k in 0..cell.funnels {
        block_on(cs[k % cs.len()].route(funnel(cell, k, &fed, &idle))).unwrap();
    }
    let base = wall_ns() - 3_600_000_000_000;
    let steps = AtomicU64::new(0);
    let stop = AtomicBool::new(false);
    let mut out = Cost::default();
    thread::scope(|s| {
        let taker = (!cs.is_empty()).then(|| {
            let stop = &stop;
            s.spawn(move || drain(cs, stop))
        });
        let mut alone = Vec::new();
        let t0 = Instant::now();
        while t0.elapsed() < cell.paced {
            let step = steps.fetch_add(1, Ordering::Relaxed);
            let r = Reading::new(
                feed[step as usize % feed.len()],
                Timestamp(base + step as i64 * 1_000_000),
                Value::F64(1.0),
            );
            let t = Instant::now();
            block_on(store.emit(&[r])).unwrap();
            alone.push(t.elapsed().as_nanos() as u64);
            thread::sleep(Duration::from_millis(12));
        }
        out.facts += alone.len() as u64;
        alone.sort_unstable();
        out.emit_p50 = Duration::from_nanos(at_quantile(&alone, 0.5).unwrap_or(0));
        let cpu = || {
            [
                thread_cpu("kvik-writer"),
                thread_cpu("kvik-deliver"),
                process_cpu(),
            ]
        };
        let (before, t0) = (cpu(), Instant::now());
        let sent: u64 = thread::scope(|s| {
            let callers: Vec<_> = (0..CALLERS)
                .map(|c| {
                    let (store, steps) = (&store, &steps);
                    s.spawn(move || {
                        let mine: Vec<SeriesId> =
                            feed.iter().copied().skip(c).step_by(CALLERS).collect();
                        let mut n = 0;
                        while t0.elapsed() < cell.saturated && n < most / CALLERS as u64 {
                            let step = steps.fetch_add(CALL as u64, Ordering::Relaxed);
                            let rs: Vec<Reading> = (0..CALL)
                                .map(|k| {
                                    let t = Timestamp(base + (step as i64 + k as i64) * 1_000_000);
                                    Reading::new(mine[k % mine.len()], t, Value::F64(1.0))
                                })
                                .collect();
                            block_on(store.emit(&rs)).unwrap();
                            n += CALL as u64;
                        }
                        n
                    })
                })
                .collect();
            callers.into_iter().map(|c| c.join().unwrap()).sum()
        });
        let took = t0.elapsed();
        out.facts += sent;
        stop.store(true, Ordering::Release);
        if let Some(t) = taker {
            out.delivered = t.join().unwrap();
        }
        // The deliverer has taken everything once the consumers are drained; without one it idles behind (Q-1490).
        let after = cpu();
        out.facts_per_s = sent as f64 / took.as_secs_f64();
        let each = |k: usize| after[k].saturating_sub(before[k]).as_nanos() as f64 / sent as f64;
        (out.writer_ns, out.deliver_ns, out.process_ns) = (each(0), each(1), each(2));
    });
    block_on(store.shutdown()).unwrap();
    out
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Change {
    pub route: Duration,
    pub unroute: Duration,
    pub define: Duration,
}

/// Median latency of a route, an unroute and a definition with `funnels` patterns in force.
pub fn change(dir: &Path, funnels: usize, times: usize) -> Change {
    let scratch = Scratch::new(dir, "change");
    let store = open(&scratch.0, None);
    let cs = consumers(&store, 1);
    let c = &cs[0];
    let cell = Cell {
        shape: Shape::Pattern(0),
        funnels,
        consumers: 1,
        matching: false,
        paced: Duration::ZERO,
        saturated: Duration::ZERO,
    };
    for k in 0..funnels {
        block_on(c.route(funnel(&cell, k, &[], &[]))).unwrap();
    }
    let median = |mut v: Vec<u64>| {
        v.sort_unstable();
        Duration::from_nanos(at_quantile(&v, 0.5).unwrap_or(0))
    };
    let (mut route, mut unroute, mut defined) = (Vec::new(), Vec::new(), Vec::new());
    for k in 0..times {
        let t = Instant::now();
        let id = block_on(c.route(funnel(&cell, funnels + k, &[], &[]))).unwrap();
        route.push(t.elapsed().as_nanos() as u64);
        let t = Instant::now();
        block_on(c.unroute(id)).unwrap();
        unroute.push(t.elapsed().as_nanos() as u64);
        let t = Instant::now();
        define(&store, FED + k, 1);
        defined.push(t.elapsed().as_nanos() as u64);
    }
    block_on(store.shutdown()).unwrap();
    Change {
        route: median(route),
        unroute: median(unroute),
        define: median(defined),
    }
}

fn cells() -> Vec<Cell> {
    let cell = |shape, funnels, consumers, matching| Cell {
        shape,
        funnels,
        consumers,
        matching,
        paced: Duration::from_secs(1),
        saturated: Duration::from_secs(3),
    };
    let mut v = vec![
        cell(Shape::Ids, 0, 0, false),
        cell(Shape::Ids, 0, 1, false),
        cell(Shape::Ids, 0, 60, false),
    ];
    for matching in [false, true] {
        for n in [1, 16, 128, 1_024] {
            v.push(cell(Shape::Ids, n, 1, matching));
        }
        for n in [60, 1_024] {
            v.push(cell(Shape::Ids, n, 60, matching));
        }
        for star in 0..3 {
            for n in [16, 128, 1_024] {
                v.push(cell(Shape::Pattern(star), n, 1, matching));
            }
        }
        for n in [16, 128, 1_024] {
            v.push(cell(Shape::Condition, n, 1, matching));
        }
    }
    v
}

/// The command: every cell `runs` times, as markdown rows.
pub fn command(dir: &Path, runs: usize, raw_file: Option<&Path>) {
    raw(
        raw_file,
        std::iter::once(
            "shape,funnels,consumers,matching,run,emit_p50_ns,facts_per_s,writer_ns,deliver_ns,process_ns,facts,delivered"
                .into(),
        ),
    );
    println!(
        "| funnels | shape | consumers | match the facts | emit p50 ms | facts/s at saturation | writer ns/fact | \
         deliver ns/fact | process ns/fact | delivered per fact |"
    );
    println!("|---:|---|---:|---|---:|---:|---:|---:|---:|---:|");
    for cell in cells() {
        let done: Vec<Cost> = (0..runs)
            .map(|r| {
                let c = run(dir, &cell);
                raw(
                    raw_file,
                    std::iter::once(format!(
                        "{:?},{},{},{},{r},{},{:.0},{:.0},{:.0},{:.0},{},{}",
                        cell.shape,
                        cell.funnels,
                        cell.consumers,
                        cell.matching,
                        c.emit_p50.as_nanos(),
                        c.facts_per_s,
                        c.writer_ns,
                        c.deliver_ns,
                        c.process_ns,
                        c.facts,
                        c.delivered
                    )),
                );
                c
            })
            .collect();
        let of = |f: fn(&Cost) -> f64, d| spread(done.iter().map(f).collect(), d);
        println!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            cell.funnels,
            match cell.shape {
                _ if cell.funnels == 0 => "-".into(),
                Shape::Ids => "ids".into(),
                Shape::Pattern(s) => format!("pattern, * in segment {}", s + 1),
                Shape::Condition => "threshold".into(),
            },
            cell.consumers,
            if cell.matching { "yes" } else { "no" },
            of(|c| c.emit_p50.as_secs_f64() * 1e3, 2),
            of(|c| c.facts_per_s, 0),
            of(|c| c.writer_ns, 0),
            of(|c| c.deliver_ns, 0),
            of(|c| c.process_ns, 0),
            of(|c| c.delivered as f64 / c.facts as f64, 2),
        );
    }
    println!(
        "\n| patterns in force | route ms | unroute ms | define_series ms |\n|---:|---:|---:|---:|"
    );
    for n in [0, 100, 1_000] {
        let done: Vec<Change> = (0..runs).map(|_| change(dir, n, 50)).collect();
        raw(
            raw_file,
            done.iter().enumerate().map(|(r, c)| {
                format!(
                    "Change,{n},1,false,{r},{},{},{},,,,",
                    c.route.as_nanos(),
                    c.unroute.as_nanos(),
                    c.define.as_nanos()
                )
            }),
        );
        let of = |f: fn(&Change) -> Duration| {
            spread(done.iter().map(|c| f(c).as_secs_f64() * 1e3).collect(), 2)
        };
        println!(
            "| {n} | {} | {} | {} |",
            of(|c| c.route),
            of(|c| c.unroute),
            of(|c| c.define)
        );
    }
}
