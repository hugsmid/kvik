//! The read lines of step 2's cost report over L0 files (chunk design 5.1 C2e, section 8): one series a day of raw
//! facts, the full read and the dashboard, from chunks and tail against the log alone, over 1, 7 and 30 days loaded
//! on a stepped clock. Run by hand: `KVIK_COST_DAYS=1,7,30 cargo test --release -p kvik --lib cost_report --
//! --ignored --nocapture`.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::super::chunk_rig::{ChunkRig, T0};
use crate::durable::buckets_of;
use crate::durable::reader::DurableReader;
use crate::durable::reader::facts::{facts, facts_of};
use crate::read::{Resolution, View};
use crate::time::{TimeRange, Timestamp};

const SERIES: usize = 38;
const MIN: i64 = 60_000_000_000;
const DAY: i64 = 1_440 * MIN;

/// `days` of one reading a minute per series, a minute a batch, an hour a segment, a run a day.
fn load(days: i64) -> ChunkRig {
    let mut rig = ChunkRig::new(&format!("cost-{days}"), SERIES);
    for hour in 0..days * 24 {
        for m in 0..60 {
            let t = (hour * 60 + m) * MIN;
            let rows: Vec<_> = (0..SERIES).map(|s| (s, t, (t / MIN % 97) as f64)).collect();
            if m == 0 && hour > 0 {
                rig.seal_then(&rows);
            } else {
                rig.emit(&rows);
            }
        }
        if hour % 24 == 23 || (hourly() && hour % 2 == 1) {
            rig.compact();
        }
    }
    rig
}

/// Median and spread of three timings of `f`, in milliseconds, with the log reads of the last.
fn timed(r: &DurableReader, mut f: impl FnMut() -> usize) -> (f64, f64, usize, u64) {
    let mut ms = Vec::new();
    let (mut rows, mut reads) = (0, 0);
    for _ in 0..3 {
        let before = r.lookups();
        let start = Instant::now();
        rows = f();
        ms.push(start.elapsed().as_secs_f64() * 1e3);
        reads = r.lookups() - before;
    }
    ms.sort_by(f64::total_cmp);
    (ms[1], ms[2] - ms[0], rows, reads)
}

/// One of the report's reads, giving the rows or buckets it returned.
type ReadFn<'a> = Box<dyn FnMut() -> usize + 'a>;

/// `KVIK_COST_HOURLY`: a run every two hours, so each day holds twelve L0 file pairs for the merges to take.
fn hourly() -> bool {
    std::env::var_os("KVIK_COST_HOURLY").is_some()
}

fn lines(days: i64, name: &str, r: &Arc<DurableReader>, rig: &ChunkRig) {
    let last = TimeRange::new(Timestamp(T0 + (days - 1) * DAY), Timestamp(T0 + days * DAY));
    let all = TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX));
    let count = |f: crate::read::Facts| f.into_iter().map(Result::unwrap).count();
    let reads: [(&str, ReadFn<'_>); 3] = [
        (
            "one series, a day, raw",
            Box::new(|| count(facts(r.clone(), rig.ids[0], last, View::Current).unwrap())),
        ),
        (
            "full read",
            Box::new(|| {
                count(
                    facts_of(r.clone(), &rig.ids, all, View::Current)
                        .map(crate::read::Facts::stream)
                        .unwrap(),
                )
            }),
        ),
        (
            "dashboard, a day at 15 min",
            Box::new(|| {
                let res = Resolution::Step(Duration::from_secs(900));
                buckets_of(r, &rig.ids, last, res).unwrap().len()
            }),
        ),
    ];
    for (what, f) in reads {
        let (median, spread, rows, log) = timed(r, f);
        println!("| {days} | {name} | {what} | {median:.1} | {spread:.1} | {rows} | {log} |");
    }
}

#[test]
#[ignore = "a measurement, run by hand"]
fn cost_report_reads_over_l0_files() {
    let days: Vec<i64> = std::env::var("KVIK_COST_DAYS")
        .unwrap_or_else(|_| "1".into())
        .split(',')
        .map(|d| d.trim().parse().unwrap())
        .collect();
    println!("| days | source | read | median ms | spread ms | rows | log reads |");
    println!("|---|---|---|---|---|---|---|");
    for d in days {
        let start = Instant::now();
        let rig = load(d);
        let loaded = start.elapsed().as_secs_f64();
        let chunks = Arc::new(rig.reader());
        let files = chunks.snapshot().unwrap().chunks().files().len();
        let log = Arc::new(rig.reader());
        log.log_only.store(true, Ordering::Relaxed);
        for r in [&chunks, &log] {
            r.no_tree.store(true, Ordering::Relaxed);
        }
        lines(d, &format!("chunks ({files} files) + tail"), &chunks, &rig);
        lines(d, "log alone", &log, &rig);
        if hourly() {
            let mut rig = rig;
            rig.merge(kvik_chunk::file::Level::Hour);
            rig.merge(kvik_chunk::file::Level::Day);
            let merged = Arc::new(rig.reader());
            merged.no_tree.store(true, Ordering::Relaxed);
            let files = merged.snapshot().unwrap().chunks().files().len();
            lines(
                d,
                &format!("merged chunks ({files} files) + tail"),
                &merged,
                &rig,
            );
        }
        eprintln!("{d} days loaded in {loaded:.0} s");
    }
}
