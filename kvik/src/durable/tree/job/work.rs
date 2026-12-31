//! Paced tree work (tree-memory design sections 2 and 6, step 6): every task is stepped in units under a budget of
//! [`STEP_WORK`], then rests so that the job takes [`DUTY`] of a core; a clean shutdown abandons what does not fit
//! [`CLOSE_WORK`]. One task is in hand at a time: the start's scan, a checkpoint, or the maintenance at its cut.

use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use kvik_log::writer::Position as LogPos;
use kvik_log::writer::share::MOST_CHARGED;
use kvik_tree::set::{DAY, QUARTER};
use kvik_tree::write::{Checkpoint, Planned, SeriesAt};

use super::super::dirty::{Day, Key, Relisted, WORK_MAX, quarter_of};
use super::super::stretch::Scanning;
use super::day_pass::{self, DayPass};
use super::maintain::Phase;
use super::{Failed, Job, State, Writes, facts_of, writes};
use crate::durable::read::view::View;
use crate::durable::reader::DurableReader;
use crate::durable::reader::facts::plan;
use crate::durable::windows;
use crate::read::View as ReadView;
use crate::types::SeriesId;

/// Work per step before a task yields (design section 2).
pub(crate) const STEP_WORK: Duration = Duration::from_millis(25);
/// Quarter-hours of one series a checkpoint unit folds (Q-2652): a few hours, so that a unit stays near the budget
/// however many days of backlog the series has.
#[cfg_attr(test, allow(dead_code))]
pub(crate) const SERIES_PIECE: usize = 24;
/// Tree work at a clean shutdown, in total (design section 2, Q-2550).
pub(crate) const CLOSE_WORK: Duration = Duration::from_millis(250);
/// Share of a core, in percent, that the job takes while a task is in hand (design section 2: 25 ms, then 475 ms).
pub(crate) const DUTY: u32 = 5;
/// The duty once a task has been in hand for longer than an interval (design section 6, Q-2355).
pub(crate) const DUTY_BEHIND: u32 = 25;
/// The duty after a task that held its cut across steps failed, until a checkpoint succeeds (Q-2355).
pub(crate) const DUTY_RETRY: u32 = 50;
const _: () = assert!(DUTY < DUTY_BEHIND && DUTY_BEHIND < DUTY_RETRY);

/// Tree work allowed in any [`CAP_WINDOW`], whatever the duty: 1 % of a core, so that catch-up after a bulk load
/// stays inside the fan-out gate's margin of 1.5 points (Q-2641, Q-2650, Q-2691).
pub(crate) const CAP_WORK: Duration = Duration::from_millis(600);
/// The window [`CAP_WORK`] holds over.
pub(crate) const CAP_WINDOW: Duration = Duration::from_secs(60);

/// How long a step at `now` that may run `next` must wait so that the work of the steps begun in the last
/// [`CAP_WINDOW`], `recent` as `(start, work)` in start order, stays within [`CAP_WORK`]; `None` when it may run. A
/// step longer than the cap alone runs once nothing else is in the window.
pub(crate) fn capped(
    recent: &mut VecDeque<(Duration, Duration)>,
    now: Duration,
    next: Duration,
) -> Option<Duration> {
    while recent
        .front()
        .is_some_and(|&(at, _)| at.saturating_add(CAP_WINDOW) <= now)
    {
        recent.pop_front();
    }
    let mut held: Duration = recent.iter().map(|r| r.1).sum();
    for &(at, work) in recent.iter() {
        if held.saturating_add(next) <= CAP_WORK {
            break;
        }
        held -= work;
        if held.saturating_add(next) <= CAP_WORK || held.is_zero() {
            return Some(at.saturating_add(CAP_WINDOW).saturating_sub(now));
        }
    }
    None
}

/// The wait from a step's start to the next step, so that the step's `work` (at least [`STEP_WORK`]) is `duty`
/// percent of the time whatever its units' length (Q-2640).
pub(crate) fn rest(work: Duration, duty: u32) -> Duration {
    work.max(STEP_WORK) * 100 / duty.clamp(1, 100)
}

/// A reader's cut held across steps; ended when dropped.
pub(crate) struct Cut {
    pub(crate) r: Arc<DurableReader>,
    v: Option<Arc<View>>,
}

impl Cut {
    pub(crate) fn new(r: Arc<DurableReader>, v: Arc<View>) -> Self {
        Cut { r, v: Some(v) }
    }

    pub(crate) fn v(&self) -> &View {
        self.v.as_ref().expect("held until dropped")
    }
}

impl Drop for Cut {
    fn drop(&mut self) {
        if let Some(v) = self.v.take() {
            let _ = self.r.end(v);
        }
    }
}

/// A checkpoint in hand: the pairs taken at its cut, the series still to write, and the parts being written.
pub(crate) struct Ckpt {
    cut: Cut,
    synced: LogPos,
    keys: Vec<Key>,
    days: Vec<Day>,
    rebuild: BTreeSet<u32>,
    /// The files listed again whose spans are among the pairs.
    relisted: Vec<Relisted>,
    series: Vec<Writes>,
    next: usize,
    /// Where the series in hand stands (Q-2652).
    at: SeriesAt,
    /// The one-pass walk, which replaces `next` and `at` when the root's roll-ups close within a day.
    pass: Option<DayPass>,
    /// `None`: nothing to write at this cut (Q-2183).
    c: Option<Checkpoint>,
}

/// What a task is doing.
pub(crate) enum Task {
    Scan(Box<Scanning>),
    Checkpoint(Box<Ckpt>),
    Maintain(Box<(Cut, Phase)>),
}

/// The task in hand and what its steps have cost.
pub(crate) struct InHand {
    pub(crate) task: Task,
    /// The step that began it, on the monotonic clock.
    pub(crate) began: Duration,
    /// Steps it has run in.
    pub(crate) steps: u32,
    /// The longest unit it has run, which a stopping step does not start past [`CLOSE_WORK`] (M6); see
    /// [`InHand::ran`].
    pub(crate) unit: Duration,
    stopping: bool,
    #[cfg(feature = "unstable-tree-gauges")]
    gauge: super::super::gauge::Task,
}

impl InHand {
    pub(crate) fn new(task: Task, now: Duration, stopping: bool) -> Self {
        #[cfg(feature = "unstable-tree-gauges")]
        let what = match &task {
            Task::Scan(_) => "start",
            Task::Checkpoint(_) => "checkpoint",
            Task::Maintain(_) => "maintain",
        };
        InHand {
            task,
            began: now,
            steps: 0,
            unit: Duration::ZERO,
            stopping,
            #[cfg(feature = "unstable-tree-gauges")]
            gauge: super::super::gauge::Task::new(what, stopping),
        }
    }

    /// Takes in a unit that took `took`. One over [`MOST_CHARGED`] spans a jump of the clock and says nothing of the
    /// units to come (Q-13733).
    pub(crate) fn ran(&mut self, took: Duration) {
        if took <= MOST_CHARGED {
            self.unit = self.unit.max(took);
        }
    }

    /// Marks the task as given up, for the gauge's line.
    pub(crate) fn abandon(self) {
        #[cfg(feature = "unstable-tree-gauges")]
        {
            let mut s = self;
            s.gauge.rename("left");
        }
        #[cfg(not(feature = "unstable-tree-gauges"))]
        drop(self);
    }
}

/// What one unit of a task did.
pub(crate) enum Unit {
    More,
    Done,
    /// It published nothing: a loss was found, or a lost region read whole or lost again, since it met the losses, so the
    /// next checkpoint meets them anew (Q-13773).
    Stale,
}

/// A step's budget on the work clock.
pub(crate) struct Budget {
    from: Duration,
    limit: Duration,
}

impl Budget {
    pub(crate) fn new(from: Duration, limit: Duration) -> Self {
        Budget { from, limit }
    }

    pub(crate) fn spent(&self, at: Duration) -> Duration {
        at.saturating_sub(self.from)
    }

    /// Whether a step may start another unit: an interval step until its budget is used (M6: past it by at most the
    /// unit in hand), a stopping step only if a unit as long as the longest so far still ends within it.
    pub(crate) fn admits(&self, at: Duration, unit: Duration, stopping: bool) -> bool {
        let spent = self.spent(at);
        if stopping {
            spent.saturating_add(unit) <= self.limit
        } else {
            spent < self.limit
        }
    }
}

/// The quarter-hours a checkpoint recomputes: its pairs and every quarter-hour of its days, ascending, each once.
pub(crate) fn day_plan(keys: &[Key], days: &[Day]) -> Vec<Key> {
    let mut out: Vec<Key> = keys.to_vec();
    for &(s, d) in days {
        out.extend(
            (0..DAY / QUARTER)
                .filter_map(|i| d.checked_add(i * QUARTER))
                .filter(|&q| quarter_of(q) == Some(q))
                .map(|q| (s, q)),
        );
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// The most log items a stopping step's reader may have to read to reach the mark (Q-2580): a refresh reads every
/// item since the last, at about 0.2 µs each, which no unit bound sees before it ends.
pub(crate) const STOP_READ: u64 = 100_000;

/// Whether a view at `at` reaches `mark` by reading at most [`STOP_READ`] items.
pub(crate) fn near(at: LogPos, mark: LogPos) -> bool {
    at.generation == mark.generation && mark.sequence.saturating_sub(at.sequence) <= STOP_READ
}

impl Job {
    /// The clock a step's work is measured on: monotonic, or in tests the count of units (M6).
    pub(crate) fn work_now(&self) -> Duration {
        // Tests move the manual clock by minutes under a running step; their work is counted in units only.
        #[cfg(test)]
        return crate::durable::lock(&self.units).map_or(Duration::ZERO, |(spent, _)| spent);
        #[cfg(not(test))]
        Duration::from_nanos(self.env.clock.monotonic().0)
    }

    /// One unit of work done, for the tests' work clock.
    pub(crate) fn unit_done(&self) {
        #[cfg(test)]
        if let Some((spent, each)) = crate::durable::lock(&self.units).as_mut() {
            *spent += *each;
        }
    }

    /// Takes a cut and the dirty pairs at it, and begins a checkpoint of them (7.1b section 5 steps 1 to 3); `None`
    /// at a stop with no reader open, or one more than [`STOP_READ`] items short of the mark (Q-1950, Q-2580).
    pub(super) fn begin_checkpoint(
        &self,
        st: &mut State,
        synced: LogPos,
        now: Duration,
        stopping: bool,
    ) -> Result<Option<Ckpt>, String> {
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
        if stopping && !r.current().is_some_and(|v| near(v.cut().durable, synced)) {
            return Ok(None);
        }
        // The series over the work bound are escalated before K, so K is held back by at most WORK_MAX;
        // marks made between here and `take` are taken unbounded, one snapshot's commits at most.
        self.dirty.bound_work(WORK_MAX);
        // Before the cut: it may hold facts of a loss found after it, which the discard below then leaves unanswered.
        let found = (self.latch.found_ranges(), self.latch.reads_doubted());
        let v = r.snapshot().map_err(|e| format!("tree cut: {e}"))?;
        let cut = Cut::new(r, v);
        #[cfg(test)]
        crate::durable::pause::at(&self.dir, crate::durable::pause::Point::TreeCut);
        let k = cut.v().cut().durable;
        let synced = match self.marks.get() {
            // Section 5 step 2: the root names K only once the mark on stable storage does (Q-2180).
            Some(w) if !stopping && k > synced => {
                w.sync_mark().map_err(|e| format!("tree mark sync: {e}"))?
            }
            _ => synced,
        };
        if cut.v().cut().stamp != self.id.reset {
            return Err("the mark was reset since the start".into());
        }
        let relisted = {
            let v = cut.v();
            self.dirty
                .mark_relisted(v.latest().registry(), k, v.cut().epoch)
        };
        if !relisted.is_empty() {
            self.dirty.bound_work(WORK_MAX);
        }
        // K is taken before the set: every fact at or below it was marked before it was offered.
        let (keys, days, rebuild) = self.dirty.take();
        let quarters = day_plan(&keys, &days);
        self.fits(quarters.len())?;
        #[cfg(feature = "unstable-tree-gauges")]
        super::super::gauge::pairs(quarters.len());
        let wall = self.env.clock.wall().0;
        let discarded = self.meet_losses(st, cut.v(), found, now)?;
        // Q-2651: a walk outlives a checkpoint only if the facts it read or found absent are unchanged at the new K.
        if discarded
            || !rebuild.is_empty()
            || st
                .fill
                .as_ref()
                .is_some_and(|f| quarters.iter().any(|&(_, q)| f.touched_by(q)))
        {
            st.fill = None;
        }
        let files = st.files.as_mut().expect("started");
        let root = files.root();
        let mut ck = Ckpt {
            cut,
            synced,
            keys,
            days,
            rebuild,
            relisted,
            series: Vec::new(),
            next: 0,
            at: SeriesAt::default(),
            pass: None,
            c: None,
        };
        if !discarded && quarters.is_empty() && ck.rebuild.is_empty() && k == root.checkpoint {
            return Ok(Some(ck));
        }
        let mut skip: BTreeSet<u64> = ck.rebuild.iter().map(|&s| u64::from(s)).collect();
        skip.extend(
            root.floors
                .iter()
                .filter(|f| f.rebuilding)
                .map(|f| f.series),
        );
        let levels = root.levels.clone();
        ck.series = writes(ck.cut.v(), &quarters, &skip, &levels);
        let planned: Vec<Planned> = ck
            .series
            .iter()
            .flat_map(|w| w.quarters.iter().map(|&q| (u64::from(w.id), q, w.base)))
            .collect();
        let c = files
            .begin_checkpoint(k, ck.synced, &planned, wall)
            .map_err(|e| e.to_string())?;
        if self.one_pass() && c.days_close_blocks() {
            ck.pass = Some(DayPass::new(&ck.series, self.group_memory()));
        }
        ck.c = Some(c);
        Ok(Some(ck))
    }

    /// Writes the checkpoint's next series, or publishes it once every series is written.
    fn checkpoint_unit(
        &self,
        st: &mut State,
        ck: &mut Ckpt,
        now: Duration,
    ) -> Result<Unit, String> {
        let files = st.files.as_mut().expect("started");
        let k = ck.cut.v().cut().durable;
        let Some(c) = ck.c.as_mut() else {
            // Q-2183: nothing to write and K unchanged publishes no root.
            files.remove_retired(now);
            self.dirty.relist_done(&ck.relisted);
            return Ok(Unit::Done);
        };
        if let Some(pass) = ck.pass.as_mut().filter(|p| !p.done()) {
            let (r, v) = (&*ck.cut.r, ck.cut.v());
            day_pass::unit(pass, c, files, r, v, &ck.series, self.series_piece())?;
            return Ok(Unit::More);
        }
        if let Some(w) = ck.series.get(ck.next).filter(|_| ck.pass.is_none()) {
            let (r, v) = (&*ck.cut.r, ck.cut.v());
            let s = v
                .latest()
                .registry()
                .get(w.id)
                .ok_or("a dirty series left the registry")?;
            let np = crate::fold::node_params(&windows::params(&s.def));
            let plan =
                plan(r, v, &[SeriesId(w.id)], ReadView::Current).map_err(|e| e.to_string())?;
            let done = c
                .write_series_piece::<Failed>(
                    files,
                    u64::from(w.id),
                    &np,
                    &w.levels,
                    &w.quarters,
                    &mut ck.at,
                    self.series_piece(),
                    |a, b| Ok(facts_of(r, v, &plan, s, a, b - 1)?),
                )
                .map_err(|e| e.0)?;
            if done {
                ck.next += 1;
                ck.at = SeriesAt::default();
            }
            return Ok(Unit::More);
        }
        #[cfg(test)]
        {
            st.work_high = c.high_water();
        }
        if self.moved(st.met.as_ref(), ck.cut.v()) {
            return Ok(Unit::Stale);
        }
        let c = ck.c.take().expect("checked above");
        let rebuilding: BTreeSet<u64> = ck.rebuild.iter().map(|&s| u64::from(s)).collect();
        let damaged = files
            .finish_checkpoint(c, &rebuilding, now)
            .map_err(|e| e.to_string())?;
        // Q-2111: the stale spans over a damaged part are rebuilt by the repair this cut's maintenance runs.
        if !damaged.is_empty() {
            st.scrub_due = None;
        }
        self.dirty
            .checkpointed((&ck.keys, &ck.days, &ck.rebuild), k, files.root());
        self.dirty.relist_done(&ck.relisted);
        Ok(Unit::Done)
    }

    /// One unit of the task in hand; on `Done` the task that follows it, if any, is put in hand.
    pub(super) fn unit(
        &self,
        st: &mut State,
        h: &mut InHand,
        now: Duration,
    ) -> Result<Unit, String> {
        #[cfg(test)]
        if matches!(h.task, Task::Scan(_)) && self.fail_scans.load(Relaxed) > 0 {
            self.fail_scans.fetch_sub(1, Relaxed);
            return Err("tree start: a failed piece".into());
        }
        #[cfg(feature = "unstable-tree-gauges")]
        let gauged = (
            std::time::Instant::now(),
            match &h.task {
                Task::Scan(_) => "scan",
                Task::Checkpoint(_) => "series",
                Task::Maintain(m) => match m.1 {
                    Phase::Floors => "floors",
                    Phase::Repair => "repair",
                    Phase::Backfill => "backfill",
                    Phase::Merge => "merge",
                },
            },
        );
        let out = match &mut h.task {
            Task::Scan(s) => {
                let piece = s.piece();
                #[cfg(test)]
                let piece = super::pace::released_at_piece(piece);
                match piece {
                    Ok(true) => Unit::More,
                    Ok(false) => Unit::Done,
                    Err(e) if super::pace::released(&e) => {
                        self.discard_released(st, now)?;
                        return Ok(Unit::Done);
                    }
                    Err(e) => return Err(format!("tree start: {e}")),
                }
            }
            Task::Checkpoint(ck) => self.checkpoint_unit(st, ck, now)?,
            Task::Maintain(m) => {
                let (cut, phase) = &mut **m;
                self.maintain_unit(st, &cut.r, cut.v(), phase, now)?
            }
        };
        #[cfg(feature = "unstable-tree-gauges")]
        super::super::gauge::unit(gauged.1, gauged.0.elapsed());
        self.unit_done();
        Ok(out)
    }

    /// The share of a core the job takes now (Q-2355).
    pub(super) fn duty(&self, st: &State, now: Duration) -> u32 {
        if st.hot {
            DUTY_RETRY
        } else if st
            .task
            .as_ref()
            .is_some_and(|h| now.saturating_sub(h.began) > self.interval)
        {
            DUTY_BEHIND
        } else {
            DUTY
        }
    }

    /// Gives the dirty set the files' root, if it is serving one (Q-12932).
    pub(super) fn show_root(&self, st: &State) {
        if let Some(f) = &st.files {
            self.dirty.root_moved(f.root());
        }
    }

    /// Ends the task in hand after its last unit: a scan fills the dirty set and makes the first checkpoint due
    /// (Q-2521), a checkpoint hands its cut to the maintenance unless it ran at a stop.
    pub(super) fn ended(&self, st: &mut State, h: InHand, now: Duration) -> Option<InHand> {
        let InHand { task, stopping, .. } = h;
        match task {
            Task::Scan(s) => {
                let s = s.finish();
                #[cfg(feature = "unstable-tree-gauges")]
                super::super::gauge::pairs(s.keys.len());
                if !s.keys.is_empty() || !s.series.is_empty() {
                    st.due = Some(now);
                }
                self.dirty.fill(&s.keys, &s.series);
                self.dirty
                    .serve_from(st.files.as_ref().expect("started").root());
                None
            }
            Task::Checkpoint(ck) => {
                st.last_ok = Some(now);
                self.arm_wake(ck.cut.v().cut().durable);
                st.failed = None;
                st.hot = false;
                st.due = Some(now + self.until_due());
                (!stopping).then(|| {
                    let Ckpt { cut, .. } = *ck;
                    InHand::new(Task::Maintain(Box::new((cut, Phase::Floors))), now, false)
                })
            }
            Task::Maintain(_) => None,
        }
    }

    /// The task in hand failed: dropped with its temporary files, tried again after [`super::RETRY`], and at a higher
    /// duty if it had held its cut across steps (Q-2355).
    pub(super) fn failed(&self, st: &mut State, h: InHand, e: String, now: Duration) {
        if h.steps > 1 {
            st.hot = true;
        }
        if matches!(h.task, Task::Scan(_)) {
            st.files = None;
            st.merge = None;
            st.fill = None;
        }
        h.abandon();
        st.failed = Some(e);
        st.due = Some(now + super::RETRY);
    }
}
