//! The history every case starts from, on both sides, built once per process and handed out as a snapshot.
//!
//! Segment 0 holds the definitions and the tzdata entry, and is never damaged. Segments 1 to 3 compact to one file
//! each. Segment 4 holds facts of two days at interleaved positions, so its run writes two files whose ranges
//! overlap. Segment 5 is compacted too and never damaged or released: the highest sealed segment always stays
//! (`docs/spec.md` §7). The segment above it stays open.
//!
//! [`Base::Sealed`] is the released store with that segment and one more sealed and listed but not compacted, each of
//! facts alone in three batches, below an open one that holds a batch.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use kvik_files::appender::{Appender, Opened};
use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_files::record::Body;
use kvik_files::residence::{RELEASED_NO_COPY, Residence};
use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::Fs;
use kvik_log::name::SegmentName;
use kvik_log::store::LOG_DIR;
use kvik_log::writer::describe_sealed;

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

/// The sealed segments of [`Base::Sealed`]: `COVERED` lies under a compacted run, the others hold the only copy of
/// their facts.
pub(super) const COVERED: usize = 0;
pub(super) const BARE: usize = 1;
pub(super) const NEXT_BARE: usize = 2;

/// Whether the compacted segments are on disk, and whether there are sealed ones besides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Base {
    Kept,
    Released,
    Sealed,
}

/// The stopped stores and what a case needs to go on from one.
pub(super) struct Built {
    kept: (MemFs, Twin),
    released: (MemFs, Twin),
    wall: Timestamp,
    pub(super) power: SeriesId,
    pub(super) note: SeriesId,
}

impl Built {
    pub(super) fn get() -> &'static Built {
        static BUILT: OnceLock<Built> = OnceLock::new();
        BUILT.get_or_init(build)
    }

    /// A copy of `base`, with the wall time it stopped at.
    pub(super) fn copy(&self, base: Base) -> (MemFs, Twin, Timestamp) {
        static SEALED: OnceLock<(MemFs, Twin, Timestamp)> = OnceLock::new();
        let ((fs, twin), wall) = match base {
            Base::Kept => (&self.kept, self.wall),
            Base::Released => (&self.released, self.wall),
            Base::Sealed => {
                let (fs, twin, wall) = SEALED.get_or_init(|| build_sealed(self));
                return (fs.snapshot(), twin.clone(), *wall);
            }
        };
        (fs.snapshot(), twin.clone(), wall)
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
    open_unlisted(config)
}

fn open_unlisted(config: &StoreConfig) -> Result<Arc<Writer>, OpenError> {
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

/// An open store whose log runs on `clock`, and its twin.
struct Growing {
    w: Arc<Writer>,
    clock: ManualClock,
    power: SeriesId,
    twin: Twin,
    /// The facts so far: each has a time of its own.
    rows: i64,
}

impl Growing {
    /// One batch with a fact of each of `days`, counted back from `T0`.
    fn batch(&mut self, days: &[i64]) {
        let times: Vec<(i64, i64)> = days
            .iter()
            .map(|&d| {
                self.rows += 1;
                (d, T0 - d * DAY + self.rows * 1_000_000_000)
            })
            .collect();
        let rs: Vec<Reading> = times
            .iter()
            .map(|&(_, t)| Reading::new(self.power, Timestamp(t), Value::F64(t as f64)))
            .collect();
        let got = commit(&self.w, &rs, Some(&self.clock));
        self.twin.batch(&times, &got);
    }

    /// Seals the open segment, then commits `days`' batch, the next one's first.
    fn seal_then(&mut self, days: &[i64]) {
        let w = self.w.clone();
        let watch = w.log().as_ref().unwrap().watch();
        let stats = || w.log().as_ref().unwrap().stats();
        let before = stats();
        self.clock.advance(SEAL + Duration::from_secs(1));
        let deadline = Instant::now() + Duration::from_secs(60);
        let (sealed, open) = (before.sealed_segments, before.open_file_id);
        while stats().sealed_segments == sealed || stats().open_file_id == open {
            assert!(Instant::now() < deadline, "no segment sealed");
            self.clock.advance(Duration::from_millis(100));
            // The writer sleeps on real time: asking for the mark gives it the turn a due seal needs.
            watch.sync_mark().unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
        self.twin.model.seal_active();
        self.batch(days);
    }
}

struct Builder {
    rig: ChunkRig,
    on: Growing,
}

impl Builder {
    /// Compacts the sealed segment on both sides, a file a day it holds, and pairs its files when `pair` says so.
    fn compact(&mut self, files: usize, pair: bool) {
        let id = self.rig.w.store_id;
        let before = live_files(&self.rig.fs, &id);
        self.rig.compact();
        let mut new = live_files(&self.rig.fs, &id);
        new.retain(|d| !before.contains(d));
        new.sort_by_key(|d| d.range);
        let twins = self.on.twin.model.compact(None).unwrap();
        if pair {
            assert_eq!(new.len(), files);
            self.on.twin.pair(&new, &twins);
        }
    }
}

fn build() -> Built {
    let mut rig = ChunkRig::with_config("repair-matrix", 0, |c| {
        c.log.segment_size = SEGMENT;
        c.tree.enabled = false;
        c.scrub.period = None;
    });
    let value = ValueType::F64;
    let power = SeriesSpec::new("plant/line-1/power", Kind::Gauge { value }, "kW");
    rig.define(&power);
    rig.define(&SeriesSpec::new("plant/line-1/note", Kind::Text, ""));
    let on = Growing {
        w: rig.w.clone(),
        clock: rig.clock.clone(),
        power: rig.ids[0],
        twin: Twin::new(T0),
        rows: 0,
    };
    let mut b = Builder { rig, on };
    b.on.batch(&[9]);
    for (run, day) in [(0, 8), (1, 7), (2, 6)] {
        b.on.seal_then(&[day]);
        b.compact(1, run > 0);
        b.on.batch(&[day, day]);
    }
    b.on.seal_then(&[5, 4, 5]);
    b.compact(1, true);
    b.on.batch(&[4, 5, 4]);
    b.on.seal_then(&[3]);
    b.compact(2, true);
    b.on.seal_then(&[0]);
    b.compact(1, false);

    let Builder { rig, on } = b;
    let (fs, id) = (rig.fs.clone(), rig.w.store_id);
    let wall = rig.config.env.clock.wall();
    rig.w.shutdown().unwrap();
    let mut twin = on.twin;
    drop((rig.w, on.w));
    LOG_ON_ENV_CLOCK.set(false);
    twin.model.advance(wall.0 - T0);
    let kept = (fs.snapshot(), twin.clone());
    release(&fs, id, wall);
    twin.release();
    Built {
        kept,
        released: (fs.snapshot(), twin),
        wall,
        power: rig.ids[0],
        note: rig.ids[1],
    }
}

/// The released store opened again: its open segment and the next each hold three batches when they seal.
fn build_sealed(built: &Built) -> (MemFs, Twin, Timestamp) {
    let (fs, twin, from) = built.copy(Base::Released);
    let clock = ManualClock::new(from);
    let config = config(&fs, &clock, RepairConfig::default());
    LOG_ON_ENV_CLOCK.set(true);
    let mut on = Growing {
        w: open_unlisted(&config).unwrap(),
        clock,
        power: built.power,
        twin,
        // Past every row of the base.
        rows: 1_000,
    };
    on.batch(&[0]);
    on.batch(&[0, 0]);
    on.seal_then(&[0]);
    on.batch(&[0, 0]);
    on.batch(&[0]);
    on.seal_then(&[0]);
    let wall = config.env.clock.wall();
    on.w.shutdown().unwrap();
    LOG_ON_ENV_CLOCK.set(false);
    let (id, mut twin) = (on.w.store_id, on.twin);
    drop(on.w);
    twin.model.advance(wall.0 - from.0);
    list(&fs, id, wall);
    let segments = segments(&appender(&fs, id));
    twin.pair_segments(&segments);
    (fs.snapshot(), twin, wall)
}

fn appender(fs: &MemFs, store_id: [u8; 16]) -> Appender {
    match Appender::open(fs, Path::new(DIR), store_id, 0).unwrap() {
        Opened::Ready(a) => *a,
        _ => panic!("the manifest is whole"),
    }
}

/// The live listed log segments still on disk, lowest first.
fn segments(a: &Appender) -> Vec<FileDescription> {
    let c = a.catalogue();
    let mut segments: Vec<FileDescription> = c
        .live()
        .map(|e| e.description.clone())
        .filter(|d| d.kind == kind::LOG_SEGMENT)
        .filter(|d| !c.released().contains_key(&d.file_ref()))
        .collect();
    segments.sort_by_key(|d| d.range);
    segments
}

/// Lists each sealed segment of the stopped store no record lists, as the chunk job does.
fn list(fs: &MemFs, store_id: [u8; 16], wall: Timestamp) {
    let mut a = appender(fs, store_id);
    let listed: Vec<u64> = segments(&a).iter().map(|d| d.file_id).collect();
    let log = Path::new(DIR).join(LOG_DIR);
    let names = fs.read_dir(&log).unwrap().into_iter();
    let mut new: Vec<SegmentName> = names
        .filter_map(|e| SegmentName::parse(&e.name))
        .filter(|n| n.sealed && !listed.contains(&n.file_id))
        .collect();
    new.sort_by_key(|n| n.file_id);
    assert_eq!(new.len(), 2);
    for n in new {
        let id = SegmentIdentity {
            store_id,
            generation: n.generation,
            file_id: n.file_id,
        };
        let file = describe_sealed(fs, &log, &id).unwrap();
        let (first, last) = file.sequences.unwrap();
        let d = FileDescription {
            kind: kind::LOG_SEGMENT,
            class: FileClass::None,
            generation: n.generation,
            file_id: n.file_id,
            range: Some(((n.generation, first), (n.generation, last))),
            hash: file.sha256,
            inputs: Vec::new(),
        };
        a.append(Body::Sealed(vec![d]), wall.0).unwrap();
    }
}

/// Releases the compacted segments of the stopped store below the highest: one residence record, then the unlinks.
fn release(fs: &MemFs, store_id: [u8; 16], wall: Timestamp) {
    let mut a = appender(fs, store_id);
    let mut segments = segments(&a);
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
