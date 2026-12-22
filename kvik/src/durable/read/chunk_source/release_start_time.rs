//! Time to open a store with 90 days of released segments (Q-13618), from the series directory and without one, by the
//! number of series whose only reading is released. Run by hand:
//! `cargo test --release -p kvik --lib release_start_time -- --ignored --nocapture`.

use std::time::{Duration, Instant};

use super::super::chunk_rig::{ChunkRig, T0};
use super::release_cost::release;
use crate::durable::release_executor::Releaser;
use crate::env::Monotonic;
use kvik_chunk::file::Level;
use kvik_files::release::Rules;
use kvik_log::directory::{Family, generations};
use kvik_log::fs::Fs;
use kvik_log::lease::LeaseTable;
use kvik_log::name::SegmentName;
use kvik_log::store::LOG_DIR;

const HOUR: Duration = Duration::from_secs(3_600);
const BUSY: usize = 38;
const DAYS: usize = 90;
/// The quiet series stop on this many different days.
const QUIET_DAYS: usize = 80;
const OPENS: usize = 11;

/// A closed store: `BUSY` series with a reading an hour, a segment a day, every sealed segment but the highest
/// released.
fn released(quiet: usize) -> ChunkRig {
    let name = format!("release-start-{quiet}");
    let mut rig = ChunkRig::with_config(&name, BUSY + quiet, |c| {
        c.log.seal_interval = 23 * HOUR + HOUR / 2;
    });
    let rules = Rules {
        release_after: Some(HOUR),
        grace: HOUR,
    };
    let boot = rig.config.env.boot.current().unwrap_or_default();
    let mut rel = Releaser::new(Monotonic(0), rules);
    let mut leases = LeaseTable::new(boot);
    for day in 0..DAYS {
        for hour in 0..24 {
            let t = rig.clock.wall().0 - T0;
            let mut rows: Vec<_> = (0..BUSY).map(|s| (s, t, (hour + s) as f64)).collect();
            if hour == 12 && day < QUIET_DAYS {
                rows.extend((day..quiet).step_by(QUIET_DAYS).map(|q| (BUSY + q, t, 1.0)));
            }
            if hour == 0 && day > 0 {
                rig.seal_then(&rows);
            } else {
                rig.emit(&rows);
                rig.clock.advance(HOUR);
            }
        }
        rig.compact();
        rig.merge(Level::Hour);
        rig.merge(Level::Day);
    }
    let segments = rig.w.log().as_ref().unwrap().stats().sealed_segments;
    for round in 0..4 * DAYS as i64 {
        release(&rig, &mut rel, &mut leases, round);
        rig.clock.advance(HOUR);
    }
    let freed = rel.stats().released_segments;
    assert!(freed + 2 >= segments, "{freed} of {segments} released");
    let log = rig.dir.join(LOG_DIR);
    let sealed = rig
        .fs
        .paths()
        .into_iter()
        .filter(|p| p.starts_with(&log))
        .filter_map(|p| SegmentName::parse(p.file_name()?.to_str()?))
        .filter(|n| n.sealed)
        .count();
    assert!(sealed <= 2, "{sealed} sealed segments left");
    rig.w.shutdown().unwrap();
    rig
}

/// Opens the store and gives its start the time to write its derived files, the status file last: a stop before that
/// leaves no series directory. Returns how long the open took.
fn open_and_stop(rig: &mut ChunkRig, seeded: bool) -> Duration {
    for family in [Some(Family::Status), (!seeded).then_some(Family::Series)] {
        for (_, p) in family.map_or_else(Vec::new, |f| generations(&rig.fs, &rig.dir, f)) {
            rig.fs.remove_file(&p).unwrap();
        }
    }
    let from = Instant::now();
    rig.reopen();
    let took = from.elapsed();
    let was = rig.w.counters.lock().unwrap().start_seeded;
    assert_eq!(was, seeded, "the start is of the kind measured");
    while generations(&rig.fs, &rig.dir, Family::Status).is_empty() {
        assert!(from.elapsed() < Duration::from_secs(30));
        rig.clock.advance(Duration::from_millis(100));
        std::thread::sleep(Duration::from_millis(1));
    }
    rig.w.shutdown().unwrap();
    took
}

fn opens(rig: &mut ChunkRig, quiet: usize, seeded: bool) {
    open_and_stop(rig, seeded);
    let mut took: Vec<Duration> = (0..OPENS).map(|_| open_and_stop(rig, seeded)).collect();
    took.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    println!(
        "| {quiet} | {} | {:.1} | {:.1} | {:.1} |",
        if seeded { "seeded" } else { "from the log" },
        ms(took[OPENS / 2]),
        ms(took[0]),
        ms(took[OPENS - 1]),
    );
}

#[test]
#[ignore = "a measurement, run by hand"]
fn release_start_time_by_quiet_series() {
    println!("| quiet series | start | median ms | least | most |");
    println!("|---:|---|---:|---:|---:|");
    for quiet in [0, 100, 10_000] {
        let mut rig = released(quiet);
        opens(&mut rig, quiet, true);
        opens(&mut rig, quiet, false);
    }
}
