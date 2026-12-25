//! Quarantine and repair of damaged compacted files (chunk track design 7.1 C4c2; `spec.md` §8 Corrupt block).

use std::collections::BTreeSet;

use kvik_files::catalogue::Catalogue;
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_files::layout::CompactedLayout;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};

use super::super::super::loss::Latch;
use super::super::super::manifest::StoreManifest;
use super::super::Output;
use super::super::merge::{Merge, MergeInput};
use super::super::merge_plan::level;
use super::super::plan::candidates;
use super::super::publish::{description, layout};
use super::super::task::RunTask;
use super::running::Work;
use super::{Compactor, lock};

/// A quarantined file to compact again from its kept inputs (`spec.md` §8 Corrupt block).
pub(super) struct Repair {
    pub(super) file: FileDescription,
    layout: CompactedLayout,
    /// The generation of each input, in the order of the file's inputs.
    generations: Vec<u32>,
    /// The first position of the first input, below which the run's registry gives definitions.
    first: (u32, u64),
    /// Each log-segment input's recorded losses, so a gap segment is taken by the job's rule (Q-9780).
    gaps: Vec<(u64, super::super::gap::Gaps)>,
}

impl Compactor {
    /// Makes the damage marks durable both ways: a live file the latch marks and no quarantine record names gets
    /// one (each record is one corruption, so a mark the manifest gave back writes none), and a live file a record
    /// names is marked for this run. Returns the latch's count of marks this took in.
    pub(super) fn quarantine(&self, m: &mut StoreManifest) -> u64 {
        // Before the listing: a mark made between the two is counted as not taken in (Q-13112).
        let mut seen = self.latch.marks_made();
        let marked = damaged(&self.latch);
        let todo: Vec<Quarantine> = {
            let c = m.appender().catalogue();
            // Q-10500: the latch key `(generation, file_id)` names a compacted file, and only reason 1 says the hot file
            // is damaged.
            for (f, epoch) in c.quarantined() {
                if let Some(e) = c.file(*f).filter(|e| e.is_live())
                    && f.kind == kind::COMPACTED
                    && c.damaged_on_hot(*f)
                    && !marked.contains(f)
                {
                    let new = self.latch.mark_known(
                        (e.description.generation, f.file_id),
                        format!("damaged on hot by manifest record {epoch} or earlier"),
                    );
                    seen += u64::from(new);
                }
            }
            marked
                .iter()
                .filter(|f| !c.damaged_on_hot(**f))
                .filter_map(|f| c.file(*f).filter(|e| e.is_live()))
                .map(|e| Quarantine {
                    file: e.description.clone(),
                    reason: Reason::DamagedOnHot,
                    copy_tried: CopyTried::None,
                })
                .collect()
        };
        for q in todo {
            if m.append(q.to_body(), self.clock.wall()).is_err() {
                break;
            }
        }
        seen
    }

    /// Whether a mark was made since the last plan or publish took them in, so that a wait ends (Q-13112).
    pub(super) fn marked(&self) -> bool {
        self.latch.marks_made() != self.marks_seen
    }

    /// Drops the marks of the files a publish retired (Q-13113).
    pub(super) fn drop_marks(&self, retired: &[FileDescription]) {
        for d in retired.iter().filter(|d| d.kind == kind::COMPACTED) {
            self.latch.mark_retired((d.generation, d.file_id));
        }
    }
}

impl Compactor {
    /// The first live quarantined file with a layout not yet tried in this process run.
    pub(super) fn repair_due(&self, c: &Catalogue) -> Option<Repair> {
        c.quarantined().keys().find_map(|f| self.repair_of(c, *f))
    }

    /// The repair the job would offer for `f` once it is quarantined: `repair_due`'s per-file part, which
    /// `holds` shares so the two cannot drift (corruption-ack design 2, `JobHolds` (a); Q-7033).
    fn repair_of(&self, c: &Catalogue, f: FileRef) -> Option<Repair> {
        let e = c
            .file(f)
            .filter(|e| e.is_live() && f.kind == kind::COMPACTED)?;
        if self.repairs_tried.contains(&f) || !self.damaged_on_hot(c, f) {
            return None;
        }
        // Spec §8 Corrupt block: the copy first, while the bucket answers (Q-13025).
        if self.copy.awaits(c, f) {
            return None;
        }
        let generations = e
            .description
            .inputs
            .iter()
            .map(|i| c.file(*i).map(|x| x.description.generation))
            .collect::<Option<Vec<_>>>()?;
        let first = e
            .description
            .inputs
            .first()
            .and_then(|i| c.file(*i)?.description.range)
            .map_or((0, 0), |r| r.0);
        let gaps = super::super::gap::Gaps::of_inputs(c, &e.description.inputs, &generations);
        Some(Repair {
            gaps,
            first,
            file: e.description.clone(),
            layout: c.layout(f)?.clone(),
            generations,
        })
    }

    /// Whether `f` is damaged on hot: a reason-1 finding, or a mark in this run (Q-10500). Other reasons start no
    /// repair (Q-10751).
    fn damaged_on_hot(&self, c: &Catalogue, f: FileRef) -> bool {
        c.damaged_on_hot(f)
            || self
                .latch
                .damage((c.file(f).map_or(0, |e| e.description.generation), f.file_id))
                .is_some()
    }

    /// Whether the job can still act on `f` (corruption-ack design 2, `JobHolds`): a damaged `f` it would still
    /// offer a repair of, a file its merge or repair reads, or one its held publish retires or its outputs come
    /// from. The caller holds the job's lock, so the state cannot move while it asks (M-1); a releaser in mid
    /// read-back is not a hold.
    pub(crate) fn holds(&self, c: &Catalogue, f: FileRef) -> bool {
        // Q-7735: a job that never plans offers no repair, so it holds nothing by (a).
        let plans = self.settings.enabled && !matches!(self.state, super::State::Stopped);
        if plans && self.repair_of(c, f).is_some() {
            return true;
        }
        match &self.state {
            super::State::Publish(outputs, retired) => {
                retired.iter().any(|r| r.file_ref() == f)
                    || outputs.iter().any(|o| description(o).inputs.contains(&f))
            }
            super::State::Run(_, Work::Repair(r)) => {
                r.file.file_ref() == f || r.file.inputs.contains(&f)
            }
            super::State::Run(_, Work::Merge(retired, _)) => {
                retired.iter().any(|r| r.file_ref() == f)
            }
            _ => false,
        }
    }

    pub(super) fn repair_failed(&self, e: String) {
        let mut rep = lock(&self.report);
        rep.repairs_failed += 1;
        rep.repair_error = Some(e);
    }

    /// Starts the compaction of `r`'s inputs again (G-7), into outputs of its run.
    pub(super) fn recompact(
        &self,
        r: &Repair,
        first_file_id: u64,
    ) -> Result<RunTask<'static>, String> {
        let d = &r.file;
        let segments = d.inputs.iter().all(|i| i.kind == kind::LOG_SEGMENT);
        let below = if segments {
            r.first
        } else {
            (u32::MAX, u64::MAX)
        };
        let input = self.owned_input(first_file_id, Some(r.layout.run_id), below);
        if segments {
            let wanted: BTreeSet<u64> = d.inputs.iter().map(|i| i.file_id).collect();
            let found: Vec<_> = candidates(&*self.fs, &self.dir, &self.store_id)
                .map_err(|e| e.to_string())?
                .into_iter()
                .filter(|c| wanted.contains(&c.file_id))
                .map(|mut c| {
                    if let Some((_, g)) = r.gaps.iter().find(|(f, _)| *f == c.file_id) {
                        c.gaps = g.clone();
                    }
                    c
                })
                .collect();
            if found.len() != wanted.len() {
                return Err("an input segment is not in the local log".into());
            }
            return Ok(RunTask::owned(input, found, self.settings.memory));
        }
        let merge = Merge {
            files: d
                .inputs
                .iter()
                .zip(&r.generations)
                .map(|(i, g)| MergeInput {
                    generation: *g,
                    file_id: i.file_id,
                })
                .collect(),
            level: level(r.layout.level).ok_or("a level out of range")?,
            period: (r.layout.period_start, r.layout.period_len),
            cap: r.layout.name_range.as_ref().and(self.settings.merge_cap()),
        };
        Ok(RunTask::owned_merge(input, merge, self.settings.memory))
    }

    /// The output that holds `r`'s positions and counts; the run's other outputs are removed.
    pub(super) fn replacement(&self, outputs: Vec<Output>, r: &Repair) -> Result<Output, String> {
        let mut chosen = None;
        for o in outputs {
            if chosen.is_none() && replaces(&o, r) {
                chosen = Some(o);
            } else {
                let _ = self.fs.remove_file(&o.path);
            }
        }
        chosen.ok_or_else(|| "the inputs no longer make the same file".into())
    }
}

/// Whether `o` holds what `r`'s file held: its class, inputs, positions, run and counts.
fn replaces(o: &Output, r: &Repair) -> bool {
    let d = description(o);
    let mut l = layout(&o.layout);
    l.file_id = r.layout.file_id;
    (d.class, &d.inputs, d.range) == (r.file.class, &r.file.inputs, r.file.range) && l == r.layout
}

/// The compacted files the latch marks damaged.
pub(super) fn damaged(latch: &Latch) -> BTreeSet<FileRef> {
    latch
        .damaged()
        .into_iter()
        .map(|((_, file_id), _)| FileRef {
            kind: kind::COMPACTED,
            file_id,
        })
        .collect()
}

/// The files a retirement takes as damaged: marked in this run or named by a quarantine record. The record half is a
/// second barrier behind `quarantine()`'s re-mark at each plan.
pub(super) fn damaged_or_quarantined(latch: &Latch, c: &Catalogue) -> Damaged {
    Damaged::of(holding(latch), c)
}

/// The files a release takes as not live holders: marked damaged, or refused as a version refusal, in this run.
pub(super) fn holding(latch: &Latch) -> BTreeSet<FileRef> {
    let mut d = damaged(latch);
    d.extend(unsupported(latch));
    d
}

/// The compacted files a read refused as a version refusal: they hold release and retirement as damaged ones do, but
/// are never quarantined or repaired (Q-7060).
fn unsupported(latch: &Latch) -> impl Iterator<Item = FileRef> {
    latch.unsupported().into_iter().map(|(_, file_id)| FileRef {
        kind: kind::COMPACTED,
        file_id,
    })
}

/// Live compacted files damaged on hot no repair can be formed for (Q-10751): an input has no catalogue entry or the file has no
/// layout (K-1b, Q-7711).
pub(super) fn unavailable(c: &Catalogue) -> u64 {
    c.quarantined()
        .keys()
        .filter(|f| f.kind == kind::COMPACTED && c.damaged_on_hot(**f))
        .filter_map(|f| Some((f, c.file(*f).filter(|e| e.is_live())?)))
        .filter(|(f, e)| {
            c.layout(**f).is_none() || e.description.inputs.iter().any(|i| c.file(*i).is_none())
        })
        .count() as u64
}
