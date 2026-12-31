//! The writer's read of the kept log at a start (roadmap 11.0): the registry, the newest commit times and the recovery
//! entries in an [`Index`] that keeps no facts, the decision state of [`Decider`], and the counters rebuilt from the
//! log, taken in parts so that memory holds one part of the log at a time and, once read, what the recent window
//! and the revised-key index need.
//!
//! A part that voids what was taken before (a recovery entry voiding intact batches above its `after`) cannot be
//! undone from that state: the log is then read again whole into an index of every fact, as before roadmap 11.0.
//!
//! Every event goes through the loss watch's [`Finder`] first, so each region the start passes over is a loss in
//! every run, as a reader process reports it (Q-947), and the reader that read the log becomes the watch.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use kvik_log::content::Item;
use kvik_log::manifest::LostRange;
use kvik_log::reader::{LogReader, ReadEvent, ReaderError};

use super::LogClock;
use super::by_id::ById;
use super::history::span_of;
use super::index::Index;
use super::ingest::Decider;
use super::keys::{LocalFacts, LogFacts};
use super::loss::{Finder, Latch, Regions, Watch, recorded_holds};
use super::pass_missing::{chunks_now, pass_missing};
use super::reader::{Aside, log_config};
use super::seed::Seed;
use crate::env::Env;
use crate::health::SeriesStats;
use crate::types::Position;

/// Items a start takes from the log at a time.
pub(crate) const PART: usize = 1 << 16;

/// What a start reads from the kept log.
pub(crate) struct Kept {
    pub(crate) index: Index,
    pub(crate) decider: Decider,
    pub(crate) counters: BTreeMap<u32, SeriesStats>,
    pub(crate) local: Box<dyn LocalFacts>,
    /// The log was read again whole into memory (module documentation).
    pub(crate) read_whole: bool,
    /// Damaged regions passed over (Q-755), and the manifest's lost ranges as read.
    pub(crate) passed: Regions,
    pub(crate) recorded: Vec<LostRange>,
    /// The reader that read the log, at its head.
    pub(crate) watch: Watch,
}

/// What [`read_origin`] read and what it passed over.
pub(crate) struct Origin {
    pub(crate) kept: Kept,
    /// Sealed segments passed over, lowest first.
    pub(crate) past: Vec<(u32, u64)>,
    /// The last position passed over, when any segment was.
    pub(crate) through: Option<kvik_log::writer::Position>,
}

/// A log reader of this process, its lease renewed at least every 30 minutes.
pub(crate) fn log_reader(dir: &Path, env: &Env) -> Result<LogReader, ReaderError> {
    let clock = Arc::new(LogClock::new(env.clock.clone()));
    let mut cfg = log_config(dir, env, clock, &Aside::of_writer(env));
    cfg.lease_refresh = Duration::from_secs(30 * 60);
    LogReader::open(cfg)
}

fn count(counters: &mut ById<SeriesStats>, row: &kvik_log::facts::FactRow) {
    let st = counters.get_or_insert_with(row.series_id, SeriesStats::default);
    st.recorded += 1;
    st.late += u64::from(row.flags.late);
    st.future += u64::from(row.flags.future);
}

/// Orphaned facts belong to no series (spec §2.1): only series the registry holds are counted.
fn defined(counters: ById<SeriesStats>, index: &Index) -> BTreeMap<u32, SeriesStats> {
    counters
        .into_iter()
        .filter(|(id, _)| index.registry().get(*id).is_some())
        .collect()
}

/// [`log_reader`] started past sealed segment `past` and every one before it, as the start's own read was (Q-11700).
pub(crate) fn log_reader_past(
    dir: &Path,
    env: &Env,
    past: Option<(u32, u64)>,
) -> Result<LogReader, ReaderError> {
    let mut reader = log_reader(dir, env)?;
    if let Some((generation, file_id)) = past
        && reader.start_past(generation, file_id)?.is_none()
    {
        return Err(ReaderError::SegmentMissing {
            file_id: file_id.saturating_add(1),
        });
    }
    Ok(reader)
}

/// [`read_kept`] from the origin, where a sealed segment that cannot be opened or read is passed over with every
/// segment before it, as a torn prefix (Q-7525, Q-7645); also returns the segments passed over, lowest first, and
/// the last position passed over.
pub(crate) fn read_origin(
    first: LogReader,
    dir: &Path,
    env: &Env,
    budget: usize,
    latch: &Arc<Latch>,
) -> Result<Origin, ReaderError> {
    let mut past: Vec<(u32, u64)> = Vec::new();
    let mut through = None;
    let mut failing: Option<((u32, u64), u32)> = None;
    let mut first = Some(first);
    loop {
        let mut reader = match first.take() {
            Some(r) => r,
            None => log_reader(dir, env)?,
        };
        if let Some(&(generation, file_id)) = past.last() {
            let chunks = chunks_now(dir, env, &reader);
            let Some(p) = pass_missing(&mut reader, file_id, &chunks, latch, None)? else {
                return Err(ReaderError::SegmentMissing {
                    file_id: file_id.saturating_add(1),
                });
            };
            past.extend((file_id + 1..=p.run.file_id).map(|f| (generation, f)));
            through = Some(p.run.last);
        }
        let generation = reader.state().generation;
        let last = past.last().copied();
        match read_kept(
            reader,
            || log_reader_past(dir, env, last),
            PART,
            budget,
            latch,
        ) {
            Ok(kept) => {
                return Ok(Origin {
                    kept,
                    past,
                    through,
                });
            }
            Err(e) => match unreadable_sealed(dir, generation, &e) {
                // Q-7771: retried as the mark read is before it is passed over (spec §8 Corrupt block).
                Some(s)
                    if failing
                        .is_some_and(|(f, n)| f == s && n >= kvik_log::reader::MARK_RETRIES) =>
                {
                    if past.last().is_none_or(|p| *p < s) {
                        past.push(s);
                        failing = None;
                    } else {
                        return Err(e);
                    }
                }
                Some(s) => {
                    let n = failing.filter(|(f, _)| *f == s).map_or(0, |(_, n)| n);
                    failing = Some((s, n + 1));
                }
                None => return Err(e),
            },
        }
    }
}

/// The sealed segment an I/O failure of the log reader names, or the missing one of the mark's `generation` (a
/// segment the start cannot open, spec §3 Recovery; Q-11660).
fn unreadable_sealed(dir: &Path, generation: u32, e: &ReaderError) -> Option<(u32, u64)> {
    let path = match e {
        ReaderError::Io { path, .. } => path,
        ReaderError::SegmentMissing { file_id } => return Some((generation, *file_id)),
        _ => return None,
    };
    if path.parent()? != dir.join(kvik_log::store::LOG_DIR) {
        return None;
    }
    let n = kvik_log::name::SegmentName::parse(path.file_name()?.to_str()?)?;
    n.sealed.then_some((n.generation, n.file_id))
}

/// Reads the kept log with `reader` in parts of `part` items (see the module documentation), into a decision state
/// of at most `budget` bytes, noting the losses it passes over in `latch`; `open` gives a fresh reader, for the slow
/// path and for a read again.
pub(crate) fn read_kept(
    mut reader: LogReader,
    open: impl Fn() -> Result<LogReader, ReaderError>,
    part: usize,
    budget: usize,
    latch: &Arc<Latch>,
) -> Result<Kept, ReaderError> {
    let mut index = Index::without_facts();
    let mut decider = Decider::with_budget(budget);
    let mut counters = ById::default();
    let mut lost = Regions::default();
    let mut finder = Finder::default();
    loop {
        let (u, more) = reader.refresh_some(part)?;
        let found = finder.apply(&u.events, u.state.durable);
        latch.narrow(&finder.take_ended());
        latch.note_holes(&u.events);
        if !found.is_empty() {
            latch.note(&found);
        }
        latch.read_events(reader.lost_ranges(), &u.events);
        for e in u.events {
            match e {
                ReadEvent::Batch(b) => {
                    index.batch(&b);
                    for item in &b.content.items {
                        if let Item::Fact(row) = item {
                            count(&mut counters, row);
                            decider.note_kept(row, || span_of(index.registry(), row.series_id));
                        }
                    }
                }
                ReadEvent::Void { .. } => {
                    let _ = reader.close();
                    return read_whole(open()?, open, budget, latch);
                }
                ReadEvent::Hole { .. } => {}
                ReadEvent::Corruption {
                    file_id, region, ..
                } => {
                    lost.insert(file_id, region.start, region.end);
                }
            }
        }
        if !more {
            break;
        }
    }
    decider.registry = index.registry().clone();
    let recorded = reader.lost_ranges().to_vec();
    reader.release_bytes();
    latch.started();
    Ok(Kept {
        counters: defined(counters, &index),
        index,
        decider,
        local: Box::new(LogFacts::new(open()?, lost.clone(), latch.clone())),
        read_whole: false,
        passed: lost,
        recorded,
        watch: Watch::from_start(reader, finder),
    })
}

/// The log read whole into an index of every fact.
pub(crate) fn read_whole(
    mut reader: LogReader,
    open: impl Fn() -> Result<LogReader, ReaderError>,
    budget: usize,
    latch: &Arc<Latch>,
) -> Result<Kept, ReaderError> {
    let update = reader.refresh()?;
    let events = update.events;
    let mut finder = Finder::default();
    let found = finder.apply(&events, update.state.durable);
    latch.narrow(&finder.take_ended());
    latch.note_holes(&events);
    if !found.is_empty() {
        latch.note(&found);
    }
    latch.read_events(reader.lost_ranges(), &events);
    let mut index = Index::default();
    index.apply(&events, update.state.durable);
    let mut lost = Regions::default();
    for e in &events {
        if let ReadEvent::Corruption {
            file_id, region, ..
        } = e
        {
            lost.insert(*file_id, region.start, region.end);
        }
    }
    drop(events);
    let mut counters = ById::default();
    for id in index.fact_series() {
        for f in index.series_facts(id) {
            count(&mut counters, &f.row);
        }
    }
    let decider = Decider::from_index(&index, budget);
    let recorded = reader.lost_ranges().to_vec();
    reader.release_bytes();
    latch.started();
    Ok(Kept {
        counters: defined(counters, &index),
        index,
        decider,
        local: Box::new(LogFacts::new(open()?, lost.clone(), latch.clone())),
        read_whole: true,
        passed: lost,
        recorded,
        watch: Watch::from_start(reader, finder),
    })
}

/// Why a seeded start gives way to a start from the whole log (`spec.md` §3 Order of a start).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GiveWay {
    /// The log does not show the seed's batch first, or the reader cannot start there.
    Seed,
    /// A void: a recovery entry voided batches the pass took, or what the seed describes.
    Void,
    /// A region at or below the seed, which the files describe as intact.
    Below,
    /// A read failed; the start from the whole log reports it.
    Read,
}

/// The writer's part of a seeded start: the state at the seed from the files, fed the log above it one part at a time
/// (`spec.md` §3 Order of a start).
pub(crate) struct Tail {
    index: Index,
    decider: Decider,
    counters: ById<SeriesStats>,
    lost: Regions,
    finder: Finder,
    recorded: Vec<LostRange>,
    through: kvik_log::writer::Position,
}

/// Q-10571: removes the regions a pass met before the seed's batch that a lost range of `recorded` holds whole. The
/// seed's directory counts them (A.18) and the deliverer has them from the manifest (Q-1116); any other region there
/// is left for [`Tail::at_seed`] to give way on.
pub(crate) fn pass_recorded(events: &mut Vec<ReadEvent>, recorded: &[LostRange]) {
    let n = events
        .iter()
        .take_while(|e| {
            matches!(e, ReadEvent::Corruption { file_id, region, .. }
                if recorded_holds(recorded, *file_id, region.start, region.end))
        })
        .count();
    events.drain(..n);
}

impl Tail {
    /// The state at `seed`, with decision windows of at most `budget` bytes.
    pub(crate) fn new(seed: &Seed, budget: usize) -> Tail {
        let index = Index::seeded(seed.through, seed.entries(), &seed.series);
        let mut decider = Decider::with_budget(budget);
        let mut counters = ById::default();
        for e in &seed.series {
            let c = e.counts.unwrap_or_default();
            counters.insert(
                e.series_id,
                SeriesStats {
                    recorded: e.fact_count,
                    late: c.late,
                    future: c.future,
                    ..SeriesStats::default()
                },
            );
            if let Some(latest) = e.latest_t {
                let span = span_of(index.registry(), e.series_id);
                decider
                    .history
                    .seed(e.series_id, latest, e.lateness_reference, span);
            }
        }
        let mut finder = Finder::default();
        finder.seed_recoveries(seed.recoveries());
        Tail {
            index,
            decider,
            counters,
            lost: Regions::default(),
            finder,
            recorded: Vec::new(),
            through: seed.through,
        }
    }

    /// Counts the manifest's lost ranges as regions the pass passed over, as the whole read meets them (Q-1116), so
    /// that a key lookup below the seed skips one (Q-10571).
    pub(crate) fn seed_lost(&mut self, recorded: &[LostRange]) {
        self.recorded = recorded.to_vec();
        for l in recorded {
            self.lost
                .insert(l.file_id, l.offset, l.offset.saturating_add(l.length));
        }
    }

    /// Takes the first event of the pass, which must be the batch ending at the seed, for its commit time alone.
    pub(crate) fn at_seed(&mut self, first: &ReadEvent) -> Result<(), GiveWay> {
        match first {
            ReadEvent::Batch(b) if b.last == self.through => {
                let _ = self.finder.apply(std::slice::from_ref(first), self.through);
                Ok(())
            }
            _ => Err(GiveWay::Seed),
        }
    }

    /// Takes a part of the log above the seed, noting the losses it finds in `latch`.
    pub(crate) fn take(
        &mut self,
        events: &[ReadEvent],
        durable: kvik_log::writer::Position,
        latch: &Latch,
    ) -> Result<(), GiveWay> {
        if events.iter().any(|e| matches!(e, ReadEvent::Void { .. })) {
            return Err(GiveWay::Void);
        }
        let found = self.finder.apply(events, durable);
        latch.narrow(&self.finder.take_ended());
        latch.note_holes(events);
        let through = Position::new(self.through.generation, self.through.sequence);
        // Every find names `first`; a region that lost no position (`last < first`) gives no find, so it is not below.
        if found
            .iter()
            .any(|f| f.report.first.is_some_and(|p| p <= through))
        {
            return Err(GiveWay::Below);
        }
        if !found.is_empty() {
            latch.note(&found);
        }
        latch.read_events(&self.recorded, events);
        for e in events {
            match e {
                ReadEvent::Batch(b) => {
                    self.index.batch(b);
                    for item in &b.content.items {
                        if let Item::Fact(row) = item {
                            count(&mut self.counters, row);
                            let index = &self.index;
                            self.decider
                                .note_kept(row, || span_of(index.registry(), row.series_id));
                        }
                    }
                }
                ReadEvent::Hole { .. } => {}
                ReadEvent::Corruption {
                    file_id, region, ..
                } => {
                    self.lost.insert(*file_id, region.start, region.end);
                }
                ReadEvent::Void { .. } => {}
            }
        }
        Ok(())
    }

    /// The start's state once the pass reached the mark with `reader`, which becomes the loss watch.
    pub(crate) fn finish(
        self,
        mut reader: LogReader,
        open: impl Fn() -> Result<LogReader, ReaderError>,
        latch: &Arc<Latch>,
    ) -> Result<Kept, ReaderError> {
        let Tail {
            index,
            mut decider,
            counters,
            lost,
            finder,
            ..
        } = self;
        decider.registry = index.registry().clone();
        let recorded = reader.lost_ranges().to_vec();
        reader.release_bytes();
        latch.started();
        Ok(Kept {
            counters: defined(counters, &index),
            index,
            decider,
            local: Box::new(LogFacts::new(open()?, lost.clone(), latch.clone())),
            read_whole: false,
            passed: lost,
            recorded,
            watch: Watch::from_start(reader, finder),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::task::{Context, Poll, Wake};

    use super::*;
    use crate::durable::history::WINDOW_FACTS;
    use crate::env::ManualClock;
    use crate::series::{Kind, SeriesSpec, ValueType};
    use crate::time::Timestamp;
    use crate::types::{Reading, SeriesId, Value};
    use crate::{Store, StoreConfig};

    const T0: i64 = 1_767_225_600_000_000_000;
    const S: i64 = 1_000_000_000;

    fn block_on<F: Future>(f: F) -> F::Output {
        struct Unpark(std::thread::Thread);
        impl Wake for Unpark {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let mut f = std::pin::pin!(f);
        let waker = std::task::Waker::from(Arc::new(Unpark(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
                return v;
            }
            std::thread::park();
        }
    }

    #[test]
    fn a_start_keeps_the_recent_window_and_counters_but_no_facts() {
        let env = Env::test(ManualClock::new(Timestamp(T0 + 7_200 * S)));
        let dir = Path::new("start-bounded");
        let s = block_on(Store::open(
            StoreConfig::new(dir, "Etc/UTC")
                .create_if_missing(true)
                .env(env.clone()),
        ))
        .unwrap();
        let spec = |i| {
            SeriesSpec::new(
                format!("a/s{i}/v"),
                Kind::Gauge {
                    value: ValueType::F64,
                },
                "W",
            )
        };
        for i in 0..4 {
            block_on(s.define_series(spec(i))).unwrap();
        }
        for chunk in (0..7_200).collect::<Vec<i64>>().chunks(900) {
            let readings: Vec<Reading> = chunk
                .iter()
                .flat_map(|&k| {
                    (1..=4).map(move |id| {
                        Reading::new(SeriesId(id), Timestamp(T0 + k * S), Value::F64(k as f64))
                    })
                })
                .collect();
            block_on(s.emit(&readings)).unwrap();
        }
        block_on(s.shutdown()).unwrap();
        let kept = read_kept(
            log_reader(dir, &env).unwrap(),
            || log_reader(dir, &env),
            PART,
            usize::MAX,
            &Arc::new(Latch::default()),
        )
        .unwrap();
        let held = kept.decider.history.held();
        assert!(held.window <= 4 * 901, "{held:?}");
        assert!(held.window <= 4 * WINDOW_FACTS);
        assert_eq!((held.revised_keys, held.overlay), (0, 0));
        assert_eq!(kept.index.fact_series().count(), 0);
        assert_eq!(kept.index.registry().len(), 4);
        assert!(kept.counters.values().all(|c| c.recorded == 7_200));
        assert_eq!(kept.local.kept_bytes(), 0);
    }

    #[test]
    fn the_read_again_whole_gives_what_the_read_in_parts_gives() {
        let clock = ManualClock::new(Timestamp(T0 + 7_200 * S));
        let mut env = Env::test(clock);
        let fs = Arc::new(kvik_log::fs::MemFs::new());
        env.fs = fs.clone();
        let dir = Path::new("start-whole");
        let config = |env: &Env| {
            StoreConfig::new(dir, "Etc/UTC")
                .create_if_missing(true)
                .env(env.clone())
        };
        let s = block_on(Store::open(config(&env))).unwrap();
        let spec = SeriesSpec::new(
            "a/b/v",
            Kind::Gauge {
                value: ValueType::F64,
            },
            "W",
        );
        block_on(s.define_series(spec)).unwrap();
        let readings: Vec<Reading> = (0..3_000)
            .map(|k| Reading::new(SeriesId(1), Timestamp(T0 + k * S), Value::F64(k as f64)))
            .collect();
        block_on(s.emit(&readings)).unwrap();
        // A batch to damage, and one after it.
        for (k, v) in [(3_100, 0.123_456_789), (3_200, 2.0)] {
            block_on(s.emit(&[Reading::new(
                SeriesId(1),
                Timestamp(T0 + k * S),
                Value::F64(v),
            )]))
            .unwrap();
        }
        // A power loss: the next start writes a recovery entry.
        fs.crash_after(0);
        drop(s);
        fs.power_loss();
        env.reboot();
        let s = block_on(Store::open(config(&env))).unwrap();
        let last = Reading::new(SeriesId(1), Timestamp(T0 + 4_000 * S), Value::F64(1.0));
        block_on(s.emit(&[last])).unwrap();
        block_on(s.shutdown()).unwrap();
        let mark = 0.123_456_789f64.to_bits().to_le_bytes();
        let (path, bytes) = fs
            .paths()
            .into_iter()
            .filter(|p| p.starts_with(dir.join("log")))
            .filter_map(|p| fs.read(&p).map(|b| (p, b)))
            .find(|(_, b)| b.windows(8).any(|x| x == mark))
            .unwrap();
        let i = bytes.windows(8).position(|x| x == mark).unwrap();
        fs.poke(&path, i, &[bytes[i] ^ 0xFF]);
        let open = || log_reader(dir, &env);
        let (in_parts, at_once) = (Arc::new(Latch::default()), Arc::new(Latch::default()));
        let parts = read_kept(open().unwrap(), open, 100, usize::MAX, &in_parts).unwrap();
        let whole = read_whole(open().unwrap(), open, usize::MAX, &at_once).unwrap();
        assert_eq!(in_parts.found().len(), 1);
        assert_eq!(in_parts.found(), at_once.found());
        assert!(whole.read_whole && !parts.read_whole);
        assert_eq!(parts.counters, whole.counters);
        assert_eq!(parts.decider.history.held(), whole.decider.history.held());
        assert_eq!(parts.index.registry().len(), whole.index.registry().len());
        assert_eq!((parts.local.kept_bytes(), whole.local.kept_bytes()), (0, 0));
    }
}
