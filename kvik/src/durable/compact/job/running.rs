//! The job's stepped tasks: a run, a merge or a repair, each stepped to its end before the next plan (Q-12872).

use std::time::Duration;

use kvik_files::desc::FileDescription;
use kvik_files::release::Backup;
use kvik_log::entries::Entry;
use kvik_log::fs::OpenMode;

use super::super::super::lock;
use super::super::merge::{Merge, MergeInput};
use super::super::merge_plan::MergePlan;
use super::super::plan::Candidate;
use super::super::run::{OwnedInput, Registry};
use super::super::task::RunTask;
use super::super::{Output, RunError, final_path};
use super::repair::Repair;
use super::{Compactor, Halt, RETRY, Retired, State, Turn};

/// What a task's outputs become.
pub(super) enum Work {
    Run,
    /// The inputs the publish record retires, and the time the merge began.
    Merge(Vec<FileDescription>, Duration),
    Repair(Box<Repair>),
}

/// The bytes a run may write: a quarter of its input (Q-807).
pub(super) fn run_output(segments: &[Candidate]) -> u64 {
    let input: u64 = segments
        .iter()
        .filter_map(|c| c.seal.as_ref().map(|s| s.0))
        .sum();
    input / 4
}

/// How long to wait for room: a minute, or less when a retired file is due sooner.
pub(super) fn no_room_wait(retired: &Retired) -> Duration {
    match retired {
        Retired::Waiting(w) => (*w).min(RETRY),
        _ => RETRY,
    }
}

/// Runs `f` on the job; a panic in it stops the job for this process and leaves the maintenance thread, and so the
/// store, running (Q-4111). Listing goes on unless it is what panicked. A manifest slot the step held is given back
/// as it unwinds.
pub(super) fn guarded<T>(j: &mut Compactor, or: T, f: impl FnOnce(&mut Compactor) -> T) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(j))) {
        Ok(v) => v,
        Err(p) => {
            let text = p
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "a step panicked".into());
            j.halt(Halt::Panicked(text));
            j.state = State::Stopped;
            j.lister_panicked |= j.turn == Turn::List;
            or
        }
    }
}

impl Compactor {
    /// The bytes a merge may write: all of its inputs' (Q-12868). An input that cannot be opened counts nothing; the
    /// merge finds it.
    pub(super) fn merge_output(&self, files: &[MergeInput]) -> u64 {
        files
            .iter()
            .filter_map(|f| {
                let path = final_path(&self.dir, f.generation, f.file_id);
                self.fs.open(&path, OpenMode::Read).ok()?.len().ok()
            })
            .sum()
    }

    /// The input of a merge or a repair whose outputs start at `first_file_id`.
    pub(super) fn owned_input(
        &self,
        first_file_id: u64,
        run_id: Option<u64>,
        definitions_below: (u32, u64),
    ) -> OwnedInput {
        OwnedInput {
            fs: self.fs.clone(),
            dir: self.dir.clone(),
            store_id: self.store_id,
            generation: self.generation,
            first_file_id,
            run_id,
            created_at: self.clock.wall(),
            set_aside: self.set_aside.clone(),
            weeks_merged: Default::default(),
            registry: self.registry(definitions_below),
        }
    }

    /// Starts a merge.
    pub(super) fn merge(&mut self, plan: MergePlan, first_file_id: u64) {
        let input = self.owned_input(first_file_id, None, (u32::MAX, u64::MAX));
        let merge = Merge {
            files: plan.files,
            level: plan.level,
            period: plan.period,
            cap: self.settings.merge_cap(),
        };
        let task = RunTask::owned_merge(input, merge, self.settings.memory);
        let work = Work::Merge(plan.retired, self.clock.monotonic());
        self.state = State::Run(Box::new(task), work);
    }

    pub(super) fn run(&mut self) {
        let State::Run(t, _) = &mut self.state else {
            return;
        };
        if !t.step_run() {
            return;
        }
        let outcome = t.outcome();
        let State::Run(_, work) = std::mem::replace(&mut self.state, State::Plan) else {
            unreachable!("running")
        };
        let Some(outcome) = outcome else {
            return;
        };
        match work {
            Work::Run => match outcome {
                Ok(outputs) => self.state = State::Publish(outputs, Vec::new()),
                Err(RunError::Stalled(s)) => {
                    self.halt(Halt::Stalled(s));
                    lock(&self.report).failed_runs += 1;
                    self.wait(None);
                }
                Err(e) => self.failed(e.to_string()),
            },
            Work::Merge(retired, began) => {
                let took = self.clock.monotonic().saturating_sub(began);
                let mut r = lock(&self.report);
                r.longest_merge = r.longest_merge.max(took);
                drop(r);
                match outcome {
                    Ok(outputs) => self.state = State::Publish(outputs, retired),
                    Err(e) => self.failed(e.to_string()),
                }
            }
            Work::Repair(r) => {
                let chosen = outcome
                    .map_err(|e| e.to_string())
                    .and_then(|o: Vec<Output>| self.replacement(o, &r));
                match chosen {
                    Ok(o) => self.state = State::Publish(vec![o], vec![r.file]),
                    Err(e) => self.repair_failed(e),
                }
            }
        }
    }

    /// Whether free space after `output` more bytes stays above the critical mark plus one segment (compaction
    /// design §3.6, Q-807); with release off, also whether free space is at or above the low mark. With release on,
    /// compaction is what lets release free space, so it does not pause there (Q-8160), unless a backup that is
    /// detached or stalled holds release and retirement (Q-11541).
    pub(super) fn room(&self, output: u64, backup: Option<Backup>) -> bool {
        let space = self.fs.space(&self.dir).ok();
        let free = space.map_or(u64::MAX, |s| s.free);
        let frees = self.settings.release_after.is_some()
            && backup.is_none_or(|b| b.attached && !b.stalled);
        if let Some(space) = space.filter(|_| !frees) {
            let total = space.known_total();
            let (percent, bytes) = self.settings.disk_low;
            if free < kvik_log::fs::low_mark(total, percent, bytes) {
                return false;
            }
        }
        free.saturating_sub(output)
            > self
                .settings
                .disk_critical
                .saturating_add(self.settings.segment_size)
    }

    /// Definitions below `first` from the newest registry file (Q-4080): the last one met for each series. In a
    /// restored generation the file holds its own generation's entries only (A.16, Q-9070), so the compacted files'
    /// entries come first.
    pub(super) fn registry(&self, first: (u32, u64)) -> Box<Registry> {
        let file = kvik_log::registry::read_latest(&*self.fs, &self.dir, &self.store_id)
            .ok()
            .flatten()
            .map(|(_, f)| f);
        let mut rows = std::collections::BTreeMap::new();
        if !crate::durable::seed::registry_file_whole(self.generation)
            && let Ok((found, _)) = crate::durable::open::released::compacted_entries(
                &*self.fs,
                &self.dir,
                self.store_id,
            )
        {
            for (p, _, e) in found {
                rows.insert((p.generation, p.sequence), e);
            }
        }
        if let Some(f) = file {
            for (seq, _, e) in f.entries {
                rows.insert((f.generation, seq), e);
            }
        }
        let mut defs = std::collections::BTreeMap::new();
        for (_, e) in rows.range(..first) {
            if let Entry::Definition(d) = e {
                defs.insert(d.id, (**d).clone());
            }
        }
        Box::new(move |s| defs.get(&s).cloned())
    }
}
