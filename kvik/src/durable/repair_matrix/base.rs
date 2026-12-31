//! The history every case starts from, on both sides, built once per process and handed out as a snapshot.
//!
//! Segment 0 holds the definitions and the tzdata entry, and is never damaged. Segments 1 to 3 compact to one file
//! each. Segment 4 holds facts of two days at interleaved positions, so its run writes two files whose ranges
//! overlap. A third series has facts in the damaged files' days alone, so that every loss may take its newest. Segment 5 is compacted too and never damaged or released: the highest sealed segment always stays
//! (`docs/spec.md` §7). The segment above it stays open.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use kvik_files::appender::{Appender, Opened};
use kvik_files::desc::{FileDescription, kind};
use kvik_files::record::Body;
use kvik_files::residence::{RELEASED_DEEP, RELEASED_NO_COPY, Residence};
use kvik_log::fs::Fs;
use kvik_log::name::SegmentName;
use kvik_log::store::LOG_DIR;

use super::bucket::{Bucket, Copies, Objects};
use super::twin::Twin;
use crate::config::{LogConfig, RepairConfig, StoreConfig};
use crate::durable::manifest::listing::LISTS;
use crate::durable::read::chunk_rig::{ChunkRig, SEAL, T0};
use crate::durable::{Emitted, LOG_ON_ENV_CLOCK, Writer, acks};
use crate::env::{Env, ManualClock, MemFs};
use crate::error::OpenError;
use crate::series::{Kind, SeriesSpec};
use crate::types::{Intent, Outcome, Position, Reading, SeriesId, Value};
use crate::{Timestamp, ValueType};

pub(super) const DIR: &str = "durable-unit/chunks/repair-matrix";
/// The least there is: every case copies the open one.
pub(super) const SEGMENT: u64 = 16 << 20;
const DAY: i64 = 86_400_000_000_000;

/// The files of runs 1 to 3, one a segment.
pub(super) const ONE: usize = 0;
pub(super) const TWO: usize = 1;
/// The two files of run 4: `LOWER`'s range starts and ends one position below `UPPER`'s.
pub(super) const LOWER: usize = 3;
pub(super) const UPPER: usize = 4;
/// How many files have a role.
pub(super) const FILES: usize = 5;

/// The role of the file that holds the facts of a day.
fn role_of(day: i64) -> Option<usize> {
    match day {
        8 => Some(ONE),
        7 => Some(TWO),
        6 => Some(2),
        5 => Some(LOWER),
        4 => Some(UPPER),
        _ => None,
    }
}

/// A fact of the history, and the role of its file.
#[derive(Clone, Copy, Debug)]
pub(super) struct Past {
    pub(super) series: SeriesId,
    pub(super) t: i64,
    pub(super) role: Option<usize>,
}

/// Whether the compacted segments are on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Base {
    Kept,
    Released,
    /// Released once every listed file was copied to the bucket.
    Copied,
}

/// The stopped stores and what a case needs to go on from one.
pub(super) struct Built {
    kept: (MemFs, Twin),
    released: (MemFs, Twin),
    copied: (MemFs, Twin),
    /// The bucket of [`Base::Copied`].
    pub(super) objects: Objects,
    pub(super) wall: Timestamp,
    pub(super) power: SeriesId,
    pub(super) note: SeriesId,
    pub(super) spare: SeriesId,
    pub(super) facts: Vec<Past>,
}

impl Built {
    pub(super) fn get() -> &'static Built {
        static BUILT: OnceLock<Built> = OnceLock::new();
        BUILT.get_or_init(build)
    }

    pub(super) fn copy(&self, base: Base) -> (MemFs, Twin) {
        let (fs, twin) = match base {
            Base::Kept => &self.kept,
            Base::Released => &self.released,
            Base::Copied => &self.copied,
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
        segment_size: SEGMENT,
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
    try_open(config).unwrap()
}

/// [`open`], for a store that may be stopped on the way.
pub(super) fn try_open(config: &StoreConfig) -> Result<Arc<Writer>, OpenError> {
    LOG_ON_ENV_CLOCK.set(false);
    LISTS.set(false);
    let w = Writer::open(config);
    LISTS.set(true);
    w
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
    facts: Vec<Past>,
}

impl Builder {
    /// One batch with a fact of each of `days`, counted back from `T0`, then one of the third series for each day of a
    /// role, the earlier day first. The model has those as facts of the first series: it writes a file a series.
    fn batch(&mut self, days: &[i64]) {
        let mut spare = days.to_vec();
        spare.retain(|d| role_of(*d).is_some());
        spare.sort_by_key(|d| std::cmp::Reverse(*d));
        spare.dedup();
        let of = |series, days: Vec<i64>| days.into_iter().map(move |d| (series, d));
        let rows = of(self.rig.ids[0], days.to_vec()).chain(of(self.rig.ids[2], spare));
        let mut times = Vec::new();
        let mut rs = Vec::new();
        for (series, d) in rows {
            self.rows += 1;
            let t = T0 - d * DAY + self.rows * 1_000_000_000;
            times.push((d, t));
            rs.push(Reading::new(series, Timestamp(t), Value::F64(t as f64)));
            let role = role_of(d);
            self.facts.push(Past { series, t, role });
        }
        let got = commit(&self.rig.w, &rs, Some(&self.rig.clock));
        self.twin.batch(&times, &got);
    }

    /// Seals the open segment, then commits `days`' batch, the next one's first.
    fn seal_then(&mut self, days: &[i64]) {
        let w = self.rig.w.clone();
        let watch = w.log().as_ref().unwrap().watch();
        let stats = || w.log().as_ref().unwrap().stats();
        let before = stats();
        self.rig.clock.advance(SEAL + Duration::from_secs(1));
        let deadline = Instant::now() + Duration::from_secs(60);
        let (sealed, open) = (before.sealed_segments, before.open_file_id);
        while stats().sealed_segments == sealed || stats().open_file_id == open {
            assert!(Instant::now() < deadline, "no segment sealed");
            self.rig.clock.advance(Duration::from_millis(100));
            // The writer sleeps on real time: asking for the mark gives it the turn a due seal needs.
            watch.sync_mark().unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
        self.twin.model.seal_active();
        self.batch(days);
    }

    /// Compacts the sealed segment on both sides, a file a day it holds, and pairs its files when `pair` says so.
    fn compact(&mut self, files: usize, pair: bool) {
        let id = self.rig.w.store_id;
        let before = live_files(&self.rig.fs, &id);
        self.rig.compact();
        let mut new = live_files(&self.rig.fs, &id);
        new.retain(|d| !before.contains(d));
        new.sort_by_key(|d| d.range);
        let twins = self.twin.model.compact(None).unwrap();
        if pair {
            assert_eq!(new.len(), files);
            self.twin.pair(&new, &twins);
        }
    }
}

fn build() -> Built {
    let rig = ChunkRig::with_config("repair-matrix", 0, |c| {
        c.log.segment_size = SEGMENT;
        c.tree.enabled = false;
        c.scrub.period = None;
    });
    let mut b = Builder {
        rig,
        twin: Twin::new(T0),
        rows: 0,
        facts: Vec::new(),
    };
    let value = ValueType::F64;
    let power = SeriesSpec::new("plant/line-1/power", Kind::Gauge { value }, "kW");
    b.rig.define(&power);
    b.rig
        .define(&SeriesSpec::new("plant/line-1/note", Kind::Text, ""));
    let spare = SeriesSpec::new("plant/line-1/spare", Kind::Gauge { value }, "kW");
    b.rig.define(&spare);
    b.batch(&[9]);
    for (run, day) in [(0, 8), (1, 7), (2, 6)] {
        b.seal_then(&[day]);
        b.compact(1, run > 0);
        b.batch(&[day, day]);
    }
    b.seal_then(&[5, 4, 5]);
    b.compact(1, true);
    b.batch(&[4, 5, 4]);
    b.seal_then(&[3]);
    b.compact(2, true);
    b.seal_then(&[0]);
    b.compact(1, false);

    let rig = b.rig;
    let (fs, id) = (rig.fs.clone(), rig.w.store_id);
    let wall = rig.config.env.clock.wall();
    rig.w.shutdown().unwrap();
    drop(rig.w);
    LOG_ON_ENV_CLOCK.set(false);
    b.twin.model.advance(wall.0 - T0);
    let kept = (fs.snapshot(), b.twin.clone());
    let (fs_copied, objects) = copied(&kept.0, wall);
    release(&fs_copied, id, wall, RELEASED_DEEP);
    let mut twin_copied = kept.1.clone();
    // First: an object of a released segment would hold every position a file loses.
    twin_copied.release();
    twin_copied.model.disk.bucket.reachable = true;
    assert!(twin_copied.model.upload() > 0);
    release(&fs, id, wall, RELEASED_NO_COPY);
    b.twin.release();
    Built {
        kept,
        released: (fs.snapshot(), b.twin),
        copied: (fs_copied, twin_copied),
        objects,
        wall,
        power: rig.ids[0],
        note: rig.ids[1],
        spare: rig.ids[2],
        facts: b.facts,
    }
}

/// A copy of the stopped store `kept` whose every listed file is in a bucket, and the bucket's objects.
fn copied(kept: &MemFs, wall: Timestamp) -> (MemFs, Objects) {
    let fs = kept.snapshot();
    let clock = ManualClock::new(wall);
    let w = open(&config(&fs, &clock, RepairConfig::default()));
    let bucket = Arc::new(Bucket::default());
    let mut copies = Copies::new(&w, bucket.clone());
    assert_eq!(copies.upload(&w), None);
    drop(copies);
    w.shutdown().unwrap();
    (fs.snapshot(), bucket.objects())
}

/// Releases the compacted segments of the stopped store below the highest: one residence record, then the unlinks.
fn release(fs: &MemFs, store_id: [u8; 16], wall: Timestamp, residence: u8) {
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
        residence,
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
