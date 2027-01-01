//! A running store whose sealed segments a test lists and compacts with the run code (`run`, `record`), for the reads
//! over chunk files and the log tail.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_files::record::Body;
use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::Fs;
use kvik_log::name::SegmentName;
use kvik_log::setaside::SetAside;
use kvik_log::store::LOG_DIR;

use crate::config::{LogConfig, StoreConfig};
use crate::durable::compact::merge::merge;
use crate::durable::compact::merge_plan::live;
use crate::durable::compact::{RunInput, candidates, final_path, record, retiring, run};
use crate::durable::reader::DurableReader;
use crate::durable::{Emitted, Writer};
use crate::env::{Env, ManualClock, MemFs};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::time::Timestamp;
use crate::types::{Ack, Intent, Reading, SeriesId, Value};

pub(crate) const SEAL: Duration = Duration::from_secs(3_600);
pub(crate) const T0: i64 = 1_767_614_400_000_000_000;

pub(crate) struct ChunkRig {
    pub(crate) fs: MemFs,
    pub(crate) clock: ManualClock,
    pub(crate) dir: PathBuf,
    pub(crate) config: StoreConfig,
    pub(crate) w: Arc<Writer>,
    pub(crate) ids: Vec<SeriesId>,
    listed: BTreeSet<(u32, u64)>,
    compacted: BTreeSet<(u32, u64)>,
    next_file: u64,
    /// The restored ends the next runs set aside past.
    pub(crate) set_aside: SetAside,
}

/// Whether the emit wrote a batch to the log; one of only duplicates writes none. `clock` moves by `step` a poll.
pub(crate) fn wait(e: Emitted, clock: &ManualClock, step: Duration) -> bool {
    acked(e, clock, step).recorded() > 0
}

/// As [`wait`], what the emit answered.
pub(crate) fn acked(e: Emitted, clock: &ManualClock, step: Duration) -> Ack {
    match e {
        Emitted::Ready(ack) => ack,
        Emitted::Queued(mut q) => {
            let mut cx = Context::from_waker(Waker::noop());
            loop {
                if let Poll::Ready(r) = q.poll(&mut cx) {
                    break q.finish(r).unwrap();
                }
                clock.advance(step);
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

/// Runs `f` while another thread moves `clock`. A call that blocks until its entry commits (a define, a retirement)
/// needs this: the log's timers, its batch-sync budget among them, run on the manual clock, so a commit that finds the
/// budget spent waits for a refill that a still clock never brings.
pub(crate) fn moving<T>(clock: &ManualClock, f: impl FnOnce() -> T) -> T {
    moving_once(clock, || true, f)
}

/// As [`moving`], with the clock still until `ready` holds.
fn moving_once<T>(
    clock: &ManualClock,
    ready: impl Fn() -> bool + Sync,
    f: impl FnOnce() -> T,
) -> T {
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut moves = false;
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                moves = moves || ready();
                if moves {
                    clock.advance(Duration::from_millis(1));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let out = f();
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        out
    })
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

impl ChunkRig {
    /// A store with `series` gauges and the chunk job's manifest writer.
    pub(crate) fn new(name: &str, series: usize) -> Self {
        Self::with_tree(name, series, true)
    }

    /// As [`ChunkRig::new`], with the tree job on or off: its day passes read through the writer's own reader.
    pub(crate) fn with_tree(name: &str, series: usize, tree: bool) -> Self {
        Self::with_config(name, series, |c| c.tree.enabled = tree)
    }

    /// As [`ChunkRig::new`], with `set` applied to the configuration before the open.
    pub(crate) fn with_config(
        name: &str,
        series: usize,
        set: impl FnOnce(&mut StoreConfig),
    ) -> Self {
        crate::durable::LOG_ON_ENV_CLOCK.set(true);
        let fs = MemFs::new();
        let clock = ManualClock::new(Timestamp(T0));
        let dir = PathBuf::from(format!("durable-unit/chunks/{name}"));
        let mut env = Env::test(clock.clone());
        env.fs = Arc::new(fs.clone());
        let log = LogConfig {
            seal_interval: SEAL,
            ..LogConfig::default()
        };
        let mut config = StoreConfig::new(&dir, "Etc/UTC")
            .create_if_missing(true)
            .env(env)
            .log(log);
        config.chunk_job = true;
        set(&mut config);
        // The rig lists and compacts by hand; the store's own job would hold the manifest driver.
        crate::durable::manifest::listing::LISTS.set(false);
        let w = Writer::open(&config);
        crate::durable::manifest::listing::LISTS.set(true);
        let w = w.unwrap();
        let ids = moving(&clock, || {
            (0..series)
                .map(|k| {
                    let spec = SeriesSpec::new(
                        format!("a/b/g{k}"),
                        Kind::Gauge {
                            value: ValueType::F64,
                        },
                        "W",
                    );
                    w.define(&spec).unwrap()
                })
                .collect::<Vec<SeriesId>>()
        });
        ChunkRig {
            fs,
            clock,
            dir,
            config,
            w,
            ids,
            listed: BTreeSet::new(),
            compacted: BTreeSet::new(),
            next_file: 1 << 40,
            set_aside: SetAside::new(vec![]),
        }
    }

    /// One batch of readings, each `(series index, t offset from T0, value)`.
    pub(crate) fn emit(&self, rows: &[(usize, i64, f64)]) {
        self.emit_written(rows);
    }

    fn emit_written(&self, rows: &[(usize, i64, f64)]) -> bool {
        let rs: Vec<Reading> = rows
            .iter()
            .map(|&(k, t, v)| Reading::new(self.ids[k], Timestamp(T0 + t), Value::F64(v)))
            .collect();
        wait(
            self.w.emit(&rs, Intent::Normal, true).unwrap(),
            &self.clock,
            Duration::from_millis(1),
        )
    }

    /// Defines one more series while the clock moves, as [`ChunkRig::with_tree`] does; returns its index.
    pub(crate) fn define(&mut self, spec: &SeriesSpec) -> usize {
        let id = self.moving(|| self.w.define(spec).unwrap());
        self.ids.push(id);
        self.ids.len() - 1
    }

    /// Runs `f`, a call that blocks until its entry commits, while the clock moves (see [`moving`]).
    pub(crate) fn moving<T>(&self, f: impl FnOnce() -> T) -> T {
        moving(&self.clock, f)
    }

    /// The times the log has held a queued call for a spent batch-sync budget.
    pub(crate) fn sync_holds(&self) -> u64 {
        self.w.log().as_ref().unwrap().stats().sync_holds
    }

    /// Runs `f`, a call that blocks until its entry commits, with the clock still until the log holds the entry for a
    /// spent batch-sync budget. If the budget is not spent, `f` returns with no hold counted.
    pub(crate) fn moving_once_held<T>(&self, f: impl FnOnce() -> T) -> T {
        let before = self.sync_holds();
        moving_once(&self.clock, || self.sync_holds() > before, f)
    }

    /// Opens the store again on the same files and configuration, after a shutdown.
    pub(crate) fn reopen(&mut self) {
        crate::durable::manifest::listing::LISTS.set(false);
        let w = Writer::open(&self.config);
        crate::durable::manifest::listing::LISTS.set(true);
        self.w = w.unwrap();
    }

    /// One batch of whole readings under `intent`; whether any was recorded.
    pub(crate) fn emit_readings(&self, rs: &[Reading], intent: Intent) -> bool {
        wait(
            self.w.emit(rs, intent, true).unwrap(),
            &self.clock,
            Duration::from_millis(1),
        )
    }

    /// One batch while the clock stands still: returns only if the batch-sync budget holds a sync for it.
    pub(crate) fn emit_still(&self, rs: &[Reading]) -> bool {
        let e = self.w.emit(rs, Intent::Normal, true).unwrap();
        wait(e, &self.clock, Duration::ZERO)
    }

    fn sealed_count(&self) -> u64 {
        self.w.log().as_ref().unwrap().stats().sealed_segments
    }

    /// Seals the open segment: the next batch, `rows`, goes to a new one. A batch that writes nothing seals nothing
    /// (Q-7401); the open segment then seals at the next batch written.
    pub(crate) fn seal_then(&self, rows: &[(usize, i64, f64)]) {
        let before = self.sealed_count();
        self.clock.advance(SEAL + Duration::from_secs(1));
        if !self.emit_written(rows) {
            return;
        }
        until("a segment sealed", || {
            self.clock.advance(Duration::from_millis(100));
            self.sealed_count() > before
        });
    }

    /// Writes one batch, `rows`, to the segment in use and seals that one.
    pub(crate) fn emit_and_seal(&self, rows: &[(usize, i64, f64)]) {
        let before = self.sealed_count();
        self.emit(rows);
        self.clock.advance(SEAL + Duration::from_secs(1));
        until("the segment in use sealed", || {
            self.clock.advance(Duration::from_millis(100));
            // The writer looks at a manual clock only when it is woken.
            self.w.log().as_ref().unwrap().sync_mark().unwrap();
            self.sealed_count() > before
        });
    }

    fn sealed(&self) -> Vec<SegmentName> {
        let mut s: Vec<SegmentName> = self
            .fs
            .read_dir(&self.dir.join(LOG_DIR))
            .unwrap()
            .into_iter()
            .filter_map(|e| SegmentName::parse(&e.name).filter(|n| n.sealed))
            .collect();
        s.sort_by_key(|n| (n.generation, n.file_id));
        s
    }

    fn synced(&self) -> (u32, u64) {
        let m = self.w.log().as_ref().unwrap().stats().mark_synced;
        (m.generation, m.sequence)
    }

    /// Lists every sealed segment not yet listed and compacts every listed one not yet compacted, in one run;
    /// returns the outputs published.
    pub(crate) fn compact(&mut self) -> usize {
        let store_id = self.w.store_id;
        let slot = self
            .w
            .manifest
            .as_ref()
            .and_then(|m| m.slot.clone())
            .expect("an appender");
        let mut d = slot.wait().unwrap();
        for s in self.sealed() {
            if !self.listed.insert((s.generation, s.file_id)) {
                continue;
            }
            let file = kvik_log::writer::describe_sealed(
                &*self.config.env.fs,
                &self.dir.join(LOG_DIR),
                &SegmentIdentity {
                    store_id,
                    generation: s.generation,
                    file_id: s.file_id,
                },
            )
            .unwrap();
            let (first, last) = file.sequences.unwrap();
            until("the mark past the sealed segment", || {
                self.clock.advance(Duration::from_millis(100));
                self.synced() >= (s.generation, last)
            });
            let desc = FileDescription {
                kind: kind::LOG_SEGMENT,
                class: FileClass::None,
                generation: s.generation,
                file_id: s.file_id,
                range: Some(((s.generation, first), (s.generation, last))),
                hash: file.sha256,
                inputs: Vec::new(),
            };
            d.append(Body::Sealed(vec![desc]), 10).unwrap();
        }
        let set_aside = self.set_aside.clone();
        let weeks = BTreeSet::new();
        let segs: Vec<_> = candidates(&*self.config.env.fs, &self.dir, &store_id)
            .unwrap()
            .into_iter()
            .filter(|c| !self.compacted.contains(&(c.generation, c.file_id)))
            .filter(|c| self.listed.contains(&(c.generation, c.file_id)))
            .collect();
        if segs.is_empty() {
            return 0;
        }
        let generation = segs[0].generation;
        let input = RunInput {
            fs: &*self.config.env.fs,
            dir: &self.dir,
            store_id,
            generation,
            first_file_id: self.next_file,
            run_id: None,
            created_at: 11,
            set_aside: &set_aside,
            weeks_merged: &weeks,
            registry: &|_| None,
        };
        let outputs = run(&input, &segs).unwrap();
        for o in &outputs {
            self.fs
                .rename(
                    &o.path,
                    &final_path(&self.dir, o.id.generation, o.id.file_id),
                )
                .unwrap();
        }
        self.fs.sync_dir(&self.dir.join("data")).unwrap();
        d.append(record(&outputs), 12).unwrap();
        self.next_file += 1 << 20;
        self.compacted
            .extend(segs.iter().map(|c| (c.generation, c.file_id)));
        outputs.len()
    }

    /// Merges every partition holding two or more live files into one at `level`, each in its own record; returns the
    /// merges made.
    pub(crate) fn merge(&mut self, level: kvik_chunk::file::Level) -> usize {
        self.merge_into(level, None)
    }

    /// As [`Self::merge`], over blocks of `len` from the epoch (each file whose period lies inside one) when given.
    pub(crate) fn merge_into(&mut self, level: kvik_chunk::file::Level, len: Option<i64>) -> usize {
        let store_id = self.w.store_id;
        let slot = self
            .w
            .manifest
            .as_ref()
            .and_then(|m| m.slot.clone())
            .expect("an appender");
        let mut d = slot.wait().unwrap();
        let mut parts: BTreeMap<(i64, i64), Vec<FileDescription>> = BTreeMap::new();
        for f in live(d.appender().catalogue(), None, &[]) {
            let key = match len {
                Some(len) if f.period.1 <= len => (f.period.0.div_euclid(len) * len, len),
                _ => f.period,
            };
            parts.entry(key).or_default().push(f.description);
        }
        let (set_aside, weeks) = (self.set_aside.clone(), BTreeSet::new());
        let mut n = 0;
        for (period, mut files) in parts.into_iter().filter(|p| p.1.len() > 1) {
            files.sort_by_key(|f| (f.generation, f.file_id));
            let inputs: Vec<_> = files
                .iter()
                .map(|f| crate::durable::compact::merge::MergeInput {
                    generation: f.generation,
                    file_id: f.file_id,
                })
                .collect();
            let input = RunInput {
                fs: &*self.config.env.fs,
                dir: &self.dir,
                store_id,
                generation: files[0].generation,
                first_file_id: self.next_file,
                run_id: None,
                created_at: 11,
                set_aside: &set_aside,
                weeks_merged: &weeks,
                registry: &|_| None,
            };
            let outputs = merge(&input, &inputs, level, period).unwrap();
            for o in &outputs {
                self.fs
                    .rename(
                        &o.path,
                        &final_path(&self.dir, o.id.generation, o.id.file_id),
                    )
                    .unwrap();
            }
            self.fs.sync_dir(&self.dir.join("data")).unwrap();
            d.append(retiring(&outputs, &files), 12).unwrap();
            self.next_file += 1 << 20;
            n += 1;
        }
        n
    }

    /// The published compacted files, by generation and `file_id`, with their paths.
    pub(crate) fn files(&self) -> BTreeMap<(u32, u64), PathBuf> {
        let data = self.dir.join("data");
        self.fs
            .paths()
            .into_iter()
            .filter(|p| p.starts_with(&data) && p.extension().is_some_and(|e| e == "kvc"))
            .filter_map(|p| {
                let stem = p.file_stem()?.to_str()?.to_owned();
                let (g, id) = stem.split_once('-')?;
                Some((
                    (
                        u32::from_str_radix(g, 16).ok()?,
                        u64::from_str_radix(id, 16).ok()?,
                    ),
                    p,
                ))
            })
            .collect()
    }

    /// A reader in another process's place.
    pub(crate) fn reader(&self) -> DurableReader {
        let hour = Duration::from_secs(3_600);
        DurableReader::open(&self.dir, &self.config.env, hour, hour).unwrap()
    }

    /// A reader that reads the manifest afresh and shares the writer's damage marks.
    pub(crate) fn shared_latch_reader(&self) -> DurableReader {
        let hour = Duration::from_secs(3_600);
        DurableReader::open_with(
            &self.dir,
            &self.config.env,
            (hour, hour),
            self.w.clocks.clone(),
            self.w.latch.clone(),
            None,
        )
        .unwrap()
    }

    pub(crate) fn path(&self) -> &Path {
        &self.dir
    }
}
