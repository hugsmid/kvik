//! L2, ingest to consumer: an open-loop W1-shaped load, each reading timed from when it was due to be sent, so that a
//! sender held up by the store shows in the figures (`docs/benchmarks.md` rule 9).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kvik::{
    Condition, DeliveryKind, Funnel, Outcome, Position, Reading, Select, SeriesId, Start, Store,
    Timestamp, Value,
};

use super::common::{
    CALLERS, Schedule, Scratch, block_on, define_w1, next_before, open, quantile_cell, raw,
    w1_rate, wall_ns,
};

/// Readings a late caller sends in one call at most.
const BACKLOG: usize = 64;
/// Series with a threshold funnel in a trigger cell: the 1 Hz ones, each reading crossing the level.
const CROSSING: usize = 20;
/// Once nothing has reached a consumer for this long after the load, what it still lacks is missing.
const QUIET: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    /// One funnel delivering every fact.
    Facts,
    /// A threshold funnel on each 1 Hz series.
    Triggers,
}

#[derive(Clone, Debug)]
pub struct Cell {
    pub what: What,
    /// Readings a second over all series.
    pub rate: f64,
    pub consumers: usize,
    pub warmup: Duration,
    pub window: Duration,
    pub seed: u64,
    /// Every caller is held up once, this long after the start and for this long.
    pub stall: Option<(Duration, Duration)>,
    /// A consumer holds each delivery this long before it confirms it, as a slow disk holds the confirmation.
    pub hold: Duration,
}

/// One reading's times, in nanoseconds from the start of the load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub intended: u64,
    pub sent: u64,
    pub acked: u64,
    pub received: u64,
}

impl Sample {
    /// L2: from the intended send time to `next` returning.
    pub fn latency(&self) -> u64 {
        self.received.saturating_sub(self.intended)
    }
}

/// What one cell measured, over the readings due after the warm-up.
#[derive(Clone, Debug, Default)]
pub struct Measured {
    /// Readings sent, the warm-up's included.
    pub sent: usize,
    pub samples: Vec<Sample>,
    /// Readings, or crossings, a consumer never received.
    pub missing: usize,
    /// Deliveries of a position already delivered.
    pub repeated: usize,
    /// Crossings sent in one call with others of their series, so evaluated once: all but the last, and that too where
    /// the call leaves the condition as it was.
    pub merged: usize,
}

#[derive(Clone, Copy)]
struct Sent {
    intended: u64,
    sent: u64,
    acked: u64,
    series: usize,
}

type Log = BTreeMap<Position, Sent>;

fn caller(store: &Store, ids: &[SeriesId], cell: &Cell, c: usize, zero: (Instant, i64)) -> Log {
    let (origin, wall) = zero;
    let now = || origin.elapsed().as_nanos() as u64;
    let end = (cell.warmup + cell.window).as_nanos() as u64;
    let mut schedule = Schedule::new(cell.rate, cell.seed, c, CALLERS);
    let mut stall = cell.stall;
    let mut turns = vec![0u64; ids.len()];
    let mut log = Log::new();
    loop {
        let (due, _) = schedule.peek();
        if due >= end {
            return log;
        }
        if let Some((_, long)) = stall.take_if(|(at, _)| due >= at.as_nanos() as u64) {
            thread::sleep(long);
        }
        thread::sleep(Duration::from_nanos(due.saturating_sub(now())));
        let mut batch = Vec::new();
        let mut readings = Vec::new();
        while batch.len() < BACKLOG && schedule.peek().0 <= now().min(end - 1) {
            let (at, i) = schedule.pop();
            turns[i] += 1;
            let v = (turns[i] % 2) as f64 * 100.0;
            readings.push(Reading::new(
                ids[i],
                Timestamp(wall + at as i64),
                Value::F64(v),
            ));
            batch.push((at, i));
        }
        let sent = now();
        let ack = block_on(store.emit(&readings)).unwrap();
        let acked = now();
        for (&(intended, series), o) in batch.iter().zip(&ack.outcomes) {
            let Outcome::Recorded { position, .. } = o else {
                panic!("a reading was not recorded: {o:?}");
            };
            log.insert(
                *position,
                Sent {
                    intended,
                    sent,
                    acked,
                    series,
                },
            );
        }
    }
}

/// What a consumer received: the position, the funnel of a trigger, and when.
type Got = Vec<(Position, Option<u32>, u64)>;

fn consume(mut c: kvik::Consumer, origin: Instant, got: &Mutex<Got>, hold: Duration) {
    while let Some(d) = block_on(c.next()) {
        let at = origin.elapsed().as_nanos() as u64;
        match &d.kind {
            DeliveryKind::Fact(f) => got.lock().unwrap().push((f.position, None, at)),
            DeliveryKind::Trigger(t) => {
                got.lock().unwrap().push((d.position, Some(t.funnel.0), at))
            }
            _ => {}
        }
        thread::sleep(hold);
        if block_on(c.confirm(d.id)).is_err() {
            return;
        }
    }
}

/// Runs one cell on a fresh store under `dir`.
pub fn run(dir: &Path, cell: &Cell) -> Measured {
    let scratch = Scratch::new(dir, "latency");
    let store = open(&scratch.0, None);
    let ids = define_w1(&store);
    let mut funnels: BTreeMap<u32, usize> = BTreeMap::new();
    let mut consumers = Vec::new();
    for k in 0..cell.consumers {
        let mut c = block_on(store.consumer(&format!("c{k}"), Start::Now, Select::None)).unwrap();
        if cell.what == What::Facts {
            block_on(c.route(Funnel::facts(Select::All))).unwrap();
        } else {
            for (i, id) in ids.iter().enumerate().take(CROSSING) {
                let f = Funnel {
                    condition: Some(Condition::above(50.0)),
                    ..Funnel::facts(Select::Ids(vec![*id]))
                };
                funnels.insert(block_on(c.route(f)).unwrap().0, i);
            }
        }
        while next_before(&mut c, Instant::now() + Duration::from_millis(20)).is_some() {}
        consumers.push(c);
    }
    let zero = (Instant::now(), wall_ns());
    let boxes: Vec<Arc<Mutex<Got>>> = consumers.iter().map(|_| Arc::default()).collect();
    let takers: Vec<_> = consumers
        .into_iter()
        .zip(&boxes)
        .map(|(c, b)| {
            let (b, hold) = (b.clone(), cell.hold);
            thread::spawn(move || consume(c, zero.0, &b, hold))
        })
        .collect();
    let mut sent = Log::new();
    thread::scope(|s| {
        let callers: Vec<_> = (0..CALLERS)
            .map(|c| {
                let (store, ids) = (&store, &ids);
                s.spawn(move || caller(store, ids, cell, c, zero))
            })
            .collect();
        for c in callers {
            sent.extend(c.join().unwrap());
        }
    });
    // Everything sent is acknowledged, and a consumer may be far behind.
    let want = match cell.what {
        What::Facts => sent.len(),
        What::Triggers => funnels.values().map(|s| crossings(&sent, *s).0.len()).sum(),
    };
    let held = || boxes.iter().map(|b| b.lock().unwrap().len());
    let (mut had, mut since) = (0, Instant::now());
    while held().any(|n| n < want) && since.elapsed() < QUIET {
        thread::sleep(Duration::from_millis(5));
        let have = held().sum();
        if have != had {
            (had, since) = (have, Instant::now());
        }
    }
    block_on(store.shutdown()).unwrap();
    for t in takers {
        t.join().unwrap();
    }
    let from = cell.warmup.as_nanos() as u64;
    let mut out = Measured {
        sent: sent.len(),
        ..Measured::default()
    };
    for b in &boxes {
        let got = b.lock().unwrap();
        match cell.what {
            What::Facts => join_facts(&sent, &got, from, &mut out),
            What::Triggers => join_triggers(&sent, &got, &funnels, from, &mut out),
        }
    }
    out
}

fn sample(s: &Sent, received: u64) -> Sample {
    Sample {
        intended: s.intended,
        sent: s.sent,
        acked: s.acked,
        received,
    }
}

fn join_facts(sent: &Log, got: &Got, from: u64, out: &mut Measured) {
    let mut first: BTreeMap<Position, u64> = BTreeMap::new();
    for (p, _, at) in got {
        if first.insert(*p, *at).is_some() {
            out.repeated += 1;
        }
    }
    for (p, s) in sent {
        match first.get(p) {
            None => out.missing += 1,
            Some(at) if s.intended >= from => out.samples.push(sample(s, *at)),
            Some(_) => {}
        }
    }
}

/// The last crossing of each call that leaves the condition of `series` other than it was, and how many crossings are
/// merged with others. Every reading of the series is a crossing, and a caller sends all of its series' readings, a
/// call at a time.
fn crossings(sent: &Log, series: usize) -> (Vec<(Position, Sent)>, usize) {
    let of: Vec<_> = sent.iter().filter(|(_, s)| s.series == series).collect();
    let calls: Vec<_> = of.chunk_by(|a, b| a.1.sent == b.1.sent).collect();
    let odd = calls.iter().filter(|c| c.len() % 2 == 1);
    let last: Vec<_> = odd.map(|c| c[c.len() - 1]).map(|(p, s)| (*p, *s)).collect();
    let merged = of.len() - last.len();
    (last, merged)
}

/// A trigger names the last position of the batch it was evaluated on, so it answers the last crossing at or below it
/// that no trigger answered yet; one passed over is missing.
fn join_triggers(
    sent: &Log,
    got: &Got,
    funnels: &BTreeMap<u32, usize>,
    from: u64,
    out: &mut Measured,
) {
    for (funnel, series) in funnels {
        let (waiting, merged) = crossings(sent, *series);
        out.merged += merged;
        let mut waiting = waiting.into_iter().peekable();
        for (p, _, at) in got.iter().filter(|g| g.1 == Some(*funnel)) {
            let mut last = None;
            while let Some((_, s)) = waiting.next_if(|(q, _)| q <= p) {
                out.missing += usize::from(last.is_some());
                last = Some(s);
            }
            match last {
                None => out.repeated += 1,
                Some(s) if s.intended >= from => out.samples.push(sample(&s, *at)),
                Some(_) => {}
            }
        }
        out.missing += waiting.count();
    }
}

/// The command: every cell `runs` times, as markdown rows.
pub fn command(dir: &Path, runs: usize, seed: u64, raw_file: Option<&Path>) {
    let secs = Duration::from_secs;
    let w1 = w1_rate();
    let cells = [
        (What::Facts, 1.0, 1, 60),
        (What::Facts, w1, 1, 60),
        (What::Facts, 250.0, 1, 30),
        (What::Facts, 1_000.0, 1, 30),
        (What::Facts, 4_000.0, 1, 30),
        (What::Facts, w1, 20, 60),
        (What::Facts, 1_000.0, 20, 30),
        (What::Triggers, w1, 1, 60),
        (What::Triggers, 1_000.0, 1, 30),
    ];
    raw(
        raw_file,
        std::iter::once("cell,rate,consumers,run,intended_ns,sent_ns,acked_ns,received_ns".into()),
    );
    println!(
        "| delivered | readings/s | consumers | figure (ms) | p50 | p99 | p99.9 | max | sent | samples | missing | repeated \
         | merged |"
    );
    println!("|---|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    for (what, rate, consumers, window) in cells {
        let done: Vec<Measured> = (0..runs)
            .map(|r| {
                let cell = Cell {
                    what,
                    rate,
                    consumers,
                    warmup: secs(5),
                    window: secs(window),
                    seed: seed + r as u64,
                    stall: None,
                    hold: Duration::ZERO,
                };
                let m = run(dir, &cell);
                raw(
                    raw_file,
                    m.samples.iter().map(|s| {
                        format!(
                            "{what:?},{rate:.1},{consumers},{r},{},{},{},{}",
                            s.intended, s.sent, s.acked, s.received
                        )
                    }),
                );
                m
            })
            .collect();
        let sum = |f: fn(&Measured) -> usize| done.iter().map(f).sum::<usize>();
        type Figure = (&'static str, fn(&Sample) -> u64);
        let figures: [Figure; 3] = [
            ("intended send to received (L2)", Sample::latency),
            ("actual send to received", |s| {
                s.received.saturating_sub(s.sent)
            }),
            ("actual send to acknowledged", |s| s.acked - s.sent),
        ];
        for (name, f) in figures {
            let v: Vec<Vec<u64>> = done
                .iter()
                .map(|m| m.samples.iter().map(f).collect())
                .collect();
            let max = v.iter().flatten().max().copied().unwrap_or(0);
            println!(
                "| {what:?} | {rate:.0} | {consumers} | {name} | {} | {} | {} | {:.2} | {} | {} | {} | {} | {} |",
                quantile_cell(&v, 0.5),
                quantile_cell(&v, 0.99),
                quantile_cell(&v, 0.999),
                max as f64 / 1e6,
                sum(|m| m.sent),
                sum(|m| m.samples.len()),
                sum(|m| m.missing),
                sum(|m| m.repeated),
                sum(|m| m.merged),
            );
        }
    }
}
