//! A running store's heap is level however many batches it takes (Q-13912; `docs/measurements/commit-times.md`): the
//! home workload, 37 series at a reading a second each and a reading a batch, on a clock moved on by each call. Real
//! files, so that the log is not counted as heap; their syncs are left out for time. Alone in its binary, so that the
//! allocator counts these tests only, one at a time.
//!
//! The default is a run of 12 hours, judged from the third. The whole size is `KVIK_COMMIT_TIMES_HOURS=16`, in a
//! release build with `--include-ignored --nocapture`, judged from the fourth; it also starts the store again and takes
//! twice the rate. `KVIK_COMMIT_TIMES_DIR` is a scratch directory for the stores (default the temporary one).

#![forbid(unsafe_code)]

mod common;

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use common::durable::gauge;
use common::settle::settle_retrying;
use common::{block_on, start};
use kvik::env::{DirEntry, Env, FileIdentity, Fs, FsFile, ManualClock, OpenMode, Space, StdFs};
use kvik::{
    Consumer, DeliveryKind, Funnel, Gate, Input, Level, LogConfig, MarkSync, Reading, Select,
    SeriesId, Start, Store, StoreConfig, Value,
};
use peak_alloc::PeakAlloc;

#[global_allocator]
static HEAP: PeakAlloc = PeakAlloc;

const SERIES: u64 = 37;
const HOUR: u64 = 3_600;
/// How much faster than the process's the store's clock goes, at most: twice the rate keeps up in a release build in the
/// whole size, and the rate itself in any build in a shorter one. The log's own timers are on the process's, so
/// their intervals are this much shorter. The summary tree's checkpoints wait for that clock too, with no setting, so
/// the test makes each.
const SPEED: [u32; 2] = [160, 400];
/// Seconds between two checkpoints of the summary tree.
const CHECKPOINT: u64 = 900;
/// `limits.delivery_memory` unless set, which a consumer that is down fills in about two hours.
const DELIVERY_MEMORY: u64 = 64 << 20;
/// The most the heap may grow in an hour. Unbounded commit times take 3.5 MiB.
const GROWTH: f64 = 1_048_576.0;

/// The operating system's files, with no sync.
#[derive(Debug)]
struct Unsynced;

#[derive(Debug)]
struct UnsyncedFile(Box<dyn FsFile>);

impl Fs for Unsynced {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        Ok(Box::new(UnsyncedFile(StdFs.open(path, mode)?)))
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        StdFs.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        StdFs.read_dir(path)
    }
    fn read_names(&self, path: &Path) -> io::Result<Vec<String>> {
        StdFs.read_names(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        StdFs.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        StdFs.remove_file(path)
    }
    fn sync_dir(&self, _: &Path) -> io::Result<()> {
        Ok(())
    }
    fn space(&self, path: &Path) -> io::Result<Space> {
        StdFs.space(path)
    }
    fn device(&self, path: &Path) -> io::Result<Option<u64>> {
        StdFs.device(path)
    }
    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
        StdFs.hard_link(from, to)
    }
}

impl FsFile for UnsyncedFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.0.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.0.write_at(buf, offset)
    }
    fn sync_data(&self) -> io::Result<()> {
        Ok(())
    }
    fn sync_all(&self) -> io::Result<()> {
        Ok(())
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.0.len()
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.0.try_lock_exclusive()
    }
    fn try_lock_shared(&self) -> io::Result<bool> {
        self.0.try_lock_shared()
    }
    fn identity(&self) -> io::Result<Option<FileIdentity>> {
        self.0.identity()
    }
    fn linked(&self) -> io::Result<bool> {
        self.0.linked()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    /// A consumer of every reading that confirms each.
    Follows,
    /// One that never takes a delivery.
    Down,
    /// A gate whose first transition is taken and never confirmed.
    GateOpen,
    /// A consumer that confirms each, and a start half-way from the seed.
    Seeded,
    /// The same from the whole log.
    WholeLog,
}

struct Rig {
    dir: PathBuf,
    clock: ManualClock,
    hours: f64,
    speed: u32,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Rig {
    fn new(shape: Shape, scale: u64) -> Self {
        let var = |k| std::env::var(k).ok().filter(|v: &String| !v.is_empty());
        let root = var("KVIK_COMMIT_TIMES_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let hours = var("KVIK_COMMIT_TIMES_HOURS").map_or(12.0, |h| h.parse().expect("hours"));
        let name = format!("kvik-commit-times-{shape:?}-{scale}-{}", std::process::id());
        let dir = root.join(name);
        let _ = std::fs::remove_dir_all(&dir);
        Rig {
            dir,
            clock: ManualClock::new(start()),
            hours,
            speed: SPEED[usize::from(hours < 16.0)],
        }
    }

    fn open(&self) -> Store {
        let mut env = Env::test(self.clock.clone());
        env.fs = Arc::new(Unsynced);
        let mut log = LogConfig::default();
        log.min_sync_interval = Duration::ZERO;
        log.seal_interval /= self.speed;
        log.mark_sync = MarkSync::Interval(Duration::from_secs(1) / self.speed);
        let mut c = StoreConfig::new(&self.dir, "Etc/UTC")
            .create_if_missing(true)
            .env(env)
            .log(log);
        // Filled by the quarter of the run that the bar starts at.
        let part = (self.hours / 16.0).min(1.0);
        c.limits.delivery_memory = (DELIVERY_MEMORY as f64 * part) as u64;
        block_on(Store::open(c)).unwrap()
    }
}

/// The summary tree's files, as one number that changes when a checkpoint publishes.
fn tree(dir: &Path) -> u64 {
    let mut names: Vec<_> = std::fs::read_dir(dir.join("tree"))
        .map(|d| d.map(|e| e.unwrap().file_name()).collect())
        .unwrap_or_default();
    names.sort_unstable();
    let mut h = DefaultHasher::new();
    names.hash(&mut h);
    h.finish()
}

/// A consumer whose every delivery is confirmed.
fn drain(c: &mut Consumer) {
    while let Some(d) = c.try_next().unwrap() {
        block_on(c.confirm(d.id)).unwrap();
    }
}

fn take(s: &Store, shape: Shape, ids: &[SeriesId]) -> Consumer {
    let mut c = block_on(s.consumer("sink", Start::Now, Select::None)).unwrap();
    if shape == Shape::GateOpen {
        let gate = Gate::levels(Input::value(ids[0]), [Level::above(50.0).clear(40.0)]);
        block_on(c.watch("high", gate)).unwrap();
    } else {
        block_on(c.route(Funnel::facts(Select::Ids(ids.to_vec())))).unwrap();
    }
    drain(&mut c);
    c
}

fn mib(bytes: f64) -> f64 {
    bytes / f64::from(1 << 20)
}

/// The heap grown an hour between the first and the last quarter of `samples`, each with its hour. Segment buffers and a
/// checkpoint's memory come and go within the time between two checkpoints, so a quarter's heap is the median of the
/// lowest points of those times.
fn growth(samples: &[(f64, usize)]) -> f64 {
    let n = (samples.len() / 4).max(1);
    let low = |part: &[(f64, usize)]| {
        let checkpoint = |s: &(f64, usize)| (s.0 * (HOUR / CHECKPOINT) as f64) as u64;
        let mut lows: Vec<_> = part
            .chunk_by(|a, b| checkpoint(a) == checkpoint(b))
            .map(|c| *c.iter().min_by_key(|(_, b)| *b).unwrap())
            .collect();
        lows.sort_unstable_by_key(|(_, b)| *b);
        lows[lows.len() / 2]
    };
    let (h0, first) = low(&samples[..n]);
    let (h1, last) = low(&samples[samples.len() - n..]);
    (last as f64 - first as f64) / (h1 - h0)
}

fn level(shape: Shape, scale: u64) {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let rig = Rig::new(shape, scale);
    let began = Instant::now();
    let mut s = rig.open();
    let ids: Vec<SeriesId> = (0..SERIES * scale)
        .map(|k| block_on(s.define_series(gauge(&format!("site/r{k}/m")))).unwrap())
        .collect();
    let mut c = take(&s, shape, &ids);
    let a_call = Duration::from_nanos(1_000_000_000 / ids.len() as u64);
    let calls = (rig.hours * HOUR as f64) as u64 * ids.len() as u64;
    // One a minute in the whole size.
    let every = (calls / 960).max(1);
    let mut samples = Vec::with_capacity(1_000);
    let mut starts = 0;
    let (mut trees, mut checkpoints) = (tree(&rig.dir), 0);
    for k in 0..calls {
        rig.clock.advance(a_call);
        let due = a_call * u32::try_from(k).unwrap() / rig.speed;
        std::thread::sleep(due.saturating_sub(began.elapsed()));
        let round = k / ids.len() as u64;
        let r = Reading::new(
            ids[(k % ids.len() as u64) as usize],
            rig.clock.wall(),
            Value::F64((round % 100) as f64),
        );
        block_on(s.emit(&[r])).unwrap();
        match shape {
            Shape::Down => {}
            // The first transition stays unconfirmed, and nothing more is asked for.
            Shape::GateOpen => {
                if round == 60 && k % ids.len() as u64 == 0 {
                    let d = c.try_next().unwrap().expect("a transition");
                    assert!(matches!(d.kind, DeliveryKind::Transition(_)), "{d:?}");
                }
            }
            _ if k % 37 == 0 => drain(&mut c),
            _ => {}
        }
        if k + 1 == calls / 2 && matches!(shape, Shape::Seeded | Shape::WholeLog) {
            drain(&mut c);
            drop(c);
            block_on(s.shutdown()).unwrap();
            drop(s);
            if shape == Shape::WholeLog {
                std::fs::remove_dir_all(rig.dir.join("derived")).unwrap();
            }
            s = rig.open();
            assert_eq!(s.stats().ingest.start_seeded, shape == Shape::Seeded);
            c = take(&s, shape, &ids);
            starts = samples.len();
        }
        if (k + 1) % (CHECKPOINT * ids.len() as u64) == 0 {
            settle_retrying(|| s.settle());
        }
        if (k + 1) % every == 0 {
            // The deliverer has taken what was emitted.
            s.tick().unwrap();
            let hour = (k + 1) as f64 / (ids.len() as u64 * HOUR) as f64;
            let now = tree(&rig.dir);
            checkpoints += u32::from(std::mem::replace(&mut trees, now) != now);
            samples.push((hour, HEAP.current_usage()));
        }
    }
    println!(
        "{shape:?}, x{scale}, {} h, {calls} batches, {checkpoints} changes of the tree, {:.0} s:",
        rig.hours,
        began.elapsed().as_secs_f64()
    );
    for part in samples.chunks(samples.len() / 16) {
        let by = |f: fn(&[usize]) -> usize| {
            let b: Vec<usize> = part.iter().map(|(_, b)| *b).collect();
            mib(f(&b) as f64)
        };
        println!(
            "  to hour {:.2}: lowest {:.1} MiB, highest {:.1} MiB",
            part.last().unwrap().0,
            by(|b| *b.iter().min().unwrap()),
            by(|b| *b.iter().max().unwrap())
        );
    }
    drop(c);
    block_on(s.shutdown()).unwrap();
    // A start is judged once its own reads and the first checkpoint after it are over.
    let judged = &samples[(samples.len() / 4).max(starts + starts / 4)..];
    let g = growth(judged);
    println!(
        "  from hour {:.2} to {:.2}: {:+.3} MiB an hour",
        judged[0].0,
        judged.last().unwrap().0,
        mib(g)
    );
    assert!(g < GROWTH, "{shape:?}, x{scale}: {:.2} MiB an hour", mib(g));
}

/// The least the default run judges: nine hours, a reading every 15 seconds.
#[test]
fn growth_is_seen_and_one_low_reading_is_not() {
    let heap = |an_hour: f64| {
        let at = |k: u32| {
            let hour = 1.0 + f64::from(k) / 240.0;
            // Three states of the segment buffers.
            let swing = f64::from(k % 3) * 2.0 * GROWTH;
            (hour, (20.0 * GROWTH + swing + hour * an_hour) as usize)
        };
        (0..720).map(at).collect::<Vec<_>>()
    };
    assert!(growth(&heap(1.1 * GROWTH)) > GROWTH);
    let mut level = heap(0.0);
    assert_eq!(growth(&level), 0.0);
    level[100].1 -= 4 << 20;
    assert_eq!(growth(&level), 0.0);
}

mod a_running_stores_heap_is_level {
    use super::{Shape, level};

    #[test]
    fn with_a_consumer_that_follows() {
        level(Shape::Follows, 1);
    }

    #[test]
    fn with_a_consumer_that_is_down() {
        level(Shape::Down, 1);
    }

    #[test]
    fn with_a_transition_unconfirmed() {
        level(Shape::GateOpen, 1);
    }

    #[test]
    #[ignore = "of the whole size"]
    fn over_a_start_from_the_seed() {
        level(Shape::Seeded, 1);
    }

    #[test]
    #[ignore = "of the whole size"]
    fn over_a_start_from_the_whole_log() {
        level(Shape::WholeLog, 1);
    }

    #[test]
    #[ignore = "of the whole size"]
    fn at_twice_the_rate() {
        for shape in [
            Shape::Follows,
            Shape::Down,
            Shape::GateOpen,
            Shape::Seeded,
            Shape::WholeLog,
        ] {
            level(shape, 2);
        }
    }
}
