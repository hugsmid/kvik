//! A merge as a resumable task (design tree-memory section 6 Merge): planned from the root, its inputs opened by
//! block, stepped a bounded number of winners at a time into one streamed part per output period, and published
//! only if its plan still holds on the root of the day (M8).

use std::time::Duration;

use kvik_log::header::FileHeader;
use kvik_log::writer::Position;

use super::{NewPart, TreeFiles, WriteError, Written};
use crate::node::Params;
use crate::part::{self, Class, Entry, PartFile, PartHead};
use crate::root::Root;
use crate::set::merge_stream::{At, MergeOut, MergeStop, MergeStream, streams};
use crate::set::{self, Plan, Policy, period_overlaps};

/// A merge in hand.
#[derive(Debug)]
pub struct Merge {
    /// The root it was planned on.
    planned: Root,
    wall: i64,
    pub(super) how: How,
}

#[derive(Debug)]
pub(super) enum How {
    Stream {
        s: Box<MergeStream>,
        files: Vec<PartFile>,
        /// One slot per period: its `file_id` once the merge pushes, and its part while open.
        outs: Vec<Option<NewPart>>,
        ids: Vec<u64>,
    },
    /// A level table [`streams`] refuses: merged whole in one unit (kvik writes no such table; Q-2632).
    Whole(Plan),
}

struct Sink<'a> {
    files: &'a mut TreeFiles,
    periods: &'a [(i64, u64)],
    seq: u64,
    through: Position,
    outs: &'a mut Vec<Option<NewPart>>,
    ids: &'a mut Vec<u64>,
    wall: i64,
}

impl MergeOut for Sink<'_> {
    type Error = WriteError;

    fn push(&mut self, at: At, series: u64, level: u8, e: &Entry) -> Result<(), WriteError> {
        if self.ids.is_empty() {
            *self.ids = (0..at.outputs).map(|_| self.files.take_file_id()).collect();
        }
        let slot = &mut self.outs[at.period];
        if slot.is_none() {
            let (period_start, period_len) = self.periods[at.period];
            *slot = Some(self.files.new_part(PartHead {
                header: FileHeader::new(
                    part::KIND,
                    self.files.id.generation,
                    self.ids[at.ordinal],
                    self.wall,
                    self.files.id.store_id,
                ),
                seq: self.seq,
                class: Class::Merged,
                period_start,
                period_len,
                through: self.through,
                levels: self.files.root.levels.clone(),
            })?);
        }
        slot.as_mut().expect("opened").push(series, level, e)
    }

    fn held(&self) -> usize {
        self.outs.iter().flatten().map(NewPart::held).sum()
    }
}

fn stop(e: MergeStop<WriteError>) -> WriteError {
    match e {
        MergeStop::Merge(e) => e.into(),
        MergeStop::Part { file_id, .. } => WriteError::Damaged(file_id),
        MergeStop::Out(e) => e,
    }
}

/// Whether `plan`, made on `old`, merges to the same parts on `now` (M8): the inputs still live, no part between their
/// seqs, the same completeness, and the floors and finest cover level the merge read unchanged over its periods.
pub(super) fn holds(old: &Root, now: &Root, plan: &Plan) -> bool {
    let complete = |r: &Root| {
        !r.parts.iter().any(|p| {
            !plan.inputs.contains(&p.file_id)
                && plan.periods.iter().any(|&(s, l)| period_overlaps(p, s, l))
        })
    };
    let covered_in = |r: &Root| -> Vec<(u8, i64, i64)> {
        r.covered
            .iter()
            .flat_map(|c| {
                plan.periods.iter().filter_map(move |&(s, l)| {
                    let e = s.saturating_add(l as i64);
                    let (a, b) = (c.from.max(s), c.to.min(e));
                    (a < b).then_some((c.level, a, b))
                })
            })
            .collect()
    };
    plan.inputs
        .iter()
        .all(|id| now.parts.iter().any(|p| p.file_id == *id))
        && set::interleaved(now, &plan.inputs, &plan.periods).is_none()
        && complete(old) == complete(now)
        && old.floors == now.floors
        && old.floor == now.floor
        && covered_in(old) == covered_in(now)
}

impl Merge {
    /// The plan in hand.
    pub fn plan(&self) -> &Plan {
        match &self.how {
            How::Stream { s, .. } => s.plan(),
            How::Whole(p) => p,
        }
    }

    /// Its work high-water mark so far (M2).
    pub fn high_water(&self) -> usize {
        match &self.how {
            How::Stream { s, .. } => s.high_water(),
            How::Whole(_) => 0,
        }
    }
}

impl TreeFiles {
    /// The first merge due at `at` (section 5 Merges) with its inputs opened; `None` when none is due. An input that
    /// will not open is [`WriteError::Damaged`], for the scrub's rebuild.
    pub fn begin_merge(
        &self,
        at: i64,
        policy: &Policy,
        wall: i64,
    ) -> Result<Option<Merge>, WriteError> {
        let Some(plan) = set::plan(&self.root, at, policy).into_iter().next() else {
            return Ok(None);
        };
        let planned = self.root.clone();
        if !streams(&self.root.levels) {
            return Ok(Some(Merge {
                planned,
                wall,
                how: How::Whole(plan),
            }));
        }
        let mut files = Vec::with_capacity(plan.inputs.len());
        for id in &plan.inputs {
            let r = self
                .root
                .parts
                .iter()
                .find(|r| r.file_id == *id)
                .ok_or(set::MergeError::NotLive(*id))?;
            files.push(self.open_part(r).ok_or(WriteError::Damaged(*id))?);
        }
        let refs: Vec<&PartFile> = files.iter().collect();
        let s = MergeStream::new(&self.root, &refs, plan).map_err(stop)?;
        let periods = s.plan().periods.len();
        Ok(Some(Merge {
            planned,
            wall,
            how: How::Stream {
                s: Box::new(s),
                files,
                outs: (0..periods).map(|_| None).collect(),
                ids: Vec::new(),
            },
        }))
    }

    /// Merges up to `budget` more winners of `m`; true once it is ready for [`TreeFiles::finish_merge`]. On an error
    /// `m` is to be dropped, which removes its temporary files.
    pub fn merge_unit<F>(
        &mut self,
        m: &mut Merge,
        params: F,
        budget: usize,
    ) -> Result<bool, WriteError>
    where
        F: Fn(u64) -> Option<Params>,
    {
        let wall = m.wall;
        let How::Stream {
            s,
            files,
            outs,
            ids,
        } = &mut m.how
        else {
            return Ok(true);
        };
        let refs: Vec<&PartFile> = files.iter().collect();
        let mut sink = Sink {
            files: self,
            periods: &s.plan().periods.clone(),
            seq: s.seq(),
            through: s.through(),
            outs,
            ids,
            wall,
        };
        s.step(&refs, &params, &mut sink, budget).map_err(stop)
    }

    /// Publishes `m` once every winner is merged, unless its plan no longer holds on the current root (M8): then its
    /// parts are removed and false returned, and the merge is planned again. `params` is used by a whole merge only.
    pub fn finish_merge<F>(
        &mut self,
        m: Merge,
        params: F,
        now: Duration,
    ) -> Result<bool, WriteError>
    where
        F: Fn(u64) -> Option<Params>,
    {
        let Merge { planned, wall, how } = m;
        let plan = match &how {
            How::Stream { s, .. } => s.plan().clone(),
            How::Whole(p) => p.clone(),
        };
        if !holds(&planned, &self.root, &plan) {
            return Ok(false);
        }
        let written = match how {
            How::Whole(plan) => self.merge_whole(&plan, wall, params)?,
            How::Stream { outs, .. } => {
                let mut written: Vec<Written> = Vec::new();
                for p in outs.into_iter().flatten() {
                    match self.finish_part(p) {
                        Ok(w) => written.push(w),
                        Err(e) => {
                            self.remove_written(&written);
                            return Err(e);
                        }
                    }
                }
                written
            }
        };
        let next = set::next_root(&self.root, &plan, &[], wall);
        self.publish(next, written, wall, now)?;
        Ok(true)
    }

    /// The merge of `plan` with every part of its periods decoded whole, written and not yet published.
    fn merge_whole<F>(
        &mut self,
        plan: &Plan,
        wall: i64,
        params: F,
    ) -> Result<Vec<Written>, WriteError>
    where
        F: Fn(u64) -> Option<Params>,
    {
        let spans: Vec<(i64, u64)> = self
            .root
            .parts
            .iter()
            .filter(|r| plan.inputs.contains(&r.file_id))
            .map(|r| (r.period_start, r.period_len))
            .chain(plan.periods.iter().copied())
            .collect();
        let mut view = self.root.clone();
        view.parts.retain(|r| {
            plan.inputs.contains(&r.file_id) || spans.iter().any(|&(s, l)| period_overlaps(r, s, l))
        });
        view.next_file_id = self.next_file;
        let parts = view
            .parts
            .iter()
            .map(|r| self.load(r).ok_or(WriteError::Damaged(r.file_id)))
            .collect::<Result<Vec<_>, _>>()?;
        let template = FileHeader::new(part::KIND, self.id.generation, 0, wall, self.id.store_id);
        let out = set::merge(&view, &parts, plan, &template, &params)?;
        drop(parts);
        for _ in &out {
            self.take_file_id();
        }
        self.write_parts(&out)
    }
}
