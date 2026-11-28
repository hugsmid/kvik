//! The checkpoint job (design 7.1b section 5), stepped on `kvik-maint`: at its first step it starts the tree's files
//! and refills the dirty set from the log above K; then every interval, and at a clean shutdown, it brings each dirty
//! quarter-hour up to a K taken from a cut, writes a delta part and a root, and clears what it covered. Outside a
//! shutdown, at the same cut, it then closes open floors, rebuilds what the scrub found damaged, backfills and runs
//! the merges due (`maintain`).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use kvik_log::manifest::LostRange;
use kvik_log::writer::{Position as LogPos, Watch};
use kvik_model::summary::Params;
use kvik_tree::Level;
use kvik_tree::set::{DAY, Policy, QUARTER, cover_levels};
use kvik_tree::write::{Fact, Identity, Opening, Planned, TreeFiles, WriteError, folded_levels};

use super::dirty::{Dirty, Key};
use super::stretch::dirty_from_log;
use crate::durable::index::{Stored, log_pos};
use crate::durable::loss::Latch;
use crate::durable::read::source::each_row;
use crate::durable::read::view::View;
use crate::durable::reader::DurableReader;
use crate::durable::reader::facts::plan;
use crate::durable::registry::Series;
use crate::durable::{lock, windows};
use crate::env::Env;
use crate::read::View as ReadView;
use crate::types::SeriesId;

mod maintain;

/// The checkpoint interval (Q-1423): taken this long after each quarter-hour of wall time.
pub(crate) const INTERVAL: Duration = Duration::from_secs(15 * 60);
const AFTER_QUARTER: Duration = Duration::from_secs(20);
/// How soon a failed job is tried again.
const RETRY: Duration = Duration::from_secs(60);
/// `tree_behind` once no checkpoint has succeeded for this many intervals (section 6 The stretch).
const BEHIND_AFTER: u32 = 3;
/// The merge planner's settings: a day's late window (Q-2061) and `tree.minute_keep` (Q-1420).
pub(crate) const POLICY: Policy = Policy {
    late_window: DAY,
    minute_keep: 35 * DAY,
};
/// How often the scrub reads every live part (section 7); also at the first step after a start.
const SCRUB: Duration = Duration::from_secs(86_400);
/// Backfill periods published per step; with more left the next step comes at once.
const BACKFILL_STEP: usize = 16;
/// Merges published per step.
const MERGES_STEP: usize = 16;
/// Tree work a clean shutdown may start (tree-memory design section 2, Q-2380).
pub(crate) const CLOSE_WORK: Duration = Duration::from_millis(250);
/// A checkpoint's estimated work for each dirty pair it brings up, above the measured cost (Q-2380).
const PAIR_WORK: Duration = Duration::from_millis(2);

/// The store's reader, opened when `open` and not yet open (Q-1951); `Ok(None)` when not open and not to be opened.
pub(crate) type Readers =
    Box<dyn Fn(bool) -> Result<Option<Arc<DurableReader>>, String> + Send + Sync>;

/// See the module documentation.
pub(crate) struct Job {
    dir: PathBuf,
    env: Env,
    latch: Arc<Latch>,
    recorded: Vec<LostRange>,
    id: Identity,
    fresh: bool,
    dirty: Arc<Dirty>,
    readers: OnceLock<Readers>,
    marks: OnceLock<Watch>,
    interval: Duration,
    /// [`CLOSE_WORK`]; tests that build the tree by stopping lift it.
    close_work: Mutex<Duration>,
    state: Mutex<State>,
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Job").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct State {
    files: Option<TreeFiles>,
    /// When the next checkpoint is due, on the monotonic clock.
    due: Option<Duration>,
    first_step: Option<Duration>,
    last_step: Duration,
    last_ok: Option<Duration>,
    failed: Option<String>,
    /// The ranges of the losses a discard this run already answered (Q-2182).
    answered: Vec<(LogPos, LogPos)>,
    /// When the scrub is next due; `None` until the first maintenance after a start.
    scrub_due: Option<Duration>,
    /// The last checkpoint's work high-water mark (design tree-memory section 5, work bound).
    work_high: usize,
    /// The wall clock at the last step's start, for tests that step the clock in lockstep with the job.
    #[cfg(test)]
    stepped_wall: i64,
}

/// What a job runs on besides the store's files.
pub(crate) struct Parts {
    pub(crate) dir: PathBuf,
    pub(crate) env: Env,
    pub(crate) latch: Arc<Latch>,
    pub(crate) recorded: Vec<LostRange>,
    pub(crate) id: Identity,
    /// The store held no series when it opened.
    pub(crate) fresh: bool,
    pub(crate) dirty: Arc<Dirty>,
}

impl Job {
    pub(crate) fn new(p: Parts) -> Self {
        Job {
            dir: p.dir,
            env: p.env,
            latch: p.latch,
            recorded: p.recorded,
            id: p.id,
            fresh: p.fresh,
            dirty: p.dirty,
            readers: OnceLock::new(),
            marks: OnceLock::new(),
            interval: INTERVAL,
            close_work: Mutex::new(CLOSE_WORK),
            state: Mutex::new(State::default()),
        }
    }

    /// One step on `kvik-maint` with the mark synced through `synced`; returns how long until the next is due.
    pub(crate) fn step(&self, synced: LogPos, now: Duration, stopping: bool) -> Option<Duration> {
        let mut st = lock(&self.state);
        st.first_step.get_or_insert(now);
        st.last_step = now;
        #[cfg(test)]
        {
            st.stepped_wall = self.env.clock.wall().0;
        }
        if st.files.is_none() {
            // Q-1950: a clean shutdown reads no log, and the start's pass is a read of the log.
            if stopping && !self.reader_open() {
                return None;
            }
            #[cfg(feature = "tree-gauges")]
            let _g = {
                super::gauge::pairs(0);
                super::gauge::Task::new("start", stopping)
            };
            if let Err(e) = self.start(&mut st, synced, now) {
                st.failed = Some(e);
                return (!stopping).then_some(RETRY);
            }
            st.failed = None;
            st.due = Some(now + self.until_due());
        }
        if !stopping && st.due.is_some_and(|d| d > now) {
            return st.due.map(|d| d - now);
        }
        match self.checkpoint(&mut st, synced, now, stopping) {
            Ok(None) => {}
            Ok(Some(more)) => {
                st.last_ok = Some(now);
                st.failed = None;
                st.due = Some(
                    now + if more {
                        Duration::ZERO
                    } else {
                        self.until_due()
                    },
                );
            }
            Err(e) => {
                st.failed = Some(e);
                st.due = Some(now + RETRY);
            }
        }
        st.due.map(|d| d.saturating_sub(now))
    }

    /// `tree_behind` (section 6): the cause of the last failed job, or how long no checkpoint has succeeded once that
    /// is longer than [`BEHIND_AFTER`] intervals, as of the last step.
    pub(crate) fn behind(&self) -> Option<String> {
        let st = lock(&self.state);
        let now = st.last_step;
        if let Some(e) = &st.failed {
            return Some(e.clone());
        }
        let since = st.last_ok.or(st.first_step)?;
        let gap = now.saturating_sub(since);
        (gap > self.interval * BEHIND_AFTER)
            .then(|| format!("no checkpoint for {} s", gap.as_secs()))
    }

    /// The wait until 20 s past the next boundary of the interval in wall time.
    fn until_due(&self) -> Duration {
        let wall = self.env.clock.wall().0;
        let step = i64::try_from(self.interval.as_nanos()).unwrap_or(i64::MAX);
        let after = i64::try_from(AFTER_QUARTER.as_nanos()).unwrap_or(0);
        let next = wall - (wall - after).rem_euclid(step) + step;
        Duration::from_nanos(u64::try_from(next - wall).unwrap_or(0))
    }

    /// The wall clock at the start of the last step, read once that step has finished.
    #[cfg(test)]
    pub(crate) fn stepped_wall(&self) -> i64 {
        lock(&self.state).stepped_wall
    }

    /// Sets the tree work a clean shutdown may start; returns the bound it replaces.
    #[cfg(test)]
    pub(crate) fn close_work(&self, d: Duration) -> Duration {
        std::mem::replace(&mut *lock(&self.close_work), d)
    }

    /// The last checkpoint's work high-water mark (design tree-memory section 5, work bound).
    #[cfg(test)]
    pub(crate) fn work_high(&self) -> usize {
        lock(&self.state).work_high
    }

    /// Gives the job the store's reader (Q-1951).
    pub(crate) fn readers(&self, f: Readers) {
        let _ = self.readers.set(f);
    }

    /// Gives the job the log's watch, through which an interval checkpoint has the mark synced through its K (Q-2180).
    pub(crate) fn marks(&self, w: Watch) {
        let _ = self.marks.set(w);
    }

    fn reader_open(&self) -> bool {
        self.readers
            .get()
            .is_some_and(|f| matches!(f(false), Ok(Some(_))))
    }

    /// Whether a loss this run found, that no lost range of the manifest held at the start and no discard in
    /// `answered` answered, begins at or below `k` (Q-1429, Q-2182).
    fn lost_below(&self, k: LogPos, answered: &[(LogPos, LogPos)]) -> bool {
        let found: Vec<_> = self
            .latch
            .found()
            .into_iter()
            .filter(|l| {
                let (Some(a), Some(b)) = (l.first, l.last) else {
                    return true;
                };
                let (a, b) = (log_pos(a), log_pos(b));
                !answered.iter().any(|&(lo, hi)| lo <= a && b <= hi)
            })
            .collect();
        crate::durable::derived::lost_since(&found, &self.recorded, k)
    }

    /// The ranges of the losses found so far, for `answered`.
    fn found_ranges(&self) -> Vec<(LogPos, LogPos)> {
        self.latch
            .found()
            .iter()
            .filter_map(|l| Some((log_pos(l.first?), log_pos(l.last?))))
            .collect()
    }

    fn start(&self, st: &mut State, synced: LogPos, now: Duration) -> Result<(), String> {
        let at = Opening {
            mark: synced,
            fresh: self.fresh,
            wall: self.env.clock.wall().0,
            now,
        };
        let (files, report) = TreeFiles::start(self.env.fs.clone(), &self.dir, self.id, at, |k| {
            self.lost_below(k, &[])
        })
        .map_err(|e| format!("tree start: {e}"))?;
        if report.discarded {
            st.answered = self.found_ranges();
        }
        // Q-2181: a store with facts and no root covers nothing, so nothing below the mark needs marking.
        if report.continued.is_some() || self.fresh {
            let s = dirty_from_log(&self.dir, &self.env, files.root().checkpoint, synced)
                .map_err(|e| format!("tree start: {e}"))?;
            self.dirty.fill(&s.keys, &s.series);
            #[cfg(feature = "tree-gauges")]
            super::gauge::pairs(s.keys.len());
        }
        st.files = Some(files);
        Ok(())
    }

    /// Whether a checkpoint was taken, and if so whether backfill is left for the next step: a clean shutdown takes
    /// one only on a reader already open, so that it never reads the log to build one (Q-1950), and does no more.
    fn checkpoint(
        &self,
        st: &mut State,
        synced: LogPos,
        now: Duration,
        stopping: bool,
    ) -> Result<Option<bool>, String> {
        // Tree-memory design section 6 Clean shutdown: the pairs left are refilled by the next start's scan.
        if stopping && !closes_in_time(self.dirty.len(), *lock(&self.close_work)) {
            #[cfg(feature = "tree-gauges")]
            {
                super::gauge::pairs(self.dirty.len());
                drop(super::gauge::Task::new("checkpoint-left", true));
            }
            return Ok(None);
        }
        let r = match self.readers.get() {
            Some(f) => f(!stopping).map_err(|e| format!("tree reader: {e}"))?,
            None => None,
        };
        let Some(r) = r else {
            return if stopping {
                Ok(None)
            } else {
                Err("tree reader: none".into())
            };
        };
        let v = r.snapshot().map_err(|e| format!("tree cut: {e}"))?;
        let k = v.cut().durable;
        let synced = match self.marks.get() {
            // Section 5 step 2: the root names K only once the mark on stable storage does (Q-2180).
            Some(w) if !stopping && k > synced => {
                w.sync_mark().map_err(|e| format!("tree mark sync: {e}"))
            }
            _ => Ok(synced),
        };
        #[cfg(feature = "tree-gauges")]
        let g = super::gauge::Task::new("checkpoint", stopping);
        let out = synced
            .and_then(|synced| self.checkpoint_at(st, &r, &v, synced, now))
            .inspect(|()| {
                #[cfg(feature = "tree-gauges")]
                drop(g);
            })
            .and_then(|()| match stopping {
                true => Ok(false),
                false => {
                    #[cfg(feature = "tree-gauges")]
                    let _g = super::gauge::Task::new("maintain", false);
                    self.maintain(st, &r, &v, now)
                }
            });
        let _ = r.end(v);
        out.map(Some)
    }

    fn checkpoint_at(
        &self,
        st: &mut State,
        r: &DurableReader,
        v: &View,
        synced: LogPos,
        now: Duration,
    ) -> Result<(), String> {
        let k = v.cut().durable;
        if v.cut().stamp != self.id.reset {
            return Err("the mark was reset since the start".into());
        }
        // K is taken before the set: every fact at or below it was marked before it was offered.
        let (keys, rebuild) = self.dirty.take();
        #[cfg(feature = "tree-gauges")]
        super::gauge::pairs(keys.len());
        let files = st.files.as_mut().expect("started");
        let wall = self.env.clock.wall().0;
        let root = files.root();
        let mut discarded = false;
        if (!root.covered.is_empty() || !root.parts.is_empty())
            && self.lost_below(root.checkpoint, &st.answered)
        {
            let answered = self.found_ranges();
            let files = st.files.as_mut().expect("started");
            files.discard(wall, now).map_err(|e| e.to_string())?;
            st.answered = answered;
            discarded = true;
        }
        let files = st.files.as_mut().expect("started");
        let root = files.root();
        // Q-2183: nothing to write and K unchanged publishes no root.
        if !discarded && keys.is_empty() && rebuild.is_empty() && k == root.checkpoint {
            files.remove_retired(now);
            return Ok(());
        }
        let mut skip: BTreeSet<u64> = rebuild.iter().map(|&s| u64::from(s)).collect();
        skip.extend(
            root.floors
                .iter()
                .filter(|f| f.rebuilding)
                .map(|f| f.series),
        );
        let rebuilding: BTreeSet<u64> = rebuild.iter().map(|&s| u64::from(s)).collect();
        let levels = root.levels.clone();
        let series = writes(v, &keys, &skip, &levels);
        let planned: Vec<Planned> = series
            .iter()
            .flat_map(|w| w.quarters.iter().map(|&q| (u64::from(w.id), q, w.base)))
            .collect();
        let mut c = files
            .begin_checkpoint(k, synced, &planned, wall)
            .map_err(|e| e.to_string())?;
        for w in &series {
            let s = v
                .latest()
                .registry()
                .get(w.id)
                .ok_or("a dirty series left the registry")?;
            let p = windows::params(&s.def);
            let np = crate::fold::node_params(&p);
            let plan =
                plan(r, v, &[SeriesId(w.id)], ReadView::Current).map_err(|e| e.to_string())?;
            c.write_series::<Failed>(
                files,
                u64::from(w.id),
                &np,
                &w.levels,
                &w.quarters,
                |a, b| Ok(facts_of(r, v, &plan, s, a, b - 1)?),
            )
            .map_err(|e| e.0)?;
        }
        st.work_high = c.high_water();
        let damaged = files
            .finish_checkpoint(c, &rebuilding, now)
            .map_err(|e| e.to_string())?;
        // Q-2111: the stale spans over a damaged part are rebuilt by the repair this step's maintenance runs.
        if !damaged.is_empty() {
            st.scrub_due = None;
        }
        self.dirty.cleared(&keys, &rebuild, k);
        Ok(())
    }
}

/// Whether a checkpoint of `pairs` dirty pairs is estimated to end within `budget`.
pub(crate) fn closes_in_time(pairs: usize, budget: Duration) -> bool {
    u32::try_from(pairs)
        .ok()
        .and_then(|n| PAIR_WORK.checked_mul(n))
        .is_some_and(|w| w <= budget)
}

/// The levels a series stores among the folded ones (spec §5.1 density rule, §5.4 for interval series).
fn stored(p: &Params, levels: &[Level]) -> Vec<Level> {
    folded_levels(levels)
        .into_iter()
        .filter(|l| match l.width {
            w if w == kvik_tree::MINUTE => p.stores(0),
            w if w == QUARTER => p.stores(1),
            _ => false,
        })
        .collect()
}

/// A series a checkpoint writes: its dirty quarter-hours, the levels it stores, and whether one is the finest cover
/// level (its roll-ups are then recomputed).
struct Writes {
    id: u32,
    quarters: Vec<i64>,
    levels: Vec<Level>,
    base: bool,
}

/// The series of `keys` that store a level and are not in `skip`, in ascending id.
fn writes(v: &View, keys: &[Key], skip: &BTreeSet<u64>, levels: &[Level]) -> Vec<Writes> {
    let registry = v.latest().registry();
    let finest = cover_levels(levels).last().map(|l| l.id);
    let mut out = Vec::new();
    for group in keys.chunk_by(|a, b| a.0 == b.0) {
        let id = group[0].0;
        let Some(series) = registry.get(id) else {
            continue;
        };
        let stores = stored(&windows::params(&series.def), levels);
        if stores.is_empty() || skip.contains(&u64::from(id)) {
            continue;
        }
        out.push(Writes {
            id,
            quarters: group.iter().map(|k| k.1).collect(),
            base: stores.iter().any(|l| Some(l.id) == finest),
            levels: stores,
        });
    }
    out
}

/// A fact read failing inside a streamed checkpoint, or the tree's write error.
struct Failed(String);

impl From<WriteError> for Failed {
    fn from(e: WriteError) -> Self {
        Failed(e.to_string())
    }
}

impl From<String> for Failed {
    fn from(e: String) -> Self {
        Failed(e)
    }
}

/// The current facts of one series with `t` in `[from, to]`, ascending, the latest position per `t`.
fn facts_of(
    r: &DurableReader,
    v: &View,
    plan: &crate::durable::read::source::Plan,
    series: &Series,
    from: i64,
    to: i64,
) -> Result<Vec<Fact>, String> {
    let mut rows: Vec<Stored> = Vec::new();
    each_row(r, v, plan, from, to, |s| rows.push(s)).map_err(|e| e.to_string())?;
    rows.sort_by_key(|s| (s.row.t, s.position));
    rows.dedup_by(|later, earlier| {
        let same = later.row.t == earlier.row.t;
        if same {
            std::mem::swap(later, earlier);
        }
        same
    });
    Ok(rows
        .iter()
        .map(|s| Fact {
            t: s.row.t,
            reading: windows::reading_of(series, s).map(|(_, v)| v),
            at: s.position,
        })
        .collect())
}

/// A series' node parameters by id, from the registry at `v`'s cut.
fn params_at(v: &View) -> impl Fn(u64) -> Option<kvik_tree::Params> + '_ {
    let registry = v.latest().registry();
    move |s| {
        let s = registry.get(u32::try_from(s).ok()?)?;
        Some(crate::fold::node_params(&windows::params(&s.def)))
    }
}
