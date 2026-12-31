//! A reader on the durable log (`docs/api.md` Reader processes): the log reader of `kvik-log`, which takes no lock
//! and reads up to the durable mark, the latest values, registry and losses it folds from a series directory and the
//! log above it ([`Latest`]), and the fact index of a second log reader, opened for the first call that reads facts
//! (Q-1000). Every call takes a view published by a refresh that began after the call did, and runs on it with no
//! lock under the view's cut (Q-902, Q-903, [`cut`], [`view`](super::read::view)). The refresh notes the losses it
//! finds in the process's latch and takes every range the latch took since the last one (Q-938).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::Duration;

use kvik_log::directory::series::SeriesDirectory;
use kvik_log::directory::{DerivedError, Family};
use kvik_log::lease::CutEnd;
use kvik_log::manifest::LostRange;
use kvik_log::mark::ResetStamp as LogStamp;
use kvik_log::reader::{LogReader, ReaderConfig as LogReaderConfig, ReaderError};
use kvik_log::writer::Position as LogPos;

use super::clock::Clocks;
use super::index::{Index, Stored, pos};
use super::loss::Latch;
use super::pass_missing::{Passed, chunks_now, pass_missing};
use super::read::cache::{Accountant, DEFAULT_MEMORY, Sizes};
use super::read::chunk_source::ChunkSource;
use super::read::chunks::HeldChunks;

use super::read::cut;
use super::read::flight::Flight;
use super::read::hub::{Collector, Hub};
use super::read::latest::{self, Latest};
use super::read::view::{Cuts, View};
use crate::env::{Clock, Env};
use crate::error::{OpenError, QueryError};
use crate::health::LossReport;
use crate::read::ReaderState;
use crate::time::Timestamp;
use crate::types::{PointCheck, ResetStamp, SavedPoint};

pub(crate) use errors::{copy, open_error, query_error, query_error_at};
use take::{lost_entries, record_pos, take};

/// What the refresh leading a round works on: the log reader, the latest values the next view is a clone of, and the
/// fact index with its own log reader once a call has asked for facts.
#[derive(Debug)]
struct Work {
    log: Option<LogReader>,
    /// `None` until the first round seeds it.
    latest: Option<Latest>,
    /// The stamp the series directory was judged valid under, until the first pass has read the mark again.
    seed_stamp: Option<LogStamp>,
    facts: Option<FactsReader>,
    lost_ranges: Arc<[LostRange]>,
    /// The catalogue at the last cut, for the next to extend (Q-4042, Q-13480).
    chunks: Option<HeldChunks>,
    /// The latch's closed ranges already taken.
    closed_seen: usize,
    /// Items a refresh takes at a time.
    part: usize,
    /// Parts taken.
    #[cfg(test)]
    parts: u64,
}

/// The fact index and the log reader that reads the kept log whole for it, brought to the main reader's cut at every
/// round (Q-1000).
#[derive(Debug)]
struct FactsReader {
    log: LogReader,
    index: Index,
}

impl Drop for Work {
    fn drop(&mut self) {
        // Deletes the leases; a reader that cannot is a lease left to expire.
        if let Some(r) = self.log.take() {
            let _ = r.close();
        }
        if let Some(f) = self.facts.take() {
            let _ = f.log.close();
        }
    }
}

/// The environment's clocks for the log reader, so that the lease's renewal and a cut's age follow an injected clock.
#[derive(Debug)]
struct ReaderClock(Arc<dyn Clock>);

impl kvik_log::writer::Clock for ReaderClock {
    fn monotonic(&self) -> Duration {
        Duration::from_nanos(self.0.monotonic().0)
    }
    fn wall(&self) -> i64 {
        self.0.wall().0
    }
}

/// The newest `t` of the compacted files: of each series, and the latest any may have in a file that cannot be read.
#[derive(Debug)]
struct NewestTimes {
    by_series: BTreeMap<u32, i64>,
    unread: Option<i64>,
}

impl NewestTimes {
    fn of(&self, id: u32) -> Option<i64> {
        self.by_series.get(&id).copied().max(self.unread)
    }
}

/// See the module documentation.
#[derive(Debug)]
pub(crate) struct DurableReader {
    pub(crate) dir: PathBuf,
    env: Env,
    /// For the loss states it reports (`ReaderConfig::repair`).
    repair: crate::config::RepairConfig,
    /// Locked by the refresh that leads a round, and by the check of a call as old as half `lease_refresh`; never
    /// by a call's own work.
    work: Mutex<Work>,
    flight: Flight<View, Arc<QueryError>>,
    cuts: Arc<Cuts>,
    clock: Arc<dyn Clock>,
    /// The log reader's `lease_refresh` and `cut_max_age`.
    lease_refresh: Duration,
    cut_max_age: Duration,
    /// The window clock and refresh instants of this process: the writer's, for the reader of its own process.
    clocks: Arc<Clocks>,
    /// The site zone at creation, from the store descriptor: in force before the first site-zone entry (spec §5.7).
    created_zone: String,
    /// Where the losses its reads find go: the writer's, for the reader of its own process.
    latch: Arc<Latch>,
    /// Blocks carried between the parts of a read (Q-4052).
    carried: super::read::chunk_source::Carried,
    store_id: [u8; 16],
    /// The writer's progress, for the reader of its own process: a round that would find nothing new is skipped.
    writer: Option<kvik_log::writer::Watch>,
    /// The epoch the writer of this process last announced (reader cuts design 3.3); `Some` with `writer`.
    published: Option<kvik_log::published::Published>,
    /// A call asked for facts: the next round opens the fact index (Q-1000).
    want_facts: AtomicBool,
    /// The log reader of the reads at a cut that a state cannot answer (Q-1004), opened on first use; locked for one
    /// lookup, never by a refresh.
    lookups: Mutex<Option<LogReader>>,
    /// The full facts of candidates the fold did not meet, read once each, by series.
    rows: Mutex<BTreeMap<u32, Stored>>,
    rows_read: AtomicBool,
    /// The live facts searched for, by series, while each holds (Q-1004).
    searched: Mutex<BTreeMap<u32, latest::Searched>>,
    /// Live values found in the log because a state could not tell.
    searches: AtomicU64,
    /// [`DurableReader::compacted_latest`] and the manifest epoch it was read at.
    compacted_latest: Mutex<Option<(u64, NewestTimes)>>,
    /// The bounds under which the bounded series were read in one lookup (Q-13608).
    bounds_read: AtomicU64,
    /// The first round continued a series directory.
    seeded: AtomicBool,
    /// The sealed segment the last round found missing, until a round succeeds (Q-951, Q-11596).
    missing: Mutex<Option<u64>>,
    #[cfg(test)]
    pub(crate) seeds: std::sync::atomic::AtomicU32,
    /// What each round read, for the live sessions on this reader.
    hub: Hub,
    /// The fan-out thread was started ([`super::read::fanout`]), or could not be.
    pub(crate) fanout: AtomicBool,
    pub(crate) fanout_failed: AtomicBool,
    /// Wakes the fan-out thread, so that it ends as soon as the reader is dropped.
    pub(crate) fanout_kick: Mutex<Option<std::task::Waker>>,
    /// The memory cap of its queries (Q-1063).
    memory: Arc<Accountant>,
    /// The query slots of its heavy reads (the query design's A1.5).
    pub(crate) admit: super::read::admit::Admit,
    pub(crate) limits: Limits,
    /// The summary tree as last read for a cut (design 7.1b section 6).
    tree: Mutex<super::tree::read::Cache>,
    /// Reads take facts only, as the oracle of the tree's (invariant T7).
    #[cfg(test)]
    pub(crate) no_tree: AtomicBool,
    #[cfg(test)]
    lookups_made: AtomicU64,
    /// Lookups that would have passed their budget.
    #[cfg(test)]
    overflows: AtomicU64,
    /// Sealed segments lookups read through their series batches.
    #[cfg(test)]
    listed: AtomicU64,
    /// Views take the catalogue at the origin: the oracle that reads the log alone.
    #[cfg(test)]
    pub(crate) log_only: AtomicBool,
    /// Lookups still to end with `CutExpired`, as a reset between the cut and the read ends them.
    #[cfg(test)]
    pub(crate) expire_lookups: AtomicU64,
    #[cfg(test)]
    pub(crate) after_lookup: AfterLookup,
    /// Runs between a planned lookup's planning and its jobs.
    #[cfg(test)]
    pub(crate) after_plan: AfterLookup,
}

/// A reader's scan limits (the query design's A1.6 QE-3c).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Facts a read may scan; `None` for no limit.
    pub(crate) max_scan: Option<u64>,
    /// Reads sealed segments past the series directories beyond the allowance. A writer's own reader scans: it is
    /// the process that rebuilds them (Q-11171).
    pub(crate) scan: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_scan: None,
            scan: true,
        }
    }
}

impl Drop for DurableReader {
    fn drop(&mut self) {
        let kick = self
            .fanout_kick
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(w) = kick.take() {
            w.wake();
        }
    }
}

/// Run after each lookup of the reader's `facts` and `at`.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct AfterLookup(pub(crate) Mutex<Option<Box<dyn FnMut() + Send>>>);

#[cfg(test)]
impl std::fmt::Debug for AfterLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AfterLookup")
    }
}

/// The writer of this process as its readers see it: its progress and the epoch it announces.
pub(crate) type Local = (kvik_log::writer::Watch, kvik_log::published::Published);

/// A log reader configuration on the store in `dir` with this process's boot id and a fresh reader id.
pub(crate) fn log_config(
    dir: &Path,
    env: &Env,
    clock: Arc<dyn kvik_log::writer::Clock>,
) -> LogReaderConfig {
    let mut id = [0u8; 16];
    env.entropy.fill(&mut id);
    let mut cfg = LogReaderConfig::new(dir, env.fs.clone(), clock, env.boot.current(), id);
    cfg.set_aside = (*env.set_aside).clone();
    // Settled by the examination of holes, by two looks (Q-13018).
    cfg.ends_as_holes = true;
    cfg
}

impl DurableReader {
    /// Opens a reader on the store in `dir`; reads nothing until the first call.
    pub(crate) fn open(
        dir: &Path,
        env: &Env,
        lease_refresh: Duration,
        cut_max_age: Duration,
    ) -> Result<Self, OpenError> {
        Self::open_with(
            dir,
            env,
            (lease_refresh, cut_max_age),
            Arc::new(Clocks::new(env.clock.clone())),
            Arc::default(),
            None,
        )
    }

    /// [`DurableReader::open`] with the window clock, refresh instants and loss latch of the process; `ages` is
    /// `lease_refresh` and `cut_max_age`; `local`, the writer's progress and announces for the reader of its own
    /// process.
    pub(crate) fn open_with(
        dir: &Path,
        env: &Env,
        ages: (Duration, Duration),
        clocks: Arc<Clocks>,
        latch: Arc<Latch>,
        local: Option<Local>,
    ) -> Result<Self, OpenError> {
        // A reader apart from a writer reads the restore record itself, once, and refuses one it cannot read.
        let own;
        let env = if local.is_none() {
            let mut e = env.clone();
            e.set_aside = Arc::new(
                super::restore::state(&env.fs, dir)?
                    .map(|r| r.start.set_aside)
                    .unwrap_or_default(),
            );
            own = e;
            &own
        } else {
            env
        };
        let (writer, published) = local.unzip();
        let mut cfg = log_config(dir, env, Arc::new(ReaderClock(env.clock.clone())));
        (cfg.lease_refresh, cfg.cut_max_age) = ages;
        cfg.writer = writer.clone();
        cfg.published = published.clone();
        let log = LogReader::open(cfg).map_err(|e| open_error(dir, e))?;
        let descriptor = kvik_log::store::read_descriptor(&*env.fs, dir)
            .map_err(|e| super::store_error(dir, e))?;
        let (lease_refresh, cut_max_age) = log.ages();
        Ok(DurableReader {
            dir: dir.to_path_buf(),
            env: env.clone(),
            repair: crate::config::RepairConfig::default(),
            work: Mutex::new(Work {
                log: Some(log),
                latest: None,
                seed_stamp: None,
                facts: None,
                lost_ranges: Arc::new([]),
                chunks: None,
                closed_seen: 0,
                part: super::start::PART,
                #[cfg(test)]
                parts: 0,
            }),
            flight: Flight::new(),
            cuts: Arc::default(),
            clock: env.clock.clone(),
            admit: super::read::admit::Admit::new(
                env.fs.clone(),
                dir,
                descriptor.store_id,
                env.clock.clone(),
            ),
            limits: Limits::default(),
            lease_refresh,
            cut_max_age,
            clocks,
            created_zone: descriptor.site_zone,
            store_id: descriptor.store_id,
            latch,
            carried: Default::default(),
            writer,
            published,
            want_facts: AtomicBool::new(false),
            lookups: Mutex::new(None),
            rows: Mutex::new(BTreeMap::new()),
            rows_read: AtomicBool::new(false),
            searched: Mutex::new(BTreeMap::new()),
            searches: AtomicU64::new(0),
            compacted_latest: Mutex::new(None),
            bounds_read: AtomicU64::new(0),
            #[cfg(test)]
            lookups_made: AtomicU64::new(0),
            #[cfg(test)]
            overflows: AtomicU64::new(0),
            #[cfg(test)]
            listed: AtomicU64::new(0),
            #[cfg(test)]
            log_only: AtomicBool::new(false),
            #[cfg(test)]
            expire_lookups: AtomicU64::new(0),
            #[cfg(test)]
            after_lookup: AfterLookup::default(),
            #[cfg(test)]
            after_plan: AfterLookup::default(),
            seeded: AtomicBool::new(false),
            missing: Mutex::new(None),
            #[cfg(test)]
            seeds: Default::default(),
            hub: Hub::default(),
            fanout: AtomicBool::new(false),
            fanout_failed: AtomicBool::new(false),
            fanout_kick: Mutex::new(None),
            memory: Accountant::new(Sizes::of(DEFAULT_MEMORY)),
            tree: Mutex::new(super::tree::read::Cache::new(
                Sizes::of(DEFAULT_MEMORY).tree_blocks(),
            )),
            #[cfg(test)]
            no_tree: AtomicBool::new(false),
        })
    }

    /// The reader with a memory cap of `sizes` (`ReaderConfig::memory`).
    pub(crate) fn with_memory(mut self, sizes: Sizes) -> Self {
        self.memory = Accountant::new(sizes);
        self.tree = Mutex::new(super::tree::read::Cache::new(sizes.tree_blocks()));
        self
    }

    /// The reader with `ReaderConfig::repair`.
    pub(crate) fn with_repair(mut self, repair: crate::config::RepairConfig) -> Self {
        self.repair = repair;
        self
    }

    /// The reader with `ReaderConfig::max_scan` and `scan`.
    pub(crate) fn with_limits(mut self, max_scan: Option<u64>, scan: bool) -> Self {
        self.limits = Limits { max_scan, scan };
        self
    }

    /// The reader with `ReaderConfig::query_slots`, `admission_wait` and the budgets.
    pub(crate) fn with_admission(
        mut self,
        local: u32,
        wait: Duration,
        rates: super::read::admit::budget::Rates,
    ) -> Self {
        self.admit.configure(local, wait, rates);
        self
    }

    /// The memory cap of its queries.
    pub(crate) fn memory(&self) -> &Arc<Accountant> {
        &self.memory
    }

    /// The summary tree at `v`'s cut, if one may serve it (design 7.1b section 6).
    pub(crate) fn tree_at(&self, v: &View) -> Option<Arc<super::tree::read::TreeAt>> {
        #[cfg(test)]
        if self.no_tree.load(Ordering::Relaxed) {
            return None;
        }
        super::tree::read::at_cut(
            &self.tree,
            &self.dir,
            &self.env,
            self.store_id,
            v,
            &self.latch,
        )
    }

    /// Starts its tree state again with a block cache of `cap` bytes of weight.
    #[cfg(test)]
    pub(crate) fn set_tree_blocks(&self, cap: usize) {
        *super::lock(&self.tree) = super::tree::read::Cache::new(cap);
    }

    /// Lists the tree's roots again at the next cut, so a held root from before a rebuild is not served (Q-9181).
    pub(crate) fn forget_tree_listing(&self) {
        super::lock(&self.tree).forget_listing();
    }

    /// Serves a held tree root that fits for `every` before listing the directory again.
    #[cfg(test)]
    pub(crate) fn set_tree_list_every(&self, every: std::time::Duration) {
        super::lock(&self.tree).set_list_every(every);
    }

    /// Holds `root` as the tree root just listed.
    #[cfg(test)]
    pub(crate) fn hold_tree_root(&self, root: kvik_tree::root::Root) {
        super::lock(&self.tree).hold(root);
    }

    /// Serves its tree reads from `root` instead of the newest root on disk.
    #[cfg(test)]
    pub(crate) fn pin_tree_root(&self, root: kvik_tree::root::Root) {
        super::lock(&self.tree).pinned = Some(root);
    }

    /// The weight its tree block cache holds now.
    #[cfg(test)]
    pub(crate) fn tree_blocks_held(&self) -> usize {
        super::lock(&self.tree).blocks_held()
    }

    /// What the readers of its process found lost and met missing.
    pub(crate) fn latch(&self) -> &Arc<Latch> {
        &self.latch
    }

    /// The tree's read counters: cuts served from a root, and parts found damaged.
    #[cfg(test)]
    pub(crate) fn tree_counts(&self) -> super::tree::read::Counts {
        super::lock(&self.tree).counts()
    }

    /// The window clock now (spec §6 `now`).
    pub(crate) fn now(&self) -> i64 {
        self.clocks.now()
    }

    /// The window clock and refresh instants of this process.
    pub(crate) fn clocks(&self) -> &Clocks {
        &self.clocks
    }

    /// The site zone at creation.
    pub(crate) fn created_zone(&self) -> &str {
        &self.created_zone
    }

    /// The store id, from the descriptor read at open.
    pub(crate) fn store_id(&self) -> [u8; 16] {
        self.store_id
    }

    /// The latest state held, for comparing two readers.
    #[cfg(test)]
    pub(crate) fn latest_debug(&self) -> String {
        format!("{:?}", self.lock().latest)
    }

    /// The positions of the entries the latest state holds.
    #[cfg(test)]
    pub(crate) fn held_entries(&self) -> Vec<LogPos> {
        let w = self.lock();
        w.latest
            .iter()
            .flat_map(|l| l.entries().map(|(p, _)| p))
            .collect()
    }

    fn lock(&self) -> MutexGuard<'_, Work> {
        self.work.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn monotonic(&self) -> Duration {
        Duration::from_nanos(self.clock.monotonic().0)
    }

    /// Has this process's scanning read find the damage in the kept log, as a reader that holds every fact does
    /// (Q-1060): the regions it finds go to the latch, which lookups then pass over as lost.
    pub(crate) fn find_losses(&self) -> Result<(), QueryError> {
        let v = self.view_with_facts()?;
        self.end(v)
    }

    /// The longest a cut lives and a live session goes uncalled.
    pub(crate) fn cut_max_age(&self) -> Duration {
        self.cut_max_age
    }

    /// The shared tail of the live sessions on this reader.
    pub(crate) fn hub(&self) -> &Hub {
        &self.hub
    }

    /// The writer's progress, for the reader of the writer's process.
    pub(crate) fn writer(&self) -> Option<&kvik_log::writer::Watch> {
        self.writer.as_ref()
    }

    /// Whether the mark changed since the last round read it, reading the mark alone; `None` while a round runs or
    /// when the mark cannot be read.
    pub(crate) fn mark_moved(&self) -> Option<bool> {
        let w = self.work.try_lock().ok()?;
        w.log.as_ref()?.mark_moved().ok()
    }

    /// How many lost ranges the process found; the next round hands the new ones to the shared tail.
    pub(crate) fn found_lost(&self) -> usize {
        self.latch.closed_count()
    }

    /// Releases the cuts of views no call holds any more, unless a round runs, which releases them itself.
    pub(crate) fn release_dropped(&self) {
        let mut w = match self.work.try_lock() {
            Ok(w) => w,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        if let Some(log) = w.log.as_mut() {
            for id in self.cuts.take_dropped() {
                log.release(id);
            }
        }
    }

    /// The last released position the manifest records (reader cuts 3.5), `None` with no release or none that
    /// carries a range (Q-7094).
    pub(crate) fn released_through(&self) -> Result<Option<LogPos>, QueryError> {
        let unreadable = |why: String| QueryError::NotAvailable {
            reason: format!("the manifest could not be read for the released prefix: {why}"),
        };
        let bytes = match self
            .env
            .fs
            .open(
                &self.dir.join(kvik_log::store::MANIFEST),
                kvik_log::fs::OpenMode::Read,
            )
            .and_then(|f| kvik_log::manifest::read_open(&*f))
        {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(unreadable(e.to_string())),
        };
        let read = kvik_log::manifest::read_manifest(&bytes, &self.store_id)
            .map_err(|e| unreadable(e.to_string()))?;
        Ok(kvik_log::manifest::released_prefix(&bytes, &read).and_then(|p| p.through))
    }

    /// The catalogue as it stands now, for `log`.
    pub(crate) fn chunks_now(&self, log: &LogReader) -> super::read::chunks::Chunks {
        chunks_now(&self.dir, &self.env, log)
    }

    /// A log reader's error as a query error on this store.
    pub(crate) fn log_error(&self, e: ReaderError) -> QueryError {
        query_error(&self.dir, e)
    }

    /// Q-11661: restarts `log` past segment `file_id` of the mark's generation, which is missing, and those missing after
    /// it, when the live compacted files cover every position through them (C(g), spec §3 Recovery, as the start's
    /// Q-7770); the next seed then begins as over a released prefix. `false`, `log` untouched, otherwise; once restarted,
    /// `true` whether or not the start past succeeds, since what `log` returned is then read again from a fresh seed.
    fn pass_over(&self, log: &mut LogReader, file_id: u64) -> bool {
        let generation = log.state().generation;
        let Ok(mut probe) = self.second_reader() else {
            return false;
        };
        let chunks = chunks_now(&self.dir, &self.env, &probe);
        let passed = pass_missing(&mut probe, file_id, &chunks, &self.latch, None);
        let _ = probe.close();
        let Ok(Some(Passed { run, served: true })) = passed else {
            return false;
        };
        log.restart();
        if !matches!(log.start_past(generation, run.file_id), Ok(Some(t)) if t == run.last) {
            log.restart();
        }
        true
    }

    /// A log reader of its own on the store, with this reader's ages: the fact index's, the lookups' and a live
    /// session's catch-up.
    pub(crate) fn second_reader(&self) -> Result<LogReader, ReaderError> {
        let mut cfg = log_config(
            &self.dir,
            &self.env,
            Arc::new(ReaderClock(self.env.clock.clone())),
        );
        (cfg.lease_refresh, cfg.cut_max_age) = (self.lease_refresh, self.cut_max_age);
        cfg.writer = self.writer.clone();
        cfg.published = self.published.clone();
        LogReader::open(cfg)
    }

    /// One refresh, which the call leading a round runs: releases the cuts of dropped views, reads what was appended
    /// since the last round, brings the fact index to the same position when there is one or a call asked for it,
    /// and publishes the next view, holding its own cut.
    pub(super) fn round_once(
        &self,
        current: Option<Arc<View>>,
        quick: bool,
        terminal: &mut bool,
    ) -> Result<Arc<View>, Arc<QueryError>> {
        let began = self.monotonic();
        let mut w = self.lock();
        let w = &mut *w;
        let Some(log) = w.log.as_mut() else {
            return Err(Arc::new(QueryError::Closed));
        };
        let failed = |e: ReaderError| {
            if let ReaderError::SegmentMissing { file_id } = e {
                self.note_missing(Some(file_id));
            }
            Arc::new(query_error(&self.dir, e))
        };
        for id in self.cuts.take_dropped() {
            log.release(id);
        }
        if let (true, Some(v)) = (quick, &current)
            && self.fresh(v, began)
        {
            return Ok(v.clone());
        }
        let lag = |c: Option<Collector>| {
            if c.is_some() {
                self.hub.finish(c, self.monotonic(), self.cut_max_age);
                self.hub.ring_pending();
            }
        };
        let abandon = |tail: Option<Collector>, e: Arc<QueryError>| {
            lag(tail.and_then(Collector::failed));
            e
        };
        // A segment released while the pass runs: restart, seed again once, then `CutExpired` (reader cuts 3.5,
        // RC-17, Q-7090).
        let mut reseeded = false;
        // Each pass over goes further up the log.
        let mut past = 0;
        let (own, mut tail, taken) = loop {
            if w.latest.is_none() {
                let (mut l, stamp) = self.seed(log).map_err(failed)?;
                if past > 0 {
                    l.mark_passed_over();
                }
                w.latest = Some(l);
                self.seeded.store(stamp.is_some(), Ordering::Relaxed);
                w.seed_stamp = stamp;
                // The ranges the seed was judged against; any recorded later is compared with what was folded.
                w.lost_ranges = log.lost_ranges().into();
            }
            let latest = w.latest.as_mut().expect("seeded above");
            latest.follow(&self.latch);
            let mut own = Vec::new();
            let mut tail = self.hub.collector();
            let taken = take(
                log,
                w.part,
                None,
                &self.latch,
                #[cfg(test)]
                &mut w.parts,
                |events, durable| {
                    let found = latest.apply(events, durable);
                    own.extend(found.iter().map(|f| f.closed));
                    if let Some(c) = tail.as_mut() {
                        c.events(events, &found);
                    }
                    found
                },
            );
            match taken {
                // Both reseeds end the round before the seed is tried: a failed one must not lose the lag (Q-1203).
                Err(ReaderError::Released { .. }) if !std::mem::replace(&mut reseeded, true) => {
                    lag(tail.map(Collector::skipped));
                    log.restart();
                    w.latest = None;
                }
                Err(ReaderError::Released { .. }) => {
                    *terminal = true;
                    return Err(abandon(tail, Arc::new(QueryError::CutExpired)));
                }
                Err(ReaderError::SegmentMissing { file_id })
                    if file_id > past && self.pass_over(log, file_id) =>
                {
                    lag(tail.map(Collector::skipped));
                    w.latest = None;
                    past = file_id;
                }
                taken => break (own, tail, taken),
            }
        };
        let latest = w.latest.as_mut().expect("seeded above");
        latest.judge_holes(|| chunks_now(&self.dir, &self.env, log));
        // A renewal that found the lease gone or changed ended every cut, the current view's among them.
        if let Some(v) = &current
            && let Err(ReaderError::CutEnded(CutEnd::LeaseLost)) = cut::check(log, v.cut())
        {
            self.cuts.lose_all();
        }
        if let Err(e) = taken.map_err(failed).and_then(|t| t.map_err(Arc::new)) {
            return Err(abandon(tail, e));
        }
        let st = log.state();
        // A reset between the directory's check and the first pass: the directory may cover what it voided.
        if w.seed_stamp.take().is_some_and(|s| s != st.stamp) {
            return Err(abandon(tail, Arc::new(QueryError::CutExpired)));
        }
        // A range the manifest records since the last round (a start found it): the log reader never reads again
        // what it returned, so a range at or below what was folded is met only here (Q-1006).
        let recorded_since: Vec<(LogPos, LogPos)> = log
            .lost_ranges()
            .iter()
            .filter(|r| !w.lost_ranges.contains(r))
            .map(|r| (record_pos(r.first), record_pos(r.last)))
            .collect();
        for (first, _) in &recorded_since {
            latest.lose_recorded(*first);
        }
        // The ranges this pass found held no fact it folded; any other closed range may (Q-938).
        let mut lose = |latest: &mut Latest,
                        facts: &mut Option<FactsReader>,
                        tail: &mut Option<Collector>,
                        recorded: &[LostRange]| {
            for (first, last) in self.latch.closed_since(&mut w.closed_seen) {
                if !own.contains(&(first, last)) {
                    latest.lose(first, last, recorded);
                    if let Some(c) = tail.as_mut() {
                        c.gap(first, last);
                    }
                }
                if let Some(f) = facts.as_mut() {
                    f.index.forget(first, last);
                }
            }
        };
        lose(latest, &mut w.facts, &mut tail, log.lost_ranges());
        if (latest.broken() || self.want_facts.load(Ordering::SeqCst)) && w.facts.is_none() {
            w.facts = Some(FactsReader {
                log: match self.second_reader() {
                    Ok(log) => log,
                    Err(e) => return Err(abandon(tail, failed(e))),
                },
                index: Index::default(),
            });
        }
        if let Some(f) = w.facts.as_mut() {
            let (mut past, mut released) = (0, false);
            let indexed = loop {
                let index = &mut f.index;
                index.follow(&self.latch);
                let indexed = take(
                    &mut f.log,
                    w.part,
                    Some(st.durable),
                    &self.latch,
                    #[cfg(test)]
                    &mut w.parts,
                    |events, durable| index.apply(events, durable),
                );
                match indexed {
                    Err(ReaderError::SegmentMissing { file_id })
                        if file_id > past && self.pass_over(&mut f.log, file_id) =>
                    {
                        past = file_id;
                        f.index = Index::default();
                    }
                    // Released before the index read it, as after a long pause between rounds: read again above it.
                    Err(ReaderError::Released { .. })
                        if !std::mem::replace(&mut released, true) =>
                    {
                        f.log.restart();
                        f.index = Index::default();
                    }
                    indexed => break indexed,
                }
            };
            if let Err(e) = indexed.map_err(failed).and_then(|t| t.map_err(Arc::new)) {
                return Err(abandon(tail, e));
            }
            for (first, last) in &recorded_since {
                f.index.forget(*first, *last);
            }
            let fs = f.log.state();
            if (fs.generation, fs.stamp) != (st.generation, st.stamp) || fs.durable < st.durable {
                // Read under another reset stamp than the main reader's: read whole again at the next round.
                if let Some(f) = w.facts.take() {
                    let _ = f.log.close();
                }
            }
        }
        lose(latest, &mut w.facts, &mut tail, log.lost_ranges());
        if log.lost_ranges() != &*w.lost_ranges {
            w.lost_ranges = log.lost_ranges().into();
        }
        // After the last loss of the round, which may be the one that breaks the state.
        if latest.broken()
            && let Err(e) = self.complete_index(&mut w.facts, &st)
        {
            return Err(abandon(tail, failed(e)));
        }
        let (cut, chunks) = match self.catalogue(log, &mut w.chunks) {
            Ok(c) => c,
            Err(e) => return Err(abandon(tail, e)),
        };
        latest.meet(&chunks, st.durable, |f, meets| {
            self.source_of(&chunks, true).newest(f, meets)
        });
        if latest.broken()
            && let Some(f) = w.facts.as_mut()
        {
            // The definitions of released segments, which the kept log does not give the index (Q-4401).
            let below = latest.entry_rows(|p| chunks.compacted(p) && !f.index.has_entry(p));
            f.index.restore_below(below);
        }
        let seq = self.hub.finish(tail, self.monotonic(), self.cut_max_age);
        let mut v = View::new(
            (latest.clone(), w.facts.as_ref().map(|f| f.index.clone())),
            st,
            (w.lost_ranges.clone(), chunks),
            (cut, seq),
            began,
            self.cuts.clone(),
        );
        v.closed_taken = w.closed_seen;
        v.log_released = log.ever_released();
        Ok(Arc::new(v))
    }

    /// The health reasons of the compacted files this reader found damaged (chunk design 5.1 C2b2).
    pub(crate) fn damage_reasons(&self) -> Vec<crate::health::Reason> {
        self.latch.damage_reasons()
    }

    /// The compacted files at `v`'s cut as a source; revision files too when `history`.
    pub(crate) fn chunk_source<'a>(&'a self, v: &'a View, history: bool) -> ChunkSource<'a> {
        self.source_of(v.chunks(), history)
    }

    fn source_of<'a>(
        &'a self,
        chunks: &'a super::read::chunks::Chunks,
        history: bool,
    ) -> ChunkSource<'a> {
        ChunkSource {
            fs: &*self.env.fs,
            dir: &self.dir,
            store_id: self.store_id,
            chunks,
            history,
            latch: &self.latch,
            blocks: 0,
            carried: &self.carried,
        }
    }

    /// Reads a round in parts of `part` items.
    #[cfg(test)]
    pub(crate) fn set_part(&self, part: usize) {
        self.lock().part = part;
    }

    /// The greatest `t` series `id` may have in the compacted files at `v`'s cut: a file that cannot be read may hold
    /// any series up to its period's end, and a read there names it (Q-12881). The latest state may lack a released
    /// fact (Q-11597), also one that continues a series directory: a start over the kept log alone writes such.
    pub(crate) fn compacted_latest(&self, v: &View, id: u32) -> Result<Option<i64>, String> {
        let epoch = v.chunks().epoch();
        let mut kept = super::lock(&self.compacted_latest);
        if let Some((e, held)) = &*kept
            && *e == epoch
        {
            return Ok(held.of(id));
        }
        let mut unread = None;
        let (by_series, _) = super::read::chunk_source::latest_by_series(
            &*self.env.fs,
            &self.dir,
            self.store_id,
            v.chunks(),
            LogPos::default(),
            |f, e| {
                let l = &f.layout;
                let end = l
                    .period_start
                    .saturating_add(l.period_len.saturating_sub(1));
                unread = unread.max(Some(end));
                super::read::chunk_source::damaged(e)
                    || matches!(e, kvik_chunk::file::FileError::Io(_))
            },
        )
        .map_err(|(path, e)| format!("{}: {e}", path.display()))?;
        let read = NewestTimes { by_series, unread };
        let latest = read.of(id);
        *kept = Some((epoch, read));
        Ok(latest)
    }

    /// Live values found in the log because a state could not tell.
    #[cfg(test)]
    pub(crate) fn searches(&self) -> u64 {
        self.searches.load(Ordering::Relaxed)
    }

    /// Whether the first round continued a series directory.
    #[cfg(test)]
    pub(crate) fn seeded(&self) -> bool {
        self.seeded.load(Ordering::Relaxed)
    }

    /// The error every query meets while the last round found a sealed segment missing (Q-951, Q-11596).
    pub(crate) fn missing(&self) -> Option<QueryError> {
        let file_id = (*self.missing.lock().unwrap_or_else(PoisonError::into_inner))?;
        Some(query_error(
            &self.dir,
            ReaderError::SegmentMissing { file_id },
        ))
    }

    pub(super) fn note_missing(&self, file_id: Option<u64>) {
        *self.missing.lock().unwrap_or_else(PoisonError::into_inner) = file_id;
    }

    /// The `through` of the series directory the first round continued, if it continued one.
    #[cfg(test)]
    pub(crate) fn seeded_through(&self) -> Option<crate::types::Position> {
        let w = self.lock();
        let l = w.latest.as_ref().filter(|_| self.seeded())?;
        Some(pos(l.seeded_through()))
    }

    /// Refreshes of the log the rounds have run, each of which reads the mark file.
    #[cfg(test)]
    pub(crate) fn parts_taken(&self) -> u64 {
        self.lock().parts
    }

    /// Lookups made at a cut.
    #[cfg(test)]
    pub(crate) fn lookups(&self) -> u64 {
        self.lookups_made.load(Ordering::Relaxed)
    }

    /// Lookups that would have passed their budget, so that their pass was split and read again.
    #[cfg(test)]
    pub(crate) fn overflows(&self) -> u64 {
        self.overflows.load(Ordering::Relaxed)
    }

    /// Sealed segments lookups read through their series batches (`format.md` A.8a).
    #[cfg(test)]
    pub(crate) fn listed(&self) -> u64 {
        self.listed.load(Ordering::Relaxed)
    }

    /// What the reader holds: the latest values' series, full facts and entries, whether it holds a fact index, and
    /// the bytes its log reader keeps.
    #[cfg(test)]
    pub(crate) fn footprint(&self) -> ((usize, usize, usize), bool, usize) {
        let w = self.lock();
        (
            w.latest.as_ref().map_or((0, 0, 0), Latest::footprint),
            w.facts.is_some(),
            w.log.as_ref().map_or(0, LogReader::kept_bytes),
        )
    }

    /// Re-reads the mark, the manifest and new entries, and renews the lease when due.
    pub(crate) fn refresh(&self) -> Result<ReaderState, QueryError> {
        self.with_latest(|v| Ok(state_of(v)))
    }

    /// `Reader::check` under the cut of an ordinary refresh (`spec.md` §7 Readers, Reset stamp and saved points).
    pub(crate) fn check_point(&self, point: SavedPoint) -> Result<PointCheck, QueryError> {
        self.with_latest(|v| {
            let st = state_of(v);
            Ok(super::saved::check(
                point,
                st.generation,
                st.stamp,
                v.latest().entries(),
                v.lost_ranges(),
            ))
        })
    }

    /// How many cuts the log reader holds: the current view's and those of views not yet released.
    #[cfg(test)]
    pub(crate) fn cuts_held(&self) -> usize {
        self.lock().log.as_ref().map_or(0, LogReader::cuts_held)
    }

    /// The reader id of the log reader's lease file, once it has one.
    #[cfg(test)]
    pub(crate) fn lease_id(&self) -> Option<[u8; 16]> {
        let g = self.lock();
        let name = g
            .log
            .as_ref()?
            .lease_path()
            .file_name()?
            .to_str()?
            .to_owned();
        kvik_log::lease::parse_lease_name(&name)
    }

    /// Losses the files report: the manifest's lost ranges, the recovery entries of the registry file and the log
    /// read, and the lost ranges this reader's reads found, less the positions live compacted files serve (Q-10445).
    /// `state` and `acknowledged` are the catalogue's (F-1, Q-7042): unreadable, nothing reads as closed.
    pub(crate) fn losses(&self) -> Result<Vec<LossReport>, QueryError> {
        self.with_latest(|v| {
            let mut out = losses_of(v);
            self.mark(&mut out);
            super::loss::unserved(&mut out, v.chunks(), &|f| self.latch.serves(f));
            Ok(out)
        })
    }

    /// Sets `state` and `acknowledged` on `reports` from the manifest as read now.
    pub(crate) fn mark(&self, reports: &mut [LossReport]) {
        self.acks()
            .mark(reports, &self.repair, self.env.clock.wall().0);
    }

    /// What the manifest shows for a person, by this reader's own `repair` keys: a reader knows no fault and no backup.
    pub(crate) fn attention(&self) -> Vec<crate::health::Alert> {
        self.acks().attention(&self.repair, self.env.clock.wall().0)
    }

    /// `Reason::StorageSuspect` by this reader's own `repair` keys, while it holds.
    pub(crate) fn suspect(&self) -> Option<crate::health::Reason> {
        self.acks()
            .suspect_reason(&self.repair, self.env.clock.wall().0)
    }

    /// `lost_check` from the catalogue and an unsynced listing, writing nothing; it cannot see the chunk job or the
    /// writer's hold (Q-7598, Q-9510): `ManifestHeld` is for a manifest it cannot read.
    pub(crate) fn lost_check(
        &self,
        file: crate::lost::CompactedFile,
        abandon: bool,
    ) -> Result<crate::lost::Abandoned, crate::lost::LostRefusal> {
        use crate::lost::LostRefusal;
        use kvik_files::desc::{FileRef, kind};
        let fs = &*self.env.fs;
        let manifest = self.dir.join(kvik_files::MANIFEST);
        if fs
            .open(&manifest, kvik_log::fs::OpenMode::Read)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            // Q-7776: no manifest, so no compacted file.
            return Err(LostRefusal::NotCompacted);
        }
        let Some(c) = super::acks::catalogue(fs, &self.dir, &self.store_id) else {
            return Err(LostRefusal::ManifestHeld);
        };
        let f = FileRef {
            kind: kind::COMPACTED,
            file_id: file.file_id,
        };
        let Some(e) = c
            .file(f)
            .filter(|e| e.description.generation == file.generation)
        else {
            return Err(LostRefusal::NotCompacted);
        };
        if c.is_lost_file(f) {
            return Ok(crate::lost::Abandoned::default());
        }
        if !e.is_live() {
            return Err(LostRefusal::NotCompacted);
        }
        if super::lost_file::spans(&e.description) {
            return Err(LostRefusal::RangeUnsupported);
        }
        super::lost_file::check_read_only(fs, &self.dir, self.store_id, &c, &e.description, abandon)
    }

    fn acks(&self) -> super::acks::Acks {
        super::acks::Acks::read(&*self.env.fs, &self.dir, &self.store_id).unwrap_or_default()
    }
}

/// What the log reader held at `v`'s cut.
pub(crate) fn state_of(v: &View) -> ReaderState {
    let st = v.state();
    ReaderState {
        durable: pos(st.durable),
        epoch: st.epoch,
        generation: st.generation,
        stamp: ResetStamp {
            sequence: st.stamp.sequence,
            nonce: st.stamp.nonce,
        },
        lease_renewed_at: Timestamp(st.lease_renewed_at),
    }
}

/// Losses at `v`: its latest values' and, when it holds them, its fact index's finds.
pub(crate) fn losses_of(v: &View) -> Vec<LossReport> {
    let mut out = v.latest().losses(v.lost_ranges());
    if let Some(i) = v.index() {
        let records = super::loss::identities(v.lost_ranges());
        super::loss::merge(&mut out, i.losses(v.lost_ranges()), &records);
    }
    out
}

mod at_cut;
mod catalogue;
mod errors;
pub(crate) mod facts;
mod noted;
mod seed;
mod take;
#[cfg(test)]
mod tests;
mod views;
