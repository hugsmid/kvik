//! The chunk job (chunk track design 4.1 C1c1): one `Background` in the store's single slot that lists sealed
//! segments, then plans a run, steps it, publishes and settles it, again while a listed segment waits. Nothing reads
//! chunks and nothing is removed, so with the job on the store only grows.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_files::catalogue::Catalogue;
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_files::release::Evidence;
use kvik_log::fs::Fs;
use kvik_log::lease::LeaseTable;
use kvik_log::setaside::SetAside;
use kvik_log::writer::Clock;

use crate::durable::release_executor::Releaser;
use kvik_log::writer::share::{Background, Next, ShareConfig};

use super::super::lock;

use super::super::manifest::listing::{Handle, Lister};
use super::super::manifest::{Busy, DriveError};
use super::super::release::{DeviceReadBack, Started};
use super::merge::SIZE_CAP;
use super::merge_plan::{Upper, live, next_due, next_merge, weeks_merged};
use super::plan::{Plan, next_run};
use super::run::OwnedInput;
use super::task::RunTask;
use super::{Output, Stall};

/// The grace period on the monotonic clock after a start (spec §7 Release, 6.1 item 5).
pub(crate) const GRACE: Duration = Duration::from_secs(3_600);

/// A failed run or publish is planned again after this long, or at the next newly listed segment.
pub(crate) const RETRY: Duration = Duration::from_secs(60);

/// The job's settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    /// `compaction.enabled`: runs are planned; listing goes on either way.
    pub(crate) enabled: bool,
    /// `compaction.run_bytes`: a run takes listed segments until their bytes reach this.
    pub(crate) run_bytes: u64,
    /// `maintenance.memory`.
    pub(crate) memory: u64,
    /// The manifest holds runs in this process (design 4.1 C1a).
    pub(crate) held: bool,
    /// `limits.disk_critical`.
    pub(crate) disk_critical: u64,
    /// `limits.disk_low`: its fraction in per cent, and its bytes.
    pub(crate) disk_low: (u8, u64),
    /// `log.segment_size`.
    pub(crate) segment_size: u64,
    /// The writer's start, on the wall clock: lag counts from no earlier (compaction design §4 The lag limit).
    pub(crate) started: i64,
    /// `log.release_after`; `None` is never and builds no executor (Q-4253).
    pub(crate) release_after: Option<Duration>,
    /// Week and sparse merges are planned; off until C4d3.
    pub(crate) upper: bool,
    /// A merge output above this many bytes is split on series-name ranges, while `upper` is on (§3.3 Size cap).
    pub(crate) size_cap: u64,
}

impl Settings {
    /// The size cap a merge applies: none while the upper levels are off.
    pub(crate) fn merge_cap(&self) -> Option<u64> {
        self.upper.then_some(self.size_cap)
    }

    /// The job's settings from the store's configuration.
    pub(crate) fn of(c: &crate::config::StoreConfig, held: bool, started: i64) -> Self {
        Self {
            enabled: c.compaction.enabled,
            run_bytes: c.compaction.run_bytes,
            memory: c.maintenance.memory,
            held,
            disk_critical: c.limits.disk_critical,
            disk_low: (c.limits.disk_low.percent(), c.limits.disk_low.bytes),
            segment_size: c.log.segment_size,
            started,
            release_after: c.log.release_after.filter(|_| c.compaction.enabled),
            upper: false,
            size_cap: SIZE_CAP,
        }
    }
}

/// The maintenance thread's share from `maintenance.*` on a machine of `cores` cores.
pub(crate) fn share(m: &crate::config::MaintenanceConfig, cores: usize) -> ShareConfig {
    ShareConfig {
        cpu_share: m
            .cpu_share
            .unwrap_or(ShareConfig::for_cores(cores).cpu_share),
        io_rate: m.io_rate,
    }
}

/// Why runs are not being made, as the job last found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Halt {
    /// Stalled at a segment.
    Stalled(Stall),
    /// The last run or publish failed; tried again later.
    Failed(String),
    /// The manifest is closed or faulted: no run in this process.
    Stopped,
    /// The manifest holds runs.
    Held,
    /// Free space after the run's estimated output would fall below the critical mark plus a segment (§3.6).
    OutOfSpace,
    /// A step panicked; the job does nothing more in this process (Q-4111).
    Panicked(String),
}

/// What the job reports to health and statistics.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Report {
    /// Runs published.
    pub(crate) runs: u64,
    /// Merges published (design 7.1 C4b).
    pub(crate) merges: u64,
    /// Retired inputs removed (design 7.1 C4c1).
    pub(crate) removed: u64,
    /// Retired files left for the next process run after `retire::TRIES` read-backs or unlinks (Q-4512).
    pub(crate) retire_given_up: u64,
    /// Quarantined files replaced by a file compacted again from their inputs.
    pub(crate) repaired: u64,
    /// Repairs that could not make the replacement (an input gone, a different file made), left quarantined.
    pub(crate) repairs_failed: u64,
    /// Why the last repair failed.
    pub(crate) repair_error: Option<String>,
    /// Live quarantined files no repair can be formed for, counted at the last plan (Q-7711).
    pub(crate) repairs_unavailable: u64,
    /// Runs that failed, stalled or whose publish failed; a stall found by the planner and a publish that could not
    /// take the slot are not runs.
    pub(crate) failed_runs: u64,
    /// Bytes of chunk files runs published in this process; a merge's rewrite is not counted again.
    pub(crate) chunk_bytes: u64,
    /// Set while runs are not being made.
    pub(crate) halt: Option<Halt>,
    /// The later of the oldest waiting listed segment's last commit time and the writer's start, on the wall clock;
    /// `None` while nothing waits.
    pub(crate) waiting_since: Option<i64>,
    /// Set above the lag limit, cleared below half of it.
    pub(crate) behind: bool,
    /// Facts in the chunk files runs published in this process; a merge's rewrite is not counted again.
    pub(crate) rows: u64,
    /// Time spent in the job's steps.
    pub(crate) work: Duration,
    /// The longest step.
    pub(crate) longest_step: Duration,
    /// The longest merge from its plan to its verified outputs: no run starts meanwhile (Q-12872).
    pub(crate) longest_merge: Duration,
    /// Bytes the job read and wrote through its file system (S-1); manifest records are the manifest's.
    pub(crate) bytes: Arc<counting::Bytes>,
    /// The release executor's statistics (chunk track design §6.2 C3f2).
    pub(crate) release: crate::durable::release_executor::ReleaseStats,
    /// The sealed segments no record lists, as the lister last saw them.
    pub(crate) unlisted: Arc<super::super::manifest::unlisted::Unlisted>,
}

/// Health degrades above this lag (compaction design §4 The lag limit).
pub(crate) const LAG_LIMIT: Duration = Duration::from_secs(3_600);

impl Report {
    /// The lag and why, while above the limit; clears below half of it.
    pub(crate) fn behind(&mut self, now: i64) -> Option<(Duration, crate::CompactionCause)> {
        let lag = self.waiting_since.map_or(Duration::ZERO, |t| {
            Duration::from_nanos(u64::try_from(now.saturating_sub(t)).unwrap_or(0))
        });
        // Q-4111: a stopped job is behind whatever the lag.
        if lag > LAG_LIMIT || matches!(self.halt, Some(Halt::Panicked(_))) {
            self.behind = true;
        } else if lag < LAG_LIMIT / 2 {
            self.behind = false;
        }
        let cause = self.cause();
        self.behind.then_some((lag, cause))
    }

    /// The cause `CompactionBehind` would give now.
    pub(crate) fn cause(&self) -> crate::CompactionCause {
        use crate::CompactionCause as C;
        match &self.halt {
            None => C::Share,
            Some(Halt::Failed(_)) => C::Failed,
            Some(Halt::Stalled(s)) => C::Stalled { file_id: s.file_id },
            Some(Halt::Stopped | Halt::Held) => C::Held,
            Some(Halt::OutOfSpace) => C::OutOfSpace,
            Some(Halt::Panicked(_)) => C::Stopped,
        }
    }
}

/// The shared report.
pub(crate) type Reports = Arc<Mutex<Report>>;

enum State {
    /// Planning is due, unless `wait` holds it.
    Plan,
    Run(Box<RunTask<'static>>, Work),
    /// Verified outputs and, for a merge, the inputs the same record retires.
    Publish(Vec<Output>, Vec<FileDescription>),
    /// A holder's device read-back for retirement, and the evidence key it fills.
    ReadBack(Box<DeviceReadBack>, (FileRef, [u8; 32])),
    /// Planned again once a segment is newly listed, a damage mark is made or, with a deadline, once it passes.
    Wait {
        appended: u64,
        until: Option<Duration>,
    },
    Stopped,
}

/// Which part the last `next` chose.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Turn {
    List,
    Job,
}

/// The chunk job.
pub(crate) struct Compactor {
    lister: Lister,
    ctx: Handle,
    fs: Arc<dyn Fs>,
    dir: PathBuf,
    store_id: [u8; 16],
    generation: u32,
    clock: Arc<dyn Clock>,
    engine: Arc<dyn crate::env::Clock>,
    set_aside: Arc<SetAside>,
    settings: Settings,
    state: State,
    turn: Turn,
    /// Q-4111.
    lister_panicked: bool,
    report: Reports,
    releaser: Option<Releaser>,
    env_clock: Arc<dyn crate::env::Clock>,
    release_at: Option<Duration>,
    /// Set on entering a wait, cleared by a release step: each chunk cycle owes release one turn, so a job kept due
    /// cannot hold released log space indefinitely.
    release_owed: bool,
    /// While set and not passed, a publish the slot refused waits; the outputs are kept (Q-7365).
    publish_at: Option<Duration>,
    started: Started,
    leases: LeaseTable,
    evidence: Evidence,
    tries: std::collections::BTreeMap<FileRef, retire::Tries>,
    latch: Arc<crate::durable::loss::Latch>,
    /// The latch's count of marks the last plan or publish took in (Q-13112).
    marks_seen: u64,
    /// Quarantined files whose repair was tried in this process run.
    repairs_tried: std::collections::BTreeSet<FileRef>,
    /// The state of the repair from a verified copy.
    pub(crate) copy: Arc<crate::durable::repair_copy::Shared>,
    /// What the release rule reads of the backup (3.3).
    gauge: Arc<crate::durable::backup::Gauge>,
    #[cfg(test)]
    until_replanned: bool,
    /// See [`Compactor::met_it_held`].
    #[cfg(test)]
    held: bool,
}

/// What the job needs from the store.
pub(crate) struct Parts {
    pub(crate) lister: Lister,
    pub(crate) ctx: Handle,
    pub(crate) fs: Arc<dyn Fs>,
    pub(crate) dir: PathBuf,
    pub(crate) store_id: [u8; 16],
    pub(crate) generation: u32,
    pub(crate) clock: Arc<dyn Clock>,
    /// The engine clock, read for `synchronised` by the retirement check's second branch.
    pub(crate) engine: Arc<dyn crate::env::Clock>,
    pub(crate) set_aside: Arc<SetAside>,
    pub(crate) settings: Settings,
    /// The engine clock: the release reads its synchronised flag and monotonic time.
    pub(crate) env_clock: Arc<dyn crate::env::Clock>,
    pub(crate) boot_id: [u8; 16],
    /// Damage marks of this process run (C2b2): a marked holder holds every release it holds.
    pub(crate) latch: Arc<crate::durable::loss::Latch>,
    /// What the release rule reads of the backup (3.3).
    pub(crate) gauge: Arc<crate::durable::backup::Gauge>,
    /// Whether a damaged file waits for its copy.
    pub(crate) copy: Arc<crate::durable::repair_copy::Shared>,
}

impl std::fmt::Debug for Compactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Compactor")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl Compactor {
    pub(crate) fn new(p: Parts) -> Self {
        let started = Started(crate::env::Monotonic(p.clock.monotonic().as_nanos() as u64));
        let report = Reports::default();
        let bytes = lock(&report).bytes.clone();
        let releaser = p.settings.release_after.map(|after| {
            let rules = kvik_files::release::Rules {
                release_after: Some(after),
                grace: GRACE,
            };
            Releaser::new(p.env_clock.monotonic(), rules)
        });
        let mut lister = p.lister;
        lister.report_to(report.clone());
        Self {
            lister,
            ctx: p.ctx,
            fs: Arc::new(counting::Counting { inner: p.fs, bytes }),
            dir: p.dir,
            store_id: p.store_id,
            generation: p.generation,
            clock: p.clock,
            engine: p.engine,
            set_aside: p.set_aside,
            settings: p.settings,
            state: State::Plan,
            turn: Turn::List,
            lister_panicked: false,
            report,
            releaser,
            env_clock: p.env_clock,
            release_at: None,
            release_owed: false,
            publish_at: None,
            started,
            leases: LeaseTable::new(p.boot_id),
            evidence: Evidence::default(),
            tries: Default::default(),
            latch: p.latch,
            marks_seen: 0,
            gauge: p.gauge,
            repairs_tried: Default::default(),
            copy: p.copy,
            #[cfg(test)]
            until_replanned: false,
            #[cfg(test)]
            held: false,
        }
    }

    /// The report this job keeps.
    pub(crate) fn report(&self) -> Reports {
        self.report.clone()
    }

    fn wait(&mut self, until: Option<Duration>) {
        self.release_owed = true;
        self.state = State::Wait {
            appended: self.lister.appended(),
            until: until.map(|d| self.clock.monotonic() + d),
        };
    }

    fn halt(&mut self, h: Halt) {
        lock(&self.report).halt = Some(h);
    }

    fn failed(&mut self, e: String) {
        let mut r = lock(&self.report);
        r.failed_runs += 1;
        r.halt = Some(Halt::Failed(e));
        drop(r);
        self.wait(Some(RETRY));
    }

    /// Removes unpublished outputs and plans again after `RETRY`: nothing stays under `data/` that no record names.
    fn abandon(&mut self) {
        if let State::Publish(outputs, _) = &self.state {
            for o in outputs {
                let _ = self.fs.remove_file(&o.path);
            }
        }
        self.wait(Some(RETRY));
    }

    /// Plans at its next turn, as after a listing: the writer kept a damaged file for it to remove (Q-11114).
    pub(crate) fn replan(&mut self) {
        #[cfg(test)]
        {
            self.until_replanned = false;
        }
        if matches!(self.state, State::Wait { .. }) {
            self.state = State::Plan;
        }
    }

    #[cfg(test)]
    pub(crate) fn sleep_for_test(&mut self) {
        self.wait(None);
    }

    /// Waits until a [`Compactor::replan`], whatever is listed or marked and whichever thread steps the job.
    #[cfg(test)]
    pub(crate) fn sleep_until_replanned(&mut self) {
        self.wait(None);
        self.until_replanned = true;
    }

    #[cfg(test)]
    pub(crate) fn waits_to_be_replanned(&self) -> bool {
        self.until_replanned
    }

    /// Whether a plan or a release step met the manifest held since the last call.
    #[cfg(test)]
    pub(crate) fn met_it_held(&mut self) -> bool {
        std::mem::take(&mut self.held)
    }

    #[cfg(test)]
    pub(crate) fn sleeps_without_timer(&self) -> bool {
        matches!(self.state, State::Wait { until: None, .. })
    }

    /// What it waits for or does, for a test's failed wait.
    #[cfg(test)]
    pub(crate) fn state_for_test(&self) -> String {
        let state = match &self.state {
            State::Plan => "a plan to make".into(),
            State::Run(..) => "a task to step".into(),
            State::Publish(..) => format!("a publish due at {:?}", self.publish_at),
            State::Wait { until, .. } => format!("a wait until {until:?}"),
            State::ReadBack(..) => "a file to read back".into(),
            State::Stopped => "stopped".into(),
        };
        let now = self.clock.monotonic();
        format!("{state} at {now:?}, {:?}", lock(&self.report))
    }

    fn publish_due(&self) -> Option<bool> {
        self.publish_at.map(|u| self.clock.monotonic() >= u)
    }

    fn stop(&mut self) {
        self.halt(Halt::Stopped);
        self.state = State::Stopped;
    }

    fn plan(&mut self) {
        let handle = self.ctx.clone();
        let Some(ctx) = handle.get() else {
            return;
        };
        let mut d = match ctx.slot.drive() {
            Ok(d) => d,
            Err(Busy::Driven) => {
                #[cfg(test)]
                {
                    self.held = true;
                }
                // The retry takes the marks in; until then they do not end the wait.
                self.marks_seen = self.latch.marks_made();
                return self.wait(Some(RETRY));
            }
            Err(Busy::Closed) => return self.stop(),
        };
        self.marks_seen = self.quarantine(&mut d);
        let catalogue = d.appender().catalogue();
        let first_file_id = catalogue.id_floor(kind::COMPACTED) + 1;
        let now = self.clock.wall();
        let upper = Upper {
            on: self.settings.upper,
            release: self.settings.release_after.is_some(),
        };
        let listed = if upper.on {
            self.local_segments(catalogue).ok()
        } else {
            Some(Default::default())
        };
        let mut files = live(catalogue, listed.as_ref(), self.set_aside.ends());
        let damaged = Damaged::local(repair::holding(&self.latch), catalogue);
        lock(&self.report).repairs_unavailable = repair::unavailable(catalogue);
        // Q-4580: a file with a local finding is never a merge input; its period, and any week or sparse block around
        // it, waits for the repair. One lost or damaged in the bucket alone merges as any other (Q-12777).
        for f in &mut files {
            f.held = damaged.contains(&f.description.file_ref());
        }
        if upper.on {
            self.upper_files(catalogue, &mut files);
        }
        let weeks_merged = weeks_merged(&files);
        let mut merge = next_merge(&files, now, upper);
        let due = next_due(&files, upper)
            .map(|t| Duration::from_nanos(u64::try_from(t - now).unwrap_or(0)));
        let plan = next_run(
            &*self.fs,
            &self.dir,
            &self.store_id,
            catalogue,
            self.settings.run_bytes,
        );
        if matches!(plan, Ok(Plan::Idle)) {
            lock(&self.report).waiting_since = None;
        }
        let backup = self.backup(catalogue);
        let run_fits = match &plan {
            Ok(Plan::Run(s)) if !self.settings.held => Some(self.room(run_output(s), backup)),
            _ => None,
        };
        let run_starts = run_fits == Some(true);
        // Q-12868: a run or a merge with no room for its output waits, and retirement, which frees room, goes on.
        let run_waits = run_fits == Some(false);
        let merge_waits = matches!(plan, Ok(Plan::Idle))
            && merge
                .as_ref()
                .is_some_and(|m| !self.room(self.merge_output(&m.files), backup));
        if run_waits || merge_waits {
            merge = None;
        }
        // Q-4580: offered whenever no run or merge starts, so a planner stall cannot starve it.
        let repair = if !run_starts && merge.is_none() {
            self.repair_due(catalogue)
        } else {
            None
        };
        let idle =
            (matches!(plan, Ok(Plan::Idle)) || run_waits) && merge.is_none() && repair.is_none();
        let (mut retired, settle) = if idle {
            self.retire(catalogue, d.appender())
        } else {
            (Retired::None, None)
        };
        if let Some(e) = settle
            && d.settle(e, self.clock.wall()).is_ok()
            && retired != Retired::Stepped
        {
            retired = Retired::Waiting(Duration::ZERO);
        }
        drop(d);
        let due = match retired {
            Retired::Waiting(w) => Some(due.map_or(w, |d| d.min(w))),
            _ => due,
        };
        let started = self.settings.started;
        let waiting = move |t: Option<i64>| t.map(|t| t.max(started));
        if let Some(r) = repair {
            self.repairs_tried.insert(r.file.file_ref());
            match self.recompact(&r, first_file_id) {
                Ok(task) => self.state = State::Run(Box::new(task), Work::Repair(Box::new(r))),
                Err(e) => self.repair_failed(e),
            }
            return;
        }
        match plan {
            Ok(Plan::Run(segments)) if self.settings.held => {
                lock(&self.report).waiting_since =
                    waiting(segments[0].seal.as_ref().map(|(_, t)| t.last_commit_time));
                self.halt(Halt::Held);
                self.wait(None);
            }
            Ok(Plan::Run(segments)) if run_waits => {
                lock(&self.report).waiting_since =
                    waiting(segments[0].seal.as_ref().map(|(_, t)| t.last_commit_time));
                self.halt(Halt::OutOfSpace);
                if retired != Retired::Stepped {
                    self.wait(Some(no_room_wait(&retired)));
                }
            }
            Ok(Plan::Run(segments)) => {
                let mut r = lock(&self.report);
                r.waiting_since =
                    waiting(segments[0].seal.as_ref().map(|(_, t)| t.last_commit_time));
                r.halt = None;
                drop(r);
                let first = segments
                    .first()
                    .map(|c| {
                        let s = c.seal.as_ref().map(|(_, t)| t.first_sequence);
                        (c.generation, s.or(c.range.map(|r| r.0)).unwrap_or(0))
                    })
                    .unwrap_or_default();
                let input = OwnedInput {
                    fs: self.fs.clone(),
                    dir: self.dir.clone(),
                    store_id: self.store_id,
                    generation: self.generation,
                    first_file_id,
                    run_id: None,
                    created_at: self.clock.wall(),
                    set_aside: self.set_aside.clone(),
                    weeks_merged: weeks_merged.clone(),
                    registry: self.registry(first),
                };
                let task = RunTask::owned(input, segments, self.settings.memory);
                self.state = State::Run(Box::new(task), Work::Run);
            }
            Ok(Plan::Idle) if merge.is_some() => {
                self.merge(merge.expect("matched"), first_file_id);
            }
            Ok(Plan::Idle) if retired == Retired::Stepped => {}
            Ok(Plan::Idle) => {
                let mut r = lock(&self.report);
                r.halt = merge_waits.then_some(Halt::OutOfSpace);
                drop(r);
                // The waiting merge is itself due, so its time cannot be waited for.
                self.wait(if merge_waits {
                    Some(no_room_wait(&retired))
                } else {
                    due
                });
            }
            Ok(Plan::Stalled(s)) => {
                let id = s.file_id;
                let sealed = super::plan::candidates(&*self.fs, &self.dir, &self.store_id)
                    .ok()
                    .and_then(|c| c.into_iter().find(|c| c.file_id == id))
                    .and_then(|c| c.seal.map(|(_, t)| t.last_commit_time));
                let since = waiting(sealed).unwrap_or(started);
                // One lock: a health read between the two would see the stall with no lag.
                let mut r = lock(&self.report);
                r.waiting_since.get_or_insert(since);
                r.halt = Some(Halt::Stalled(s));
                drop(r);
                self.wait(None);
            }
            Err(e) => self.failed(e.to_string()),
        }
    }

    fn publish(&mut self) {
        let Some(ctx) = self.ctx.get() else {
            return;
        };
        let State::Publish(outputs, retired) = &self.state else {
            return;
        };
        if self.publish_due() == Some(false) {
            return;
        }
        let mut d = match ctx.slot.drive() {
            Ok(d) => d,
            Err(Busy::Driven) => {
                self.publish_at = Some(self.clock.monotonic() + RETRY);
                return;
            }
            Err(Busy::Closed) => return self.stop(),
        };
        self.publish_at = None;
        // A retired file gets no record, so a mark made since the plan is recorded first (Q-13113).
        self.marks_seen = self.quarantine(&mut d);
        let r = d.publish(&*self.fs, &self.dir, outputs, retired, self.clock.wall());
        if r.is_ok() {
            // Under the slot: no other plan sees the file retired and marked.
            self.drop_marks(retired);
        }
        drop(d);
        match r {
            Ok(_) => {
                let bytes: u64 = outputs.iter().map(|o| o.len).sum();
                let mut rep = lock(&self.report);
                if outputs.len() == retired.len()
                    && outputs
                        .iter()
                        .zip(retired)
                        .all(|(o, r)| super::publish::description(o).inputs == r.inputs)
                {
                    rep.repaired += 1;
                } else if retired.is_empty() {
                    rep.runs += 1;
                    rep.rows += outputs.iter().map(|o| o.layout.fact_count).sum::<u64>();
                    rep.chunk_bytes += bytes;
                } else {
                    rep.merges += 1;
                }
                rep.halt = None;
                drop(rep);
                self.state = State::Plan;
            }
            Err(DriveError::AboveMark { .. }) => self.abandon(),
            Err(e @ DriveError::Publish(_)) => self.failed(e.to_string()),
            Err(DriveError::Append(_)) => self.stop(),
        }
    }

    fn job_next(&mut self) -> Next {
        #[cfg(test)]
        if self.until_replanned {
            return Next::Idle;
        }
        if let State::Wait { appended, until } = self.state {
            let listed = self.lister.appended() != appended;
            let due = until.is_some_and(|u| self.clock.monotonic() >= u);
            if !listed && !due && !self.marked() {
                return self.release_next();
            }
            if self.release_owed {
                let n = self.release_next();
                if n != Next::Idle {
                    return n;
                }
            }
            self.state = State::Plan;
        }
        if matches!(self.state, State::Publish(..)) && self.publish_due() == Some(false) {
            return self.release_next();
        }
        match &mut self.state {
            State::Plan if self.settings.enabled && self.ctx.get().is_some() => Next::Device(0),
            State::Run(t, _) => match t.next() {
                Next::Idle => Next::Cpu,
                n => n,
            },
            State::Publish(..) => Next::Device(0),
            State::ReadBack(..) => Next::Device(READ_BACK_PIECE as u64),
            _ => Next::Idle,
        }
    }
}

/// What one settle step found (design 4.1 C1e).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SettleStep {
    /// Every target segment is listed and within C(g).
    Reached,
    /// A step was made.
    More,
    /// Nothing was due: the caller waits a moment before asking again.
    Idle,
    /// The job cannot reach the target in this process.
    Failed(String),
}

impl Compactor {
    /// The sealed segments in the log directory now, the target of a settle.
    pub(crate) fn sealed_now(&self) -> std::io::Result<Vec<(u32, u64)>> {
        let s =
            super::super::manifest::listing::sealed_in_log(&*self.fs, &self.dir, self.store_id)?;
        self.latch.set_strays(s.strays);
        Ok(s.kept.into_iter().collect())
    }

    /// Readies a settle: a wait or an earlier failure gives way to a plan now.
    pub(crate) fn settle_begin(&mut self) {
        if matches!(self.state, State::Wait { .. }) {
            self.state = State::Plan;
        }
        if !matches!(self.state, State::Stopped) {
            lock(&self.report).halt = None;
        }
    }

    /// One step at full duty towards `target`, on the caller's thread; never seals (M-1, Q-3582).
    pub(crate) fn settle_step(&mut self, target: &mut Target) -> SettleStep {
        guarded(self, SettleStep::More, |j| j.settle_once(target))
    }

    fn settle_once(&mut self, target: &mut Target) -> SettleStep {
        if !self.settings.enabled {
            return SettleStep::Reached;
        }
        let Some(ctx) = self.ctx.get() else {
            return SettleStep::Failed("the manifest writer is not running".into());
        };
        let unlisted = match ctx.slot.drive() {
            Ok(d) => {
                let c = d.appender().catalogue();
                match target.checked {
                    Some((epoch, unlisted)) if epoch == c.last_epoch() => unlisted,
                    _ => match target.check(c) {
                        Checked::Reached => {
                            self.recount_waiting(c);
                            return SettleStep::Reached;
                        }
                        Checked::Waits(unlisted) => unlisted,
                    },
                }
            }
            Err(Busy::Closed) => return SettleStep::Failed("the store is closing".into()),
            Err(Busy::Driven) => return SettleStep::Idle,
        };
        let r = lock(&self.report);
        if let Some(h) = &r.halt {
            let cause = r.cause().to_string();
            return SettleStep::Failed(match h {
                Halt::Failed(e) | Halt::Panicked(e) => format!("{cause}: {e}"),
                _ => cause,
            });
        }
        drop(r);
        if matches!(self.state, State::Stopped) {
            return SettleStep::Failed("the manifest is closed or faulted".into());
        }
        if self.next() == Next::Idle {
            if let Some(e) = self.lister.failing() {
                return SettleStep::Failed(format!(
                    "the log's sealed segments cannot be read: {e}"
                ));
            }
            // Settle never seals, so a segment the lister cannot reach now stays unlisted (Q-4201).
            if let Some((g, id)) = unlisted
                && self.lister.stuck()
            {
                return SettleStep::Failed(format!(
                    "sealed segment {g}/{id} cannot be listed in this process"
                ));
            }
            if matches!(self.state, State::Wait { .. }) {
                self.state = State::Plan;
            }
            self.publish_at = None;
            if self.next() == Next::Idle {
                return SettleStep::Idle;
            }
        }
        self.step();
        SettleStep::More
    }

    /// Reports what a plan now would find waiting: the next plan is the maintenance thread's, at its share (Q-13789).
    fn recount_waiting(&self, c: &Catalogue) {
        if lock(&self.report).waiting_since.is_none() {
            return;
        }
        let run_bytes = self.settings.run_bytes;
        let since = match next_run(&*self.fs, &self.dir, &self.store_id, c, run_bytes) {
            Ok(Plan::Idle) => None,
            Ok(Plan::Run(s)) => s[0]
                .seal
                .as_ref()
                .map(|(_, t)| t.last_commit_time.max(self.settings.started)),
            Ok(Plan::Stalled(_)) | Err(_) => return,
        };
        lock(&self.report).waiting_since = since;
    }
}

/// The segments one settle waits for, with what the last check of them found (Q-12794).
#[derive(Debug)]
pub(crate) struct Target {
    segments: Vec<(u32, u64)>,
    /// The epoch of the last check, which was not reached, and the first segment it found unlisted.
    checked: Option<(u64, Option<(u32, u64)>)>,
    #[cfg(test)]
    checks: u64,
}

enum Checked {
    Reached,
    /// Not reached; the first segment not listed.
    Waits(Option<(u32, u64)>),
}

impl Target {
    pub(crate) fn new(segments: Vec<(u32, u64)>) -> Self {
        Self {
            segments,
            checked: None,
            #[cfg(test)]
            checks: 0,
        }
    }

    fn check(&mut self, c: &Catalogue) -> Checked {
        #[cfg(test)]
        {
            self.checks += 1;
        }
        let through = kvik_files::compaction::compacted_through(c);
        let entry = |id: u64| {
            c.file(kvik_files::desc::FileRef {
                kind: kind::LOG_SEGMENT,
                file_id: id,
            })
        };
        let reached = self.segments.iter().all(|&(g, id)| {
            entry(id)
                .and_then(|e| e.description.range)
                .is_some_and(|(_, (_, last))| through.get(&g).is_some_and(|t| last <= *t))
        });
        if reached {
            return Checked::Reached;
        }
        let unlisted = self
            .segments
            .iter()
            .copied()
            .find(|&(_, id)| entry(id).is_none());
        self.checked = Some((c.last_epoch(), unlisted));
        Checked::Waits(unlisted)
    }
}

/// The job shared between the maintenance thread and a settle caller; each takes it for one step (M-1).
pub(crate) struct Shared(pub(crate) Arc<Mutex<Compactor>>);

impl Background for Shared {
    fn next(&mut self) -> Next {
        guarded(&mut lock(&self.0), Next::Idle, Compactor::next)
    }

    /// Asks again under the same lock: a settle may have stepped between this thread's `next` and its step.
    fn step(&mut self) {
        guarded(&mut lock(&self.0), (), |j| {
            if j.next() != Next::Idle {
                j.step();
            }
        });
    }
}

impl Background for Compactor {
    fn next(&mut self) -> Next {
        if !self.lister_panicked {
            self.turn = Turn::List;
            let n = self.lister.next();
            if n != Next::Idle {
                return n;
            }
        }
        self.turn = Turn::Job;
        self.job_next()
    }

    fn step(&mut self) {
        let t0 = self.clock.monotonic();
        if self.turn == Turn::List {
            self.lister.step();
            if let Some(s) = self.lister.take_strays() {
                self.latch.set_strays(s);
            }
        } else {
            match self.state {
                State::Plan => self.plan(),
                State::Run(..) => self.run(),
                // Q-7400: a publish held for its retry gives its turn to the release step `job_next` offered.
                State::Publish(..) if self.publish_due() == Some(false) => self.release_step(),
                State::Publish(..) => self.publish(),
                State::Wait { .. } => self.release_step(),
                State::ReadBack(..) => self.read_back(),
                State::Stopped => {}
            }
        }
        let took = self.clock.monotonic().saturating_sub(t0);
        let mut r = lock(&self.report);
        r.work += took;
        r.longest_step = r.longest_step.max(took);
    }
}

pub(crate) mod counting;
mod prepare;
mod releasing;
pub(crate) use releasing::release_holds;
mod repair;
mod retire;
mod running;
use retire::{READ_BACK_PIECE, Retired};
use running::{Work, guarded, no_room_wait, run_output};
#[cfg(test)]
mod tests;
