//! A recorded lost region that reads whole again (Q-12661, Q-12662): no series directory holds its facts, so its next
//! loss leaves none that the log no longer gives.

use std::path::PathBuf;

use super::*;
use crate::durable::lock;

const BAD: &[u8] = b"XXXXXXXX";

struct Region {
    path: PathBuf,
    at: usize,
    good: Vec<u8>,
}

impl Region {
    /// Damages the batch `k` picks across a power loss and lets a start record it.
    fn record(w: &mut World, k: usize) -> Region {
        w.step(&Step::SyncMark);
        w.power_loss();
        let log = |w: &World| -> Vec<(PathBuf, Vec<u8>)> {
            w.fs.paths()
                .into_iter()
                .filter(|p| p.starts_with(w.dir.join("log")))
                .filter_map(|p| w.fs.read(&p).map(|b| (p, b)))
                .collect()
        };
        let before = log(w);
        assert!(!damage(&w.fs, &w.env, &w.dir, k).is_empty());
        let region = before
            .into_iter()
            .zip(log(w))
            .find_map(|((path, was), (_, now))| {
                let at = (0..was.len()).find(|&i| was[i] != now[i])?;
                Some(Region {
                    path,
                    at,
                    good: was[at..at + BAD.len()].to_vec(),
                })
            })
            .expect("damaged");
        w.reopen();
        assert!(w.store().losses().iter().any(|l| l.recorded));
        w.shut();
        region
    }

    fn reads_whole(&self, w: &World) {
        w.fs.poke(&self.path, self.at, &self.good);
    }

    fn lost(&self, w: &World) {
        w.fs.poke(&self.path, self.at, BAD);
    }
}

fn one(w: &mut World, series: u32) {
    w.step(&Step::Emit(vec![(series, 0, 1, 0, false)], false));
}

/// Enough positions that a clean shutdown writes a series directory.
fn fill(w: &World) {
    let n = kvik_log::directory::cadence::SHUTDOWN_POSITIONS as i64 + 10;
    let readings: Vec<Reading> = (1..=n)
        .map(|k| Reading::new(SeriesId(3), Timestamp(T0 - k * S), Value::F64(1.0)))
        .collect();
    for chunk in readings.chunks(20_000) {
        block_on(w.store().emit(chunk)).unwrap();
    }
}

fn status_file(w: &World) -> Option<u64> {
    kvik_log::directory::generations(&*w.env.fs, &w.dir, Family::Status)
        .first()
        .map(|(id, _)| *id)
}

/// Opens the store and waits for the derived files' start work, without which a shutdown writes no series directory:
/// the run's first status file follows it.
fn reopen_started(w: &mut World) {
    let before = status_file(w);
    w.reopen();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while status_file(w) <= before {
        assert!(std::time::Instant::now() < deadline, "no status file");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn seeded(w: &World) -> bool {
    w.store().stats().ingest.start_seeded
}

/// The next start answers as the whole log does, and once a run has folded the log without the region, the start
/// after it is seeded.
fn the_loss_leaves_no_stale_directory(w: &mut World) {
    let t = w.clock.wall().0;
    let at = |whole| {
        observe(
            &w.fs,
            &w.dir,
            w.boot,
            t,
            whole,
            ScanOrder::Background,
            &[],
            t,
        )
    };
    // Not `assert_eq`: an answer lists every position of `fill`.
    assert!(at(true).out == at(false).out, "a stale directory");
    reopen_started(w);
    assert!(!seeded(w));
    w.shut();
    w.reopen();
    assert!(seeded(w), "the region is lost, so the directory is written");
    w.shut();
}

#[test]
fn a_whole_start_over_a_recorded_region_that_reads_whole_writes_no_directory() {
    let mut w = World::new();
    one(&mut w, 1);
    one(&mut w, 2);
    let region = Region::record(&mut w, 0);
    region.reads_whole(&w);
    reopen_started(&mut w);
    assert!(!seeded(&w));
    fill(&w);
    w.shut();
    w.reopen();
    assert!(!seeded(&w), "a directory holds the region's facts");
    w.shut();
    region.lost(&w);
    the_loss_leaves_no_stale_directory(&mut w);
}

#[test]
fn a_seeded_start_below_a_recorded_region_that_reads_whole_writes_no_directory() {
    let mut w = World::new();
    one(&mut w, 1);
    let through = newest_batch(&w.env, &w.dir);
    one(&mut w, 2);
    one(&mut w, 3);
    let region = Region::record(&mut w, 1);
    // The run that recorded the region wrote a directory above it: the seed goes back below.
    for (id, _) in kvik_log::directory::generations(&*w.env.fs, &w.dir, Family::Series) {
        let name = Family::Series.file_name(id);
        w.env
            .fs
            .remove_file(&w.dir.join("derived").join(name))
            .unwrap();
    }
    write_directory(&w.env, &w.dir, through);
    region.reads_whole(&w);
    reopen_started(&mut w);
    assert!(seeded(&w));
    fill(&w);
    w.shut();
    w.reopen();
    assert!(!seeded(&w), "a directory holds the region's facts");
    w.shut();
    region.lost(&w);
    the_loss_leaves_no_stale_directory(&mut w);
}

/// Q-13774: a directory written while the region was lost holds none of its facts, so no later start is seeded from it.
#[test]
fn a_scan_that_meets_a_recorded_region_that_reads_whole_voids_the_directory() {
    let mut w = World::new();
    one(&mut w, 1);
    one(&mut w, 2);
    one(&mut w, 3);
    let region = Region::record(&mut w, 1);
    write_directory(&w.env, &w.dir, usize::MAX);
    region.reads_whole(&w);
    reopen_started(&mut w);
    assert!(seeded(&w));
    w.store().writer().unwrap().wait_scan();
    w.shut();
    let left = kvik_log::directory::generations(&*w.env.fs, &w.dir, Family::Series);
    assert!(left.is_empty(), "{left:?}");
    w.reopen();
    assert!(!seeded(&w));
    let live = w.store().reader().live(SeriesId(2)).unwrap();
    assert!(
        !matches!(live, crate::read::Live::None),
        "the region's only fact"
    );
    fill(&w);
    w.shut();
    region.lost(&w);
    the_loss_leaves_no_stale_directory(&mut w);
}

/// Q-12662.
#[test]
fn a_recorded_region_that_read_whole_and_is_lost_in_the_same_run_leaves_no_directory() {
    let mut w = World::new();
    one(&mut w, 1);
    one(&mut w, 2);
    let region = Region::record(&mut w, 0);
    region.reads_whole(&w);
    reopen_started(&mut w);
    fill(&w);
    // The store's one reader, which a tree checkpoint may open before the loss, never reads the region twice.
    w.store().reader().live(SeriesId(1)).unwrap();
    let met = w.store().writer().unwrap().latch.closed_count();
    region.lost(&w);
    *lock(&w.store().writer().unwrap().reader) = None;
    w.store().reader().live(SeriesId(1)).unwrap();
    assert!(w.store().writer().unwrap().latch.closed_count() > met);
    w.shut();
    the_loss_leaves_no_stale_directory(&mut w);
}
