//! The checkpoint job (design 7.1b section 5), stepped on `kvik-maint`: at its first step it starts the tree's files
//! and refills the dirty set from the log above K; then every interval, and at a clean shutdown, it brings each dirty
//! quarter-hour up to a K taken from a cut, writes a delta part and a root, and clears what it covered. Outside a
//! shutdown, at the same cut, it then closes open floors, rebuilds what the scrub found damaged, backfills and runs
//! the merges due (`maintain`).

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use kvik_log::manifest::LostRange;
use kvik_log::writer::share::MOST_CHARGED;
use kvik_log::writer::{Position as LogPos, Watch};
use kvik_model::summary::Params;
use kvik_tree::Level;
use kvik_tree::set::{DAY, Policy, QUARTER, cover_levels};
use kvik_tree::write::{Fact, Identity, Merge, Opening, TreeFiles, WriteError, folded_levels};

use super::dirty::{Dirty, Key};
use super::read::{STRETCH_MAX, past_stretch};
use super::stretch::Scanning;
use crate::durable::index::{Stored, log_pos};
use crate::durable::loss::Latch;
use crate::durable::read::source::each_row;
use crate::durable::read::view::View;
use crate::durable::reader::DurableReader;
use crate::durable::registry::Series;
use crate::durable::{lock, windows};
use crate::env::Env;

mod day_pass;
mod fill;
mod maintain;
pub(crate) mod pace;
mod settle;
mod work;

use work::{Budget, InHand, Task, Unit};

/// The checkpoint interval (Q-1423): taken this long after each quarter-hour of wall time.
pub(crate) const INTERVAL: Duration = Duration::from_secs(15 * 60);
const AFTER_QUARTER: Duration = Duration::from_secs(20);
/// How soon a failed job is tried again.
pub(crate) const RETRY: Duration = Duration::from_secs(60);
/// `tree_behind` once no checkpoint has succeeded for this many intervals (section 6 The stretch).
const BEHIND_AFTER: u32 = 3;
/// The merge planner's settings: a day's late window (Q-2061) and `tree.minute_keep` (Q-1420).
pub(crate) const POLICY: Policy = Policy {
    late_window: DAY,
    minute_keep: 35 * DAY,
};
/// How often the scrub reads every live part (section 7); also at the first step after a start.
const SCRUB: Duration = Duration::from_secs(86_400);
#[cfg(test)]
pub(crate) use fill::latest_t;
#[cfg(test)]
pub(crate) use settle::PACED_WAIT;
pub(crate) use settle::Unsettled;
#[cfg(test)]
pub(crate) use work::day_plan;
#[cfg(test)]
pub(crate) use work::{
    CAP_WINDOW, CAP_WORK, DUTY, DUTY_BEHIND, DUTY_RETRY, STOP_READ, capped, near, rest as rest_at,
};
pub(crate) use work::{CLOSE_WORK, STEP_WORK};

#[cfg(test)]
thread_local! {
    /// The unit cost a job created on this thread starts with, before the maintenance thread first steps it.
    pub(crate) static UNITS_AT_OPEN: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
    /// How many pieces of its start's scan a job created on this thread fails.
    pub(crate) static FAIL_SCANS_AT_OPEN: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Whether a job created on this thread is stepped only by its test, `kvik-maint` giving it only the stop (Q-2880).
    pub(crate) static HAND_STEPPED_AT_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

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
    reset_after: Option<kvik_tree::write::PriorReset>,
    fresh: bool,
    dirty: Arc<Dirty>,
    disk_critical: u64,
    readers: OnceLock<Readers>,
    marks: OnceLock<Watch>,
    interval: Duration,
    stretch_max: u64,
    state: Mutex<State>,
    /// What `behind` reads, copied from `state` after each step and settle batch so that a health call never waits on
    /// the state lock a settle holds (Q-3550).
    health: Mutex<Health>,
    /// The ends of the newest segments sealed by this process ([`pace`]); under its own lock, not
    /// `state`'s, which a settle holds for long.
    seals: Mutex<BTreeSet<LogPos>>,
    /// A `settle` in progress and its waiters (Q-3450).
    settle: settle::Settle,
    /// The tests' work clock (M6): time spent so far and the cost of each unit.
    #[cfg(test)]
    units: Mutex<Option<(Duration, Duration)>>,
    /// Scan pieces still to fail, for tests.
    #[cfg(test)]
    fail_scans: std::sync::atomic::AtomicU32,
    /// Quarter-hours a checkpoint unit folds of one series; whole series unless a test sets it.
    #[cfg(test)]
    piece: std::sync::atomic::AtomicUsize,
    /// Checkpoints read series by series, for tests that compare the one-pass walk with it.
    #[cfg(test)]
    per_series: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    hand: bool,
    /// The memory a checkpoint's walk may hold, for tests that shrink it.
    #[cfg(test)]
    work_memory: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
thread_local! {
    /// Set by tests: the `STRETCH_MAX` of a job a store opened on this thread starts with.
    pub(crate) static STRETCH_MAX_AT_OPEN: std::cell::Cell<u64> = const { std::cell::Cell::new(STRETCH_MAX) };
}

#[cfg(not(test))]
fn stretch_max() -> u64 {
    STRETCH_MAX
}

#[cfg(test)]
fn stretch_max() -> u64 {
    STRETCH_MAX_AT_OPEN.get()
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Job").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Health {
    failed: Option<String>,
    first_step: Option<Duration>,
    last_step: Duration,
    last_ok: Option<Duration>,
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
    /// The last checkpoint's work high-water mark (design tree-memory section 5, work bound); the oversize report
    /// that reads it is Q-2591's.
    #[cfg(test)]
    work_high: usize,
    /// The task in hand (design tree-memory section 6).
    task: Option<InHand>,
    /// A merge in hand, kept while a due checkpoint drops its maintenance pass (Q-2631).
    merge: Option<Merge>,
    /// A backfill walk in hand, kept across checkpoints that do not touch it (Q-2651).
    fill: Option<fill::Fill>,
    /// No work before this, after a step that used its budget.
    rest_until: Option<Duration>,
    /// The interval steps begun in the last [`work::CAP_WINDOW`] that did work, as `(start, work)` (Q-2650).
    recent: VecDeque<(Duration, Duration)>,
    /// A task that held its cut across steps failed and no checkpoint has succeeded since (Q-2355).
    hot: bool,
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
    /// The log start's reset (`DirectoryStart::reset_after` and `prior_stamp`).
    pub(crate) reset_after: Option<kvik_tree::write::PriorReset>,
    /// The store held no series when it opened.
    pub(crate) fresh: bool,
    pub(crate) dirty: Arc<Dirty>,
    /// The store's critical disk mark, in bytes.
    pub(crate) disk_critical: u64,
}

impl Job {
    pub(crate) fn new(p: Parts) -> Self {
        Job {
            dir: p.dir,
            env: p.env,
            latch: p.latch,
            recorded: p.recorded,
            id: p.id,
            reset_after: p.reset_after,
            fresh: p.fresh,
            dirty: p.dirty,
            disk_critical: p.disk_critical,
            readers: OnceLock::new(),
            marks: OnceLock::new(),
            interval: INTERVAL,
            stretch_max: stretch_max(),
            state: Mutex::new(State::default()),
            health: Mutex::new(Health::default()),
            seals: Mutex::default(),
            settle: settle::Settle::default(),
            #[cfg(test)]
            units: Mutex::new(UNITS_AT_OPEN.get().map(|e| (Duration::ZERO, e))),
            #[cfg(test)]
            fail_scans: FAIL_SCANS_AT_OPEN.get().into(),
            #[cfg(test)]
            piece: usize::MAX.into(),
            #[cfg(test)]
            per_series: false.into(),
            #[cfg(test)]
            hand: HAND_STEPPED_AT_OPEN.get(),
            #[cfg(test)]
            work_memory: kvik_tree::write::WORK_MEMORY.into(),
        }
    }

    /// One step on `kvik-maint` with the mark synced through `synced`; returns how long until the next is due.
    pub(crate) fn step(&self, synced: LogPos, now: Duration, stopping: bool) -> Option<Duration> {
        if !stopping && self.settle.running() {
            return Some(settle::PACED_WAIT);
        }
        self.step_in(&mut lock(&self.state), synced, now, stopping)
    }

    /// The backfill walk's probe window, series probed in it and `from`, while it probes.
    #[cfg(test)]
    pub(crate) fn probed(&self) -> Option<(i64, usize, i64)> {
        lock(&self.state).fill.as_ref().and_then(|f| f.probed())
    }

    /// A test's first interval step, unless the maintenance thread has started the files: checked and stepped under
    /// one lock, as a step at the test's far later time makes a checkpoint due at once.
    #[cfg(test)]
    pub(crate) fn step_unstarted(&self, synced: LogPos, now: Duration) {
        let mut st = lock(&self.state);
        if st.files.is_none() {
            self.step_in(&mut st, synced, now, false);
        }
    }

    fn step_in(
        &self,
        st: &mut State,
        synced: LogPos,
        now: Duration,
        stopping: bool,
    ) -> Option<Duration> {
        let out = self.step_body(st, synced, now, stopping);
        self.publish(st);
        out
    }

    /// Copies what `behind` reads out of `st`.
    fn publish(&self, st: &State) {
        let mut h = lock(&self.health);
        h.failed.clone_from(&st.failed);
        h.first_step = st.first_step;
        h.last_step = st.last_step;
        h.last_ok = st.last_ok;
    }

    fn step_body(
        &self,
        st: &mut State,
        synced: LogPos,
        now: Duration,
        stopping: bool,
    ) -> Option<Duration> {
        st.first_step.get_or_insert(now);
        st.last_step = now;
        #[cfg(test)]
        {
            st.stepped_wall = self.env.clock.wall().0;
        }
        if stopping {
            st.merge = None;
            st.fill = None;
            self.stop(st, synced, now);
            return None;
        }
        if let Some(r) = st.rest_until.take().filter(|&r| r > now) {
            st.rest_until = Some(r);
            return Some(r - now);
        }
        if self.started_in(st, synced, now).is_err() {
            return Some(RETRY);
        }
        self.due_by_stretch(st, synced, now);
        if self.dirty.take_relist_due() {
            st.due = Some(now);
        }
        let works = st.task.is_some() || st.due.is_some_and(|d| d <= now);
        let next = STEP_WORK + st.task.as_ref().map_or(Duration::ZERO, |h| h.unit);
        if works && let Some(wait) = work::capped(&mut st.recent, now, next) {
            st.rest_until = Some(now + wait);
            return Some(wait);
        }
        let budget = Budget::new(self.work_now(), STEP_WORK);
        loop {
            let due = st.due.is_some_and(|d| d <= now);
            if due
                && st
                    .task
                    .as_ref()
                    .is_some_and(|h| matches!(h.task, Task::Maintain(_)))
            {
                // M8: a maintenance pass plans each unit from the root, so dropping it loses nothing published.
                st.task = None;
            }
            if st.task.is_none() {
                if !due {
                    break;
                }
                // Q-2830: `kvik-maint` can step the job before the open has given it the reader (and, before that,
                // the mark's watch); the checkpoint waits, as after a failure, but none is reported.
                if self.readers.get().is_none() {
                    st.due = Some(now + RETRY);
                    break;
                }
                match self.begin_checkpoint(st, synced, now, false) {
                    Ok(ck) => {
                        let ck = ck.expect("an interval step opens the reader");
                        st.task = Some(InHand::new(Task::Checkpoint(Box::new(ck)), now, false));
                        self.unit_done();
                    }
                    Err(e) => {
                        st.failed = Some(e);
                        st.due = Some(now + RETRY);
                        break;
                    }
                }
            } else if !self.run_unit(st, now) {
                break;
            }
            if !budget.admits(self.work_now(), Duration::ZERO, false) {
                break;
            }
        }
        let spent = budget.spent(self.work_now()).min(MOST_CHARGED);
        if !spent.is_zero() {
            st.recent.push_back((now, spent));
        }
        match &mut st.task {
            Some(h) => {
                h.steps += 1;
                let rest = work::rest(spent, self.duty(st, now));
                st.rest_until = Some(now + rest);
                Some(rest)
            }
            None => st.due.map(|d| d.saturating_sub(now)),
        }
    }

    /// Runs one unit of the task in hand; false when it failed.
    fn run_unit(&self, st: &mut State, now: Duration) -> bool {
        let mut h = st.task.take().expect("a task in hand");
        let t0 = self.work_now();
        let out = self.unit(st, &mut h, now);
        h.ran(self.work_now().saturating_sub(t0));
        match out {
            Ok(Unit::More) => {
                st.task = Some(h);
                true
            }
            Ok(Unit::Done) => {
                st.task = self.ended(st, h, now);
                true
            }
            Err(e) => {
                self.failed(st, h, e, now);
                false
            }
        }
    }

    /// The stopping step (design section 6 Clean shutdown): no task is started but a checkpoint on a reader already
    /// open (Q-1950, Q-2550); a checkpoint, in hand or so started, is finished only if its units fit [`CLOSE_WORK`],
    /// and anything else in hand is abandoned with its temporary files.
    fn stop(&self, st: &mut State, synced: LogPos, now: Duration) {
        if st.files.is_none() {
            return;
        }
        let budget = Budget::new(self.work_now(), CLOSE_WORK);
        let mut h = match st.task.take() {
            Some(h) if matches!(h.task, Task::Checkpoint(_)) => h,
            other => {
                // A checkpoint before the start's scan has ended would name a K the dirty set does not reach (T1).
                if let Some(h) = other {
                    let scanning = matches!(h.task, Task::Scan(_));
                    h.abandon();
                    if scanning {
                        return;
                    }
                }
                if !self.reader_open() {
                    return;
                }
                let ck = match self.begin_checkpoint(st, synced, now, true) {
                    Ok(Some(ck)) => ck,
                    Ok(None) => return,
                    Err(e) => {
                        st.failed = Some(e);
                        return;
                    }
                };
                self.unit_done();
                let mut h = InHand::new(Task::Checkpoint(Box::new(ck)), now, true);
                h.unit = budget.spent(self.work_now());
                h
            }
        };
        loop {
            if !budget.admits(self.work_now(), h.unit, true) {
                h.abandon();
                return;
            }
            let t0 = self.work_now();
            let out = self.unit(st, &mut h, now);
            h.ran(self.work_now().saturating_sub(t0));
            match out {
                Ok(Unit::More) => {}
                Ok(Unit::Done) => {
                    let _ = self.ended(st, h, now);
                    return;
                }
                Err(e) => {
                    h.abandon();
                    st.failed = Some(e);
                    return;
                }
            }
        }
    }

    /// `tree_behind` (section 6): the cause of the last failed job, or how long no checkpoint has succeeded once that
    /// is longer than [`BEHIND_AFTER`] intervals, as of the last step.
    pub(crate) fn behind(&self) -> Option<String> {
        let st = lock(&self.health);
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

    /// Measures the job's work in units of `each` instead of on the monotonic clock (M6); `None` restores it.
    #[cfg(test)]
    pub(crate) fn unit_cost(&self, each: Option<Duration>) {
        *lock(&self.units) = each.map(|e| (Duration::ZERO, e));
    }

    /// Sets the quarter-hours a checkpoint unit folds of one series.
    #[cfg(test)]
    pub(crate) fn set_series_piece(&self, n: usize) {
        self.piece.store(n, std::sync::atomic::Ordering::Relaxed);
    }

    /// Makes checkpoints read series by series instead of in one pass.
    #[cfg(test)]
    pub(crate) fn set_per_series(&self, on: bool) {
        self.per_series
            .store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Sets the memory a checkpoint's walk may hold.
    #[cfg(test)]
    pub(crate) fn set_work_memory(&self, bytes: usize) {
        self.work_memory
            .store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// What the folded day of one group of the one-pass walk may hold: half the work memory, the rest left to the
    /// open parts (Q-3505).
    #[cfg(test)]
    pub(crate) fn group_memory(&self) -> usize {
        self.work_memory.load(std::sync::atomic::Ordering::Relaxed) / 2
    }

    #[cfg(not(test))]
    pub(crate) fn group_memory(&self) -> usize {
        kvik_tree::write::WORK_MEMORY / 2
    }

    fn one_pass(&self) -> bool {
        #[cfg(test)]
        return !self.per_series.load(std::sync::atomic::Ordering::Relaxed);
        #[cfg(not(test))]
        true
    }

    fn series_piece(&self) -> usize {
        #[cfg(test)]
        return self.piece.load(std::sync::atomic::Ordering::Relaxed);
        #[cfg(not(test))]
        work::SERIES_PIECE
    }

    /// Whether only the test steps this job before its stop (Q-2880).
    #[cfg(test)]
    pub(crate) fn hand_stepped(&self) -> bool {
        self.hand
    }

    /// Whether the tree's files are started.
    #[cfg(test)]
    pub(crate) fn started(&self) -> bool {
        lock(&self.state).files.is_some()
    }

    /// The tests' work clock now.
    #[cfg(test)]
    pub(crate) fn units_spent(&self) -> Duration {
        lock(&self.units).map_or(Duration::ZERO, |(spent, _)| spent)
    }

    /// Whether a merge is in hand (Q-2631).
    #[cfg(test)]
    pub(crate) fn merging(&self) -> bool {
        lock(&self.state).merge.is_some()
    }

    /// The kind of task in hand.
    #[cfg(test)]
    pub(crate) fn in_hand(&self) -> Option<&'static str> {
        lock(&self.state).task.as_ref().map(|h| match h.task {
            Task::Scan(_) => "scan",
            Task::Checkpoint(_) => "checkpoint",
            Task::Maintain(_) => "maintain",
        })
    }

    /// The last checkpoint's work high-water mark (design tree-memory section 5, work bound).
    #[cfg(test)]
    pub(crate) fn work_high(&self) -> usize {
        lock(&self.state).work_high
    }

    /// Gives the job the log's wake for its step (A2.3 (f)).
    pub(crate) fn wake_with(&self, w: kvik_log::writer::MaintWake) {
        self.dirty.wake_with(w);
    }

    /// Wakes the commit path has asked for.
    #[cfg(test)]
    pub(crate) fn woken(&self) -> u64 {
        self.dirty.woken()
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

    /// Starts the tree's files unless started, with the start's scan put in hand; a failure is recorded as the job's.
    fn started_in(&self, st: &mut State, synced: LogPos, now: Duration) -> Result<(), String> {
        if st.files.is_some() {
            return Ok(());
        }
        match self.start(st, synced, now) {
            Ok(scan) => {
                st.failed = None;
                st.due = Some(now + self.until_due());
                st.task = scan.map(|s| InHand::new(Task::Scan(Box::new(s)), now, false));
                Ok(())
            }
            Err(e) => {
                // Files whose scan or discard failed are not started: the stopping step would checkpoint them (T1).
                st.files = None;
                st.failed = Some(e.clone());
                Err(e)
            }
        }
    }

    /// Discards the started tree because the log above K was released (A2.3 (e)).
    fn discard_released(&self, st: &mut State, now: Duration) -> Result<(), String> {
        let answered = self.found_ranges();
        let files = st.files.as_mut().expect("started");
        files
            .discard(self.env.clock.wall().0, now)
            .map_err(|e| format!("tree start: {e}"))?;
        st.answered = answered;
        self.arm_wake(files.root().checkpoint);
        Ok(())
    }

    /// Starts the tree's files; returns the scan of `(K, mark]` to run when the root continues or the store is new.
    fn start(
        &self,
        st: &mut State,
        synced: LogPos,
        now: Duration,
    ) -> Result<Option<Scanning>, String> {
        let released = super::stretch::ever_released(&self.dir, &self.env, &self.id.store_id);
        let at = Opening {
            released: released.map_err(|e| format!("tree start: {e}"))?,
            mark: synced,
            fresh: self.fresh,
            wall: self.env.clock.wall().0,
            now,
            reset_after: self.reset_after,
            lost: &self.recorded,
        };
        let far = |k: LogPos| past_stretch(synced, k, self.scan_max());
        let (files, report) = TreeFiles::start(self.env.fs.clone(), &self.dir, self.id, at, |k| {
            self.lost_below(k, &[]) || far(k)
        })
        .map_err(|e| format!("tree start: {e}"))?;
        if report.discarded {
            st.answered = self.found_ranges();
        }
        let k = files.root().checkpoint;
        st.files = Some(files);
        self.arm_wake(k);
        // Q-2181: a store with facts and no root covers nothing, so nothing below the mark needs marking. Design
        // tree-memory section 11: nor does a root discarded past `SCAN_MAX`.
        let stale = report.discarded && far(k);
        if (report.continued.is_some() && !stale) || self.fresh {
            let opened = Scanning::open(&self.dir, &self.env, k, synced);
            #[cfg(test)]
            let opened = pace::released_at_scan(opened);
            return match opened {
                Err(e) if pace::released(&e) && report.discarded => Ok(None),
                Err(e) if pace::released(&e) => {
                    self.discard_released(st, now)?;
                    Ok(None)
                }
                r => r.map_err(|e| format!("tree start: {e}")),
            };
        }
        Ok(None)
    }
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
    Ok(facts_from(series, rows))
}

/// One series' rows as its current facts: ascending, the latest position per `t`.
fn facts_from(series: &Series, mut rows: Vec<Stored>) -> Vec<Fact> {
    rows.sort_by_key(|s| (s.row.t, s.position));
    rows.dedup_by(|later, earlier| {
        let same = later.row.t == earlier.row.t;
        if same {
            std::mem::swap(later, earlier);
        }
        same
    });
    rows.iter()
        .map(|s| Fact {
            t: s.row.t,
            reading: windows::reading_of(series, s).map(|(_, v)| v),
            at: s.position,
        })
        .collect()
}

/// A series' node parameters by id, from the registry at `v`'s cut.
fn params_at(v: &View) -> impl Fn(u64) -> Option<kvik_tree::Params> + '_ {
    let registry = v.latest().registry();
    move |s| {
        let s = registry.get(u32::try_from(s).ok()?)?;
        Some(crate::fold::node_params(&windows::params(&s.def)))
    }
}
