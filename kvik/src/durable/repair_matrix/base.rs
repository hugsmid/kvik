//! The history every case starts from, on both sides, built once per process and handed out as a snapshot.
//!
//! Segment 0 holds the definitions and the tzdata entry, and is never damaged. Segments 1 to 3 compact to one file
//! each. Segment 4 holds facts of two days at interleaved positions, so its run writes two files whose ranges
//! overlap. Segment 5 is compacted too and never damaged or released: the highest sealed segment always stays
//! (`docs/spec.md` §7). The segment above it stays open.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use kvik_files::appender::{Appender, Opened};
use kvik_files::desc::{FileDescription, kind};
use kvik_files::record::Body;
use kvik_files::residence::{RELEASED_NO_COPY, Residence};
use kvik_log::fs::Fs;
use kvik_log::name::SegmentName;
use kvik_log::store::LOG_DIR;

use super::twin::Twin;
use crate::config::{LogConfig, RepairConfig, StoreConfig};
use crate::durable::manifest::listing::LISTS;
use crate::durable::read::chunk_rig::{ChunkRig, SEAL, T0};
use crate::durable::{Emitted, LOG_ON_ENV_CLOCK, Writer, acks};
use crate::env::{Env, ManualClock, MemFs};
use crate::series::{Kind, SeriesSpec};
use crate::types::{Intent, Outcome, Position, Reading, SeriesId, Value};
use crate::{Timestamp, ValueType};

pub(super) const DIR: &str = "durable-unit/chunks/repair-matrix";
const DAY: i64 = 86_400_000_000_000;

/// The files of runs 1 to 3, one a segment.
pub(super) const ONE: usize = 0;
pub(super) const TWO: usize = 1;
/// The two files of run 4: `LOWER`'s range starts and ends one position below `UPPER`'s.
pub(super) const LOWER: usize = 3;
pub(super) const UPPER: usize = 4;

/// Whether the compacted segments are on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Base {
    Kept,
    Released,
}

/// The two stopped stores and what a case needs to go on from one.
pub(super) struct Built {
    kept: (MemFs, Twin),
    released: (MemFs, Twin),
    pub(super) wall: Timestamp,
    pub(super) power: SeriesId,
    pub(super) note: SeriesId,
}

impl Built {
    pub(super) fn get() -> &'static Built {
        static BUILT: OnceLock<Built> = OnceLock::new();
        BUILT.get_or_init(|| (0..20).find_map(|_| build()).unwrap())
    }

    pub(super) fn copy(&self, base: Base) -> (MemFs, Twin) {
        let (fs, twin) = match base {
            Base::Kept => &self.kept,
            Base::Released => &self.released,
        };
        (fs.snapshot(), twin.clone())
    }
}

/// The configuration of every open: no job, check or turn of the store's own.
pub(super) fn config(fs: &MemFs, clock: &ManualClock, repair: RepairConfig) -> StoreConfig {
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(fs.clone());
    let log = LogConfig {
        seal_interval: SEAL,
        ..LogConfig::default()
    };
    let mut c = StoreConfig::new(DIR, "Etc/UTC")
        .env(env)
        .log(log)
        .repair(repair);
    c.chunk_job = true;
    c.tree.enabled = false;
    c.scrub.period = None;
    c
}

/// Opens the store with its log on real time, so that a jump of days seals nothing.
pub(super) fn open(config: &StoreConfig) -> Arc<Writer> {
    LOG_ON_ENV_CLOCK.set(false);
    LISTS.set(false);
    let w = Writer::open(config);
    LISTS.set(true);
    w.unwrap()
}

/// One batch; `clock` moves while it waits, for a log that runs on it.
pub(super) fn commit(
    w: &Arc<Writer>,
    rs: &[Reading],
    clock: Option<&ManualClock>,
) -> Vec<Position> {
    let ack = match w.emit(rs, Intent::Normal, true).unwrap() {
        Emitted::Ready(ack) => ack,
        Emitted::Queued(mut q) => {
            let mut cx = Context::from_waker(Waker::noop());
            loop {
                if let Poll::Ready(r) = q.poll(&mut cx) {
                    break q.finish(r).unwrap();
                }
                if let Some(c) = clock {
                    c.advance(Duration::from_millis(1));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    };
    let position = |o: &Outcome| match o {
        Outcome::Recorded { position, .. } => *position,
        o => panic!("{o:?}"),
    };
    ack.outcomes.iter().map(position).collect()
}

/// The live compacted files of the store on `fs`.
pub(super) fn live_files(fs: &MemFs, store_id: &[u8; 16]) -> Vec<FileDescription> {
    let c = acks::catalogue(fs, Path::new(DIR), store_id).unwrap();
    c.live()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .map(|e| e.description.clone())
        .collect()
}

struct Builder {
    rig: ChunkRig,
    twin: Twin,
    rows: i64,
    /// The first position of the batch that sealed the last segment.
    sealing: Position,
}

impl Builder {
    /// One batch with a fact of each of `days`, counted back from `T0`.
    fn batch(&mut self, days: &[i64]) -> Position {
        let times: Vec<(i64, i64)> = days
            .iter()
            .map(|&d| {
                self.rows += 1;
                (d, T0 - d * DAY + self.rows * 1_000_000_000)
            })
            .collect();
        let power = self.rig.ids[0];
        let rs: Vec<Reading> = times
            .iter()
            .map(|&(_, t)| Reading::new(power, Timestamp(t), Value::F64(t as f64)))
            .collect();
        let got = commit(&self.rig.w, &rs, Some(&self.rig.clock));
        self.twin.batch(&times, &got);
        got[0]
    }

    /// Seals the open segment by time: `days`' batch goes to the next one, and seals first only once that segment is
    /// ready ([`Self::compact`] checks it).
    fn seal_then(&mut self, days: &[i64]) {
        let w = self.rig.w.clone();
        let sealed = || w.log().as_ref().unwrap().stats().sealed_segments;
        let before = sealed();
        let log = Path::new(DIR).join(LOG_DIR);
        let open = |p: &PathBuf| p.starts_with(&log) && p.extension().is_some_and(|e| e == "open");
        until(|| self.rig.fs.paths().iter().filter(|p| open(p)).count() == 2);
        self.rig.clock.advance(SEAL + Duration::from_secs(1));
        self.twin.model.seal_active();
        self.sealing = self.batch(days);
        until(|| {
            self.rig.clock.advance(Duration::from_millis(100));
            sealed() > before
        });
    }

    /// Compacts the sealed segment on both sides and pairs its files when `pair` says so. `None` when the batch that
    /// sealed the segment went to it.
    fn compact(&mut self, files: usize, pair: bool) -> Option<()> {
        let id = self.rig.w.store_id;
        let before = live_files(&self.rig.fs, &id);
        self.rig.compact();
        let mut new = live_files(&self.rig.fs, &id);
        new.retain(|d| !before.contains(d));
        let through = new.iter().filter_map(|d| d.range).map(|r| r.1).max();
        if through >= Some((self.sealing.generation, self.sealing.sequence)) {
            return None;
        }
        new.sort_by_key(|d| d.range);
        let twins = self.twin.model.compact(None).unwrap();
        if pair {
            assert_eq!(new.len(), files);
            self.twin.pair(&new, &twins);
        }
        Some(())
    }
}

/// Waits for the log's threads.
fn until(mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "the log never got there");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The two bases; `None` when a batch lost the race with the segment it was to open.
fn build() -> Option<Built> {
    let rig = ChunkRig::with_config("repair-matrix", 0, |c| {
        c.tree.enabled = false;
        c.scrub.period = None;
    });
    let mut b = Builder {
        rig,
        twin: Twin::new(T0),
        rows: 0,
        sealing: Position::default(),
    };
    let value = ValueType::F64;
    let power = SeriesSpec::new("plant/line-1/power", Kind::Gauge { value }, "kW");
    b.rig.define(&power);
    b.rig
        .define(&SeriesSpec::new("plant/line-1/note", Kind::Text, ""));
    b.batch(&[9]);
    b.batch(&[9]);
    for (run, day) in [(0, 8), (1, 7), (2, 6)] {
        b.seal_then(&[day]);
        b.compact(1, run > 0)?;
        b.batch(&[day, day]);
    }
    b.seal_then(&[5, 4, 5]);
    b.compact(1, true)?;
    b.batch(&[4, 5, 4]);
    b.seal_then(&[3]);
    b.compact(2, true)?;
    b.seal_then(&[0]);
    b.compact(1, false)?;

    let rig = b.rig;
    let (fs, id) = (rig.fs.clone(), rig.w.store_id);
    let wall = rig.config.env.clock.wall();
    rig.w.shutdown().unwrap();
    drop(rig.w);
    LOG_ON_ENV_CLOCK.set(false);
    b.twin.model.advance(wall.0 - T0);
    let kept = (fs.snapshot(), b.twin.clone());
    release(&fs, id, wall);
    b.twin.release();
    Some(Built {
        kept,
        released: (fs.snapshot(), b.twin),
        wall,
        power: rig.ids[0],
        note: rig.ids[1],
    })
}

/// Releases the compacted segments of the stopped store below the highest: one residence record, then the unlinks.
fn release(fs: &MemFs, store_id: [u8; 16], wall: Timestamp) {
    let Opened::Ready(mut a) = Appender::open(fs, Path::new(DIR), store_id, 0).unwrap() else {
        panic!("the manifest is whole");
    };
    let mut segments: Vec<FileDescription> = a
        .catalogue()
        .live()
        .filter(|e| e.description.kind == kind::LOG_SEGMENT)
        .map(|e| e.description.clone())
        .collect();
    segments.sort_by_key(|d| d.range);
    segments.pop();
    assert_eq!(segments.len(), 5);
    let record = Residence {
        segments: segments.clone(),
        residence: RELEASED_NO_COPY,
    };
    let body: Body = record.to_body();
    a.append(body, wall.0).unwrap();
    let log = Path::new(DIR).join(LOG_DIR);
    for d in &segments {
        let name = SegmentName {
            generation: d.generation,
            file_id: d.file_id,
            sealed: true,
        };
        fs.remove_file(&log.join(name.to_string())).unwrap();
    }
    fs.sync_dir(&log).unwrap();
}
