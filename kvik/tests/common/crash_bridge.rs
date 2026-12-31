//! Both backends in step through crashes: the durable store crashes and the model backend is told what the crash
//! lost, as `log/tests/model_histories.rs` (`World::stop`) tells the log's model, so that what each delivers after
//! the restart can be compared.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use kvik::env::{Env, ManualClock};
use kvik::{
    Backend, Consumer, LogConfig, MarkSync, ModelFault, Position, Reading, SeriesId, Store,
    StoreConfig, Value, View,
};
use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::{FaultOp, MemOp};
use kvik_log::name::SegmentName;
use kvik_log::writer::describe_sealed;

use super::release::{RELEASE_LIMIT, await_release, sealed_names};
use super::settle::settle_retrying;
use super::world::{RELEASE_AFTER, World};
use super::{at, block_on, start};

const DAY: Duration = Duration::from_secs(86_400);

/// A durable store on an in-memory file system and a model store, fed the same calls.
pub struct Pair {
    pub w: World,
    m_config: StoreConfig,
    m_clock: ManualClock,
    pub d: Option<Store>,
    pub m: Option<Store>,
    /// The last position of every segment sealed so far, by file id.
    sealed: BTreeMap<u64, Position>,
}

/// What a release freed on both backends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Released {
    pub segments: usize,
    pub facts: usize,
}

/// What a crash did, as the bridge read it from the durable store after its restart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Told {
    /// The emit the crash interrupted reached the log and was replayed into the model.
    pub emit_kept: bool,
    /// Batches the model was told the power loss took.
    pub lost: usize,
    /// The model was given a power loss: the durable store reset its log.
    pub reset: bool,
}

impl Pair {
    pub fn new(name: &str) -> Pair {
        Pair::with_records(name, None, LogConfig::default().seal_interval)
    }

    /// A pair whose durable side holds `records` for delivery (`World::delivery_records`) and seals after `seal`.
    pub fn with_records(name: &str, records: Option<usize>, seal: Duration) -> Pair {
        // Q-10551: the mark is synced only where it must be on both sides, so a power loss can take batches.
        let mut w = World::quiet(&format!("bridge-{name}"));
        w.mark_sync = MarkSync::Interval(DAY);
        w.delivery_records = records;
        w.seal_interval = seal;
        let m_clock = ManualClock::new(start());
        let mut env = Env::test(m_clock.clone());
        env.background_timers = false;
        let mut log = LogConfig::default();
        log.mark_sync = MarkSync::Interval(DAY);
        // The model seals only at a release, as the durable store does in here: a release then frees the same facts.
        log.seal_interval = 365 * DAY;
        let m_config = StoreConfig::new(format!("kvik-test/bridge/{name}"), "Europe/London")
            .create_if_missing(true)
            .backend(Backend::Model)
            .env(env)
            .log(log);
        drop(block_on(Store::open(m_config.clone())).unwrap());
        assert!(kvik::model_fault(&m_config.dir, ModelFault::TimedMark));
        assert!(kvik::model_fault(&m_config.dir, ModelFault::LongSegments));
        let m = block_on(Store::open(m_config.clone())).unwrap();
        let d = w.open();
        Pair {
            w,
            m_config,
            m_clock,
            d: Some(d),
            m: Some(m),
            sealed: BTreeMap::new(),
        }
    }

    pub fn d(&self) -> &Store {
        self.d.as_ref().unwrap()
    }

    pub fn m(&self) -> &Store {
        self.m.as_ref().unwrap()
    }

    pub fn advance(&self, by: Duration) {
        self.w.clock.advance(by);
        self.m_clock.advance(by);
    }

    pub fn reading(&self, id: SeriesId, v: f64) -> Reading {
        Reading::new(id, self.w.clock.wall(), Value::F64(v))
    }

    /// The durable store stops `ops` file operations on its log and cursors into an emit of `reading`, the power going too with `power`
    /// (every file back to what was synced). The model is given the emit if it reached the durable log and, with
    /// `power`, a power loss taking up to `lose` batches above its synced mark; the durable log then has as many of
    /// its last batches made invalid. Both open again holding the same facts.
    pub fn crash(
        &mut self,
        consumers: Vec<Consumer>,
        ops: usize,
        reading: Reading,
        power: bool,
        lose: usize,
        ids: &[SeriesId],
    ) -> Told {
        let losses = self.d().losses().len();
        let before = positions(self.d(), ids).len();
        await_segment_ahead(&self.w);
        await_quiet(&self.w);
        let from = self.w.fs.ops().len();
        // Q-10552: the tree, the derived files and the leases are written by other threads at any time.
        let counted = ["log", "cursors"].map(|d| Path::new(&self.w.dir).join(d));
        self.w.fs.crash_after_in(&counted, ops);
        let _ = block_on(self.d().emit(std::slice::from_ref(&reading)));
        await_quiet(&self.w);
        let d = self.d.take().unwrap();
        self.w.stop(d, consumers, power.then_some(None));
        let (emit_kept, lost) = if power {
            // Either synced mark may be the higher (a cursor write syncs the durable one first): the model is asked
            // for no more than the durable log has above its mark, and the durable log loses what the model lost.
            let kept = batch_synced(&self.w.fs.ops()[from..]);
            if kept {
                block_on(self.m().emit(&[reading])).unwrap();
            }
            let modelled = positions(self.m(), ids).len();
            let above = batches_above_the_mark(&self.w).len();
            self.fault_model(ModelFault::PowerLossLosing(lose.min(above)));
            let lost = modelled - positions(self.m(), ids).len();
            invalidate_last_batches(&self.w, lost);
            self.d = Some(self.w.open());
            (kept, lost)
        } else {
            self.d = Some(self.w.open());
            let kept = positions(self.d(), ids).len() > before;
            if kept {
                block_on(self.m().emit(&[reading])).unwrap();
            }
            (kept, 0)
        };
        let after = positions(self.d(), ids).len();
        // A torn tail cut at recovery is a reset as a power loss's is, though no synced work was lost.
        let reset = power || self.d().losses().len() > losses;
        if reset && !power {
            let lost = positions(self.m(), ids).len().saturating_sub(after);
            self.fault_model(ModelFault::PowerLossLosing(lost));
        } else if !power {
            // The model stops too: a consumer not taken since its last start resumes to the head of this one.
            drop(self.m.take());
            self.m = Some(block_on(Store::open(self.m_config.clone())).unwrap());
        }
        assert_eq!(
            after,
            positions(self.m(), ids).len(),
            "the model was told what the crash lost"
        );
        Told {
            emit_kept,
            lost,
            reset,
        }
    }

    /// Waits until the durable log has sealed all it holds.
    pub fn sealed(&self) {
        let header = kvik_log::header::HEADER_LEN;
        self.until("a seal", |p| {
            let mut paths = p.w.fs.paths().into_iter();
            paths.all(|f| {
                f.extension().is_none_or(|e| e != "open")
                    || p.w
                        .fs
                        .read(&f)
                        .is_none_or(|b| b[header..].iter().all(|x| *x == 0))
            })
        });
    }

    /// The newest sealed segment but one, which holds only facts, is zeroed while the store runs. The model is told of
    /// the loss once the durable store has recorded it.
    pub fn lose(&self, ids: &[SeriesId]) {
        let (d, m) = (positions(self.d(), ids), positions(self.m(), ids));
        let losses = self.d().losses().len();
        let path = newest_sealed_but_one(&self.w);
        let header = kvik_log::header::HEADER_LEN;
        let len = self.w.fs.read(&path).unwrap().len();
        self.w.fs.poke(&path, header, &vec![0; len - header]);
        self.until("the loss is recorded", |p| {
            let read = |id: &SeriesId| {
                let all = at(-1_000_000)..at(1_000_000);
                let facts = p.d().reader().facts(*id, all, View::History);
                facts.is_ok_and(|mut f| f.all(|f| f.is_ok()))
            };
            let whole = ids.iter().all(read);
            whole && p.d().losses().get(losses).is_some_and(|l| l.recorded)
        });
        let l = self.d().losses().pop().unwrap();
        let (first, last) = (l.first.unwrap(), l.last.unwrap());
        let from = d.partition_point(|p| *p < first);
        let to = d.partition_point(|p| *p <= last);
        assert!(from < to, "the segment holds facts");
        assert!(kvik::model_loses(&self.m_config.dir, m[from], m[to - 1]));
    }

    fn until(&self, what: &str, f: impl Fn(&Pair) -> bool) {
        for _ in 0..4_000 {
            if f(self) {
                return;
            }
            self.advance(Duration::from_millis(200));
            std::thread::sleep(Duration::from_millis(3));
        }
        panic!("{what}");
    }

    fn fault_model(&mut self, fault: ModelFault) {
        drop(self.m.take());
        assert!(kvik::model_fault(&self.m_config.dir, fault));
        self.m = Some(block_on(Store::open(self.m_config.clone())).unwrap());
    }

    /// Both stores stop cleanly and open again.
    pub fn restart(&mut self) {
        for s in [self.d.take(), self.m.take()].into_iter().flatten() {
            block_on(s.shutdown()).unwrap();
        }
        self.d = Some(self.w.open());
        self.m = Some(block_on(Store::open(self.m_config.clone())).unwrap());
    }

    /// Both stores stop cleanly; the durable one seals what it holds, compacts it and releases every segment it may
    /// (never the highest sealed), over as many starts as that takes; the model is given a release of as many. Both
    /// open again. The chunk job and the short seal interval run only in here, so a crash countdown never meets them.
    pub fn release(&mut self, consumers: Vec<Consumer>, ids: &[SeriesId]) -> Released {
        drop(consumers);
        let before = self.freed(ids);
        self.stop_durable();
        self.w.release = true;
        let s = self.w.open();
        self.await_sealed(&s);
        settle_retrying(|| s.settle());
        self.d = Some(s);
        let (mut starts, limit) = (0, Instant::now() + RELEASE_LIMIT);
        while starts < RELEASE_STARTS && sealed_names(&self.w.fs, &self.w.dir).len() > 1 {
            self.stop_durable();
            self.d = Some(self.w.open());
            self.advance(RELEASE_AFTER.max(GRACE) + Duration::from_secs(1));
            // A check made before the clock moved is held by the grace hour: that start does not count.
            let early =
                await_release(&self.w.fs, &self.w.dir, self.d()).as_deref() == Some("Grace");
            assert!(!early || Instant::now() < limit, "every check came early");
            starts += usize::from(!early);
        }
        self.stop_durable();
        self.w.release = false;
        self.d = Some(self.w.open());
        block_on(self.m.take().unwrap().shutdown()).unwrap();
        self.fault_model(ModelFault::Release(self.released_segments()));
        let after = self.freed(ids);
        Released {
            segments: after.segments - before.segments,
            facts: after.facts - before.facts,
        }
    }

    /// Segments released since the stores were made.
    pub fn released_segments(&self) -> usize {
        self.sealed.len() - sealed_names(&self.w.fs, &self.w.dir).len()
    }

    fn stop_durable(&mut self) {
        block_on(self.d.take().unwrap().shutdown()).unwrap();
    }

    /// What both stores have released since they were made.
    fn freed(&self, ids: &[SeriesId]) -> Released {
        let kept = sealed_names(&self.w.fs, &self.w.dir);
        let gone: Vec<Position> = self
            .sealed
            .iter()
            .filter(|(id, _)| !kept.iter().any(|n| n.file_id == **id))
            .map(|(_, last)| *last)
            .collect();
        let facts = |s: &Store, last: Option<Position>| {
            last.map_or(0, |l| positions(s, ids).partition_point(|p| *p <= l))
        };
        let durable = Released {
            segments: gone.len(),
            facts: facts(self.d(), gone.into_iter().max()),
        };
        let told = kvik::model_released(&self.m_config.dir);
        let model = Released {
            segments: told.map_or(0, |t| t.1),
            facts: facts(self.m(), told.map(|t| t.0)),
        };
        assert_eq!(
            durable, model,
            "the model was told what the release freed, in segments sealed at the same places"
        );
        durable
    }

    /// Waits until every position is in a sealed segment, and notes the segments.
    fn await_sealed(&mut self, s: &Store) {
        let head = s.stats().log.durable;
        let store_id = s.reader().store_id();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            for n in sealed_names(&self.w.fs, &self.w.dir) {
                self.sealed
                    .entry(n.file_id)
                    .or_insert_with(|| last_position(&self.w, store_id, &n));
            }
            if self.sealed.values().max().is_some_and(|p| *p >= head) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the segment in use is never sealed"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// The chunk job's grace hour after a start.
const GRACE: Duration = Duration::from_secs(3_600);

/// A segment's release record and its unlink take a start each, as the store's own readers lease the epoch they
/// opened at; the rest are for a hold that begins at a file published in the start. A segment held by a lost range
/// stays after them all.
const RELEASE_STARTS: usize = 12;

fn last_position(w: &World, store_id: [u8; 16], n: &SegmentName) -> Position {
    let id = SegmentIdentity {
        store_id,
        generation: n.generation,
        file_id: n.file_id,
    };
    let file = describe_sealed(&*w.fs, &Path::new(&w.dir).join("log"), &id).unwrap();
    Position {
        generation: n.generation,
        sequence: file.sequences.unwrap().1,
    }
}

fn newest_sealed_but_one(w: &World) -> std::path::PathBuf {
    let sealed = |p: &std::path::PathBuf| p.extension().is_some_and(|e| e == "kvl");
    let mut all: Vec<_> = w.fs.paths().into_iter().filter(sealed).collect();
    all.sort();
    all.swap_remove(all.len() - 2)
}

/// Q-10552: the log's maintenance thread creates the segment ahead of use (a zero fill, its sync, a directory sync)
/// while the store runs; a countdown set before the creation ends would count its operations or not by timing.
pub fn await_segment_ahead(w: &World) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ops = w.fs.ops();
        let newest = ops
            .iter()
            .filter(|o| o.path.extension().is_some_and(|e| e == "open"))
            .max_by(|a, b| a.path.file_name().cmp(&b.path.file_name()))
            .map(|o| o.path.clone());
        let created = newest.is_some_and(|p| {
            let last = ops.iter().rposition(|o| o.path == p).unwrap();
            ops[last].op == FaultOp::Sync
                && ops[last..]
                    .iter()
                    .any(|o| o.op == FaultOp::SyncDir && p.parent() == Some(o.path.as_path()))
        });
        if created {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the segment ahead is never created"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Q-10552: other threads write after an open (the log directory's root and status files) and after a commit (the
/// `kvik-deliver` thread's cursor writes); a countdown set, or a stop made, while they run would count their operations
/// or not by timing. Waits until no operation has run for a while, or the countdown has run out.
fn await_quiet(w: &World) {
    let mut seen = w.fs.ops().len();
    while !w.fs.crashed() {
        std::thread::sleep(Duration::from_millis(20));
        let now = w.fs.ops().len();
        if now == seen {
            return;
        }
        seen = now;
    }
}

/// Whether the batch write among a crash's file operations was written and synced, so that it outlives a power loss.
fn batch_synced(ops: &[MemOp]) -> bool {
    let Some(i) = ops.iter().position(is_batch_write) else {
        return false;
    };
    ops[i].ok
        && ops[i + 1..]
            .iter()
            .any(|o| o.ok && o.op == FaultOp::Sync && o.path == ops[i].path)
}

fn is_batch_write(o: &MemOp) -> bool {
    o.op == FaultOp::Write && o.path.extension().is_some_and(|e| e == "open") && o.len < FILL_CHUNK
}

/// The batch writes since the mark was last synced that were synced themselves: what a power loss leaves above the
/// synced mark.
fn batches_above_the_mark(w: &World) -> Vec<MemOp> {
    let ops = w.fs.ops();
    let is_mark = |o: &MemOp| o.path.file_name().is_some_and(|f| f == "MARK");
    let from = ops
        .iter()
        .rposition(|o| is_mark(o) && o.op == FaultOp::Sync)
        .map_or(0, |i| i + 1);
    let synced = |i: usize| {
        ops[i + 1..]
            .iter()
            .any(|o| o.ok && o.op == FaultOp::Sync && o.path == ops[i].path)
    };
    (from..ops.len())
        .filter(|&i| ops[i].ok && is_batch_write(&ops[i]) && synced(i))
        .map(|i| ops[i].clone())
        .collect()
}

/// Q-10551: zeroes the log from the first of the last `n` batches above the synced mark, so that recovery finds them
/// invalid, as `ModelFault::PowerLossLosing` has the model find them.
fn invalidate_last_batches(w: &World, n: usize) {
    let batches = batches_above_the_mark(w);
    let Some(first) = batches
        .len()
        .checked_sub(n)
        .filter(|_| n > 0)
        .map(|i| &batches[i])
    else {
        return;
    };
    let len = w.fs.read(&first.path).map_or(0, |b| b.len());
    let at = usize::try_from(first.offset).unwrap();
    if len > at {
        w.fs.poke(&first.path, at, &vec![0u8; len - at]);
    }
}

/// The log's zero fill of a new segment writes in chunks of this size; the batch writes of this bridge, one reading
/// each, are smaller.
const FILL_CHUNK: u64 = 64 << 10;

/// Every fact position of the series, in order: positions differ between the backends, their order does not.
pub fn positions(s: &Store, ids: &[SeriesId]) -> Vec<Position> {
    let r = s.reader();
    let mut out: Vec<Position> = ids
        .iter()
        .flat_map(|id| {
            r.facts(*id, at(-1_000_000)..at(1_000_000), View::History)
                .unwrap()
                .map(|f| f.unwrap().position)
                .collect::<Vec<_>>()
        })
        .collect();
    out.sort();
    out
}
