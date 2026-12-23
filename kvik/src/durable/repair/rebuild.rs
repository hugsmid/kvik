//! The rebuild in place of a damaged sealed segment `N` whose losses are recorded and for which no copy may come
//! (`spec.md` §8 Self-repair): the batches that verify stay at their offsets, everything else becomes zeros, new seal
//! blocks follow, and one record restates the file (`format.md` A.14 outcome 6). A state machine the examination
//! steps. `N` is only ever the old bytes whole or the new ones, and the old stay as `N.damaged-<e>`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_log::batch::SegmentIdentity;
use kvik_log::content::{BatchContent, Item};
use kvik_log::entries::{Entry, IntervalLength};
use kvik_log::fs::{FileIdentity, Fs};
use kvik_log::reseal::{Plan, plan};
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::writer::Position;
use kvik_log::writer::share::Next;
use sha2::{Digest, Sha256};

use super::segment::loss::spans;
use super::segment::{Listed, Retry, Segments};
use super::swap_file::{self, Side, SwapError};
use crate::durable::compact::Cause;
use crate::durable::compact::definitions;
use crate::durable::compact::gap::Gaps;
use crate::durable::compact::job::{Compactor, Halt, Reports};
use crate::durable::compact::segment::admitted;
use crate::durable::lock;
use crate::durable::manifest::StoreManifest;
use crate::durable::manifest::segment_loss::{counted, finding, listed};
use crate::durable::release::DeviceReadBack;
use crate::durable::release_executor::segment_path;
use crate::durable::scrub::PIECE;
use crate::durable::side_names::{copy_tmp, kept};
use crate::env::Clock;

#[cfg(test)]
mod crash_tests;
#[cfg(test)]
mod properties;
#[cfg(test)]
mod tests;

/// The kept name's epoch for a segment no finding and no loss names, which no record has (Q-13067).
pub(crate) const NO_EPOCH: u64 = 0;

/// How often one run hands a file back to the examination before it leaves the file as it is.
const BACKS: u32 = 3;

/// Each interval series' length as of a position, once the registry is known to reach it (Q-13069).
pub(crate) type Intervals = Box<dyn Fn((u32, u64)) -> Option<HashMap<u32, IntervalLength>> + Send>;

/// What makes the registry file reach a position, set once the store's threads run.
pub(crate) type Cover = Arc<OnceLock<Box<dyn Fn(Position) -> bool + Send + Sync>>>;

/// What the rebuild is built from beside the examination's own parts.
pub(crate) struct Parts {
    pub(crate) intervals: Intervals,
    /// Planned again after a rebuild.
    pub(crate) job: Option<Arc<Mutex<Compactor>>>,
    /// The job's, which names the segment it is stalled at.
    pub(crate) report: Option<Reports>,
}

impl Parts {
    pub(crate) fn new(
        (fs, dir): (Arc<dyn Fs>, PathBuf),
        store_id: [u8; 16],
        generation: u32,
        cover: Cover,
        job: Option<Arc<Mutex<Compactor>>>,
    ) -> Self {
        let intervals = move |at: (u32, u64)| {
            let reached = cover.get()?(Position {
                generation: at.0,
                sequence: at.1,
            });
            if !reached {
                return None;
            }
            let end = (u32::MAX, u64::MAX);
            let d = definitions::below(&*fs, &dir, &store_id, generation, end);
            let of = |(id, d): (u32, _)| lengths(id, d);
            (d.through? >= at).then(|| d.by_id.into_iter().filter_map(of).collect())
        };
        Self {
            intervals: Box::new(intervals),
            report: job.as_ref().map(|j| lock(j).report()),
            job,
        }
    }
}

fn lengths(id: u32, d: kvik_log::entries::Definition) -> Option<(u32, IntervalLength)> {
    d.interval.map(|i| (id, i))
}

/// The examination's parts a step uses.
pub(super) struct Ctx<'a> {
    pub(super) fs: &'a dyn Fs,
    pub(super) dir: &'a Path,
    pub(super) store_id: [u8; 16],
    pub(super) clock: &'a dyn Clock,
    pub(super) segments: &'a mut dyn Segments,
}

impl Ctx<'_> {
    fn id(&self, l: &Listed, file_id: u64) -> SegmentIdentity {
        SegmentIdentity {
            store_id: self.store_id,
            file_id,
            generation: l.generation,
        }
    }

    fn path(&self, l: &Listed, file_id: u64) -> PathBuf {
        segment_path(self.dir, l.generation, file_id)
    }

    /// The segment as the catalogue has it now; `None` while the slot is driven, `Some(None)` once it is not listed.
    fn view(&mut self, file_id: u64) -> Option<Option<View>> {
        let d = self.segments.drive()?;
        Some(View::of(&d, file_id, &*self.segments, self.clock.wall().0))
    }
}

/// What the catalogue says of a segment that is up for a rebuild.
struct View {
    description: FileDescription,
    gaps: Gaps,
    /// The epoch of the uncleared finding of damage on hot.
    finding: Option<u64>,
    /// The epochs a kept name of it may carry (Q-13070).
    epochs: Vec<u64>,
    /// The epoch its kept name takes.
    epoch: u64,
    /// The covered case: a compacted file counts it.
    counted: bool,
    /// A copy may come that holds other bytes than the damaged file.
    may_come: bool,
    can_write: bool,
    /// In a restored generation, an uncompacted segment of an earlier one lies below it: definitions no file gives.
    open_below: bool,
    /// Its generation is earlier than the store's.
    older: bool,
}

impl View {
    fn of(m: &StoreManifest, file_id: u64, s: &dyn Segments, now: i64) -> Option<Self> {
        let c = m.appender().catalogue();
        let e = listed(c, file_id)?;
        let d = &e.description;
        let f = d.file_ref();
        let finding = finding(c, f);
        let (mut epochs, mut first) = (Vec::from_iter(finding), None);
        for l in c.losses() {
            if l.log_spans.iter().any(|s| s.0 == file_id) {
                epochs.extend(&l.epochs);
                first = first.into_iter().chain(l.log_epoch).min();
            }
        }
        epochs.push(NO_EPOCH);
        Some(Self {
            description: d.clone(),
            gaps: Gaps::of(c, d.generation, file_id),
            finding,
            epochs,
            epoch: finding.or(first).unwrap_or(NO_EPOCH),
            counted: counted(c, f),
            may_come: finding.is_some() && s.may_come(c, file_id, now),
            can_write: m.can_write(),
            open_below: open_below(c, d),
            older: d.generation < c.generation(),
        })
    }

    fn listed(&self) -> Listed {
        Listed::of(&self.description)
    }

    /// The epoch of a kept name beside `n` that is another file than `n`: a rename happened and no record says so.
    fn renamed(&self, fs: &dyn Fs, n: &Path) -> Option<u64> {
        let id = |p: &Path| {
            let f = fs.open(p, kvik_log::fs::OpenMode::Read).ok()?;
            f.identity().ok().flatten()
        };
        let n_id = id(n)?;
        let other = |e: &&u64| id(&kept(n, **e)).is_some_and(|k| k != n_id);
        self.epochs.iter().find(other).copied()
    }
}

fn open_below(c: &Catalogue, d: &FileDescription) -> bool {
    let newest = c.generation();
    let at = d.range.map(|r| r.0);
    c.live().any(|e| {
        let o = &e.description;
        o.kind == kind::LOG_SEGMENT
            && o.generation < newest
            && o.file_id != d.file_id
            && o.range.map(|r| r.0) < at
            && !counted(c, o.file_ref())
    })
}

/// A swap that is due: what it re-checks and records.
#[derive(Debug)]
struct Swap {
    /// `None` where the rename has happened already.
    side: Option<FileIdentity>,
    /// The description the read was judged against.
    listed: Listed,
    new: FileDescription,
    finding: Option<u64>,
    epoch: u64,
}

enum Phase {
    Read(DeviceReadBack, Vec<u8>),
    Judge(Vec<u8>, bool),
    Write(Vec<u8>, Plan, View),
    Check(Plan, View, Side),
    Swap(Box<Swap>),
}

struct Work {
    file_id: u64,
    listed: Listed,
    phase: Phase,
}

enum Resume {
    Due(Box<Swap>),
    /// The interval lengths are not known yet.
    Unsure,
    No,
}

/// What came of a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Did {
    /// A step, or nothing left to do for its file.
    Step,
    /// The slot was driven by another.
    Busy,
    /// A position or byte of the file is not recorded: the examination reads it again by its own rule.
    Back(u64),
    /// The file is rebuilt and described anew.
    Rebuilt(u64, Listed),
}

/// What the examination's own read of a file means for the rebuild.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Asked {
    Busy,
    /// Not known yet whether it is the rebuilt file: called damaged now, a good file would get a finding.
    Later,
    /// The described file, and the job takes it.
    Whole,
    /// The rebuilt file, renamed and not recorded: the record is due.
    Resumed,
    No,
}

/// The rebuilds of this process run.
pub(super) struct Rebuild {
    intervals: Intervals,
    job: Option<Arc<Mutex<Compactor>>>,
    report: Option<Reports>,
    /// The files whose losses are finished, with when to try again.
    due: BTreeMap<u64, Option<Retry>>,
    work: Option<Box<Work>>,
    backs: BTreeMap<u64, u32>,
    /// Side files that did not read back as written.
    bad_writes: u64,
}

impl Rebuild {
    pub(super) fn new(p: Parts) -> Self {
        Self {
            intervals: p.intervals,
            report: p.report,
            job: p.job,
            due: BTreeMap::new(),
            work: None,
            backs: BTreeMap::new(),
            bad_writes: 0,
        }
    }

    /// The segment the chunk job is stalled at.
    pub(super) fn stalled(&self) -> Option<u64> {
        match &lock(self.report.as_ref()?).halt {
            Some(Halt::Stalled(s)) => Some(s.file_id),
            _ => None,
        }
    }

    /// Whether `file_id` is up for a rebuild.
    pub(super) fn holds(&self, file_id: u64) -> bool {
        self.due.contains_key(&file_id) || self.work.as_ref().is_some_and(|w| w.file_id == file_id)
    }

    /// Takes a file whose losses are finished.
    pub(super) fn hand(&mut self, file_id: u64) {
        if self.backs.get(&file_id).is_none_or(|n| *n < BACKS) {
            self.due.entry(file_id).or_insert(None);
        }
    }

    /// Side files removed because the device did not give back what the job would take.
    #[cfg(test)]
    pub(super) fn bad_writes(&self) -> u64 {
        self.bad_writes
    }

    pub(super) fn working(&self) -> bool {
        self.work.is_some()
    }

    pub(super) fn next(&self, mono: u64) -> Next {
        match self.work.as_ref().map(|w| &w.phase) {
            Some(Phase::Read(..)) => Next::Device(PIECE as u64),
            Some(Phase::Judge(..)) => Next::Cpu,
            Some(Phase::Write(_, p, _) | Phase::Check(p, ..)) => Next::Device(p.len()),
            Some(Phase::Swap(_)) => Next::Device(0),
            None if self.ready(mono).is_some() => Next::Device(0),
            None => Next::Idle,
        }
    }

    fn ready(&self, mono: u64) -> Option<u64> {
        let ready = |r: &Option<Retry>| r.is_none_or(|r| r.at <= mono);
        self.due.iter().find(|(_, r)| ready(r)).map(|(f, _)| *f)
    }

    fn wait(&mut self, x: &Ctx<'_>, file_id: u64) -> Did {
        let last = self.due.get(&file_id).and_then(Option::as_ref);
        let r = Retry::after(last, x.clock.monotonic().0);
        self.due.insert(file_id, Some(r));
        Did::Step
    }

    /// Leaves the file as it is for this run.
    fn leave(&mut self, file_id: u64) -> Did {
        self.due.remove(&file_id);
        Did::Step
    }

    fn back(&mut self, file_id: u64) -> Did {
        self.due.remove(&file_id);
        *self.backs.entry(file_id).or_default() += 1;
        Did::Back(file_id)
    }

    pub(super) fn step(&mut self, x: &mut Ctx<'_>) -> Did {
        let Some(w) = self.work.take() else {
            return self.start(x);
        };
        let Work {
            file_id,
            listed,
            phase,
        } = *w;
        match phase {
            Phase::Read(rb, bytes) => self.read(x, file_id, listed, rb, bytes),
            Phase::Judge(bytes, matched) => self.judge(x, file_id, listed, bytes, matched),
            Phase::Write(old, plan, view) => self.write(x, file_id, listed, &old, plan, view),
            Phase::Check(plan, view, side) => self.check(x, file_id, listed, plan, view, side),
            Phase::Swap(s) => self.swap(x, file_id, *s),
        }
    }

    fn go(&mut self, file_id: u64, listed: Listed, phase: Phase) -> Did {
        self.work = Some(Box::new(Work {
            file_id,
            listed,
            phase,
        }));
        Did::Step
    }

    fn start(&mut self, x: &mut Ctx<'_>) -> Did {
        let Some(file_id) = self.ready(x.clock.monotonic().0) else {
            return Did::Step;
        };
        let Some(view) = x.view(file_id) else {
            return Did::Busy;
        };
        let Some(view) = view.filter(|v| !v.counted && v.description.range.is_some()) else {
            return self.leave(file_id);
        };
        if view.may_come || !view.can_write {
            return self.wait(x, file_id);
        }
        let l = view.listed();
        match DeviceReadBack::start(x.fs, &x.path(&l, file_id), l.hash, x.clock.wall().0) {
            Ok(rb) => self.go(file_id, l, Phase::Read(rb, Vec::new())),
            Err(_) => self.wait(x, file_id),
        }
    }

    fn read(
        &mut self,
        x: &Ctx<'_>,
        file_id: u64,
        listed: Listed,
        mut rb: DeviceReadBack,
        mut bytes: Vec<u8>,
    ) -> Did {
        match rb.step_feeding(PIECE, &mut |b| bytes.extend_from_slice(b)) {
            Ok(None) => self.go(file_id, listed, Phase::Read(rb, bytes)),
            // Q-13068: bytes that may be the page cache's are no source of a file.
            Ok(Some(r)) if !r.cache_dropped => self.leave(file_id),
            Ok(Some(r)) => self.go(file_id, listed, Phase::Judge(bytes, r.matched)),
            Err(_) => self.wait(x, file_id),
        }
    }

    /// Decides from the read what is left to do, against the catalogue as it is now.
    fn judge(
        &mut self,
        x: &mut Ctx<'_>,
        file_id: u64,
        listed: Listed,
        bytes: Vec<u8>,
        matched: bool,
    ) -> Did {
        let Some(view) = x.view(file_id) else {
            self.go(file_id, listed, Phase::Judge(bytes, matched));
            return Did::Busy;
        };
        let Some(view) = view else {
            return self.leave(file_id);
        };
        if view.listed() != listed {
            return self.wait(x, file_id);
        }
        let n = x.path(&listed, file_id);
        match self.resume(x, &view, file_id, &bytes, matched) {
            Resume::Due(s) => return self.go(file_id, listed, Phase::Swap(s)),
            Resume::Unsure => return self.wait(x, file_id),
            Resume::No => {}
        }
        let id = x.id(&listed, file_id);
        // Not "equal to its own plan": a writer's seal may carry a series batches block, a plan's never does.
        if matched && takes(&bytes, &id, &view.gaps) {
            let _ = swap_file::remove_side(x.fs, &n);
            return self.leave(file_id);
        }
        let Some(intervals) = self.lengths(&view, &id, &bytes) else {
            return self.wait(x, file_id);
        };
        let Ok(plan) = plan(&bytes, &id, &intervals) else {
            return self.leave(file_id);
        };
        if !held(&view, &id, &bytes, &plan) || (!matched && view.finding.is_none()) {
            return self.back(file_id);
        }
        self.go(file_id, listed, Phase::Write(bytes, plan, view))
    }

    /// Each interval series' length for the segment's index; `None` while one may be missing (Q-13069).
    fn lengths(
        &self,
        view: &View,
        id: &SegmentIdentity,
        bytes: &[u8],
    ) -> Option<HashMap<u32, IntervalLength>> {
        let last = view.description.range?.1;
        if view.open_below {
            return None;
        }
        let mut found = (self.intervals)(last)?;
        if !view.older {
            return Some(found);
        }
        // The registry file of a later generation lacks what the segment itself defines (`format.md` A.16).
        for b in &scan(bytes, id, ScanLimit::End).ok()?.batches {
            for i in BatchContent::decode_canonical(b)
                .ok()
                .into_iter()
                .flat_map(|c| c.items)
            {
                if let Item::Entry(e) = i
                    && let Entry::Definition(d) = *e
                    && let Some(l) = d.interval
                {
                    found.entry(d.id).or_insert(l);
                }
            }
        }
        Some(found)
    }

    /// The record due for a file renamed into place whose record was not written: `bytes` are their own plan, every
    /// lost position is recorded, and the file they replaced is kept.
    fn resume(
        &self,
        x: &Ctx<'_>,
        view: &View,
        file_id: u64,
        bytes: &[u8],
        matched: bool,
    ) -> Resume {
        let l = view.listed();
        let id = x.id(&l, file_id);
        // A rebuilt file is the described one again where only the seal was damaged: the finding still waits for its
        // record.
        if view.counted || (matched && view.finding.is_none()) {
            return Resume::No;
        }
        let Some(epoch) = view.renamed(x.fs, &x.path(&l, file_id)) else {
            return Resume::No;
        };
        let Some(intervals) = self.lengths(view, &id, bytes) else {
            return Resume::Unsure;
        };
        match plan(bytes, &id, &intervals) {
            Ok(p) if is_own_plan(&p, bytes) && held(view, &id, bytes, &p) => {
                Resume::Due(Box::new(Swap {
                    side: None,
                    listed: l,
                    new: restated(&view.description, &p, Sha256::digest(bytes).into()),
                    finding: view.finding,
                    epoch,
                }))
            }
            _ => Resume::No,
        }
    }

    /// What `bytes`, as the examination read them, say of the rebuild; a record that is due is taken up.
    pub(super) fn ask(
        &mut self,
        x: &mut Ctx<'_>,
        file_id: u64,
        listed: &Listed,
        bytes: &[u8],
        matched: bool,
    ) -> Asked {
        let Some(view) = x.view(file_id) else {
            return Asked::Busy;
        };
        let Some(view) = view.filter(|v| v.listed() == *listed) else {
            return Asked::No;
        };
        match self.resume(x, &view, file_id, bytes, matched) {
            Resume::Due(s) => {
                self.due.insert(file_id, None);
                self.go(file_id, *listed, Phase::Swap(s));
                return Asked::Resumed;
            }
            Resume::Unsure => return Asked::Later,
            Resume::No => {}
        }
        if matched && takes(bytes, &x.id(listed, file_id), &view.gaps) {
            return Asked::Whole;
        }
        Asked::No
    }

    fn write(
        &mut self,
        x: &Ctx<'_>,
        file_id: u64,
        listed: Listed,
        old: &[u8],
        plan: Plan,
        view: View,
    ) -> Did {
        let n = x.path(&listed, file_id);
        let mut fill = |at: u64, buf: &mut [u8]| {
            plan.read_at(old, at, buf);
        };
        match swap_file::write_side(x.fs, &n, plan.len(), &mut fill) {
            Ok(side) => self.go(file_id, listed, Phase::Check(plan, view, side)),
            Err(SwapError::Unsupported) => self.leave(file_id),
            Err(_) => self.wait(x, file_id),
        }
    }

    /// The side file as the device gives it must be the one written, hold the same batches where they were, and pass
    /// what the job asks of an input.
    fn check(
        &mut self,
        x: &Ctx<'_>,
        file_id: u64,
        listed: Listed,
        plan: Plan,
        view: View,
        side: Side,
    ) -> Did {
        let n = x.path(&listed, file_id);
        let drop_side = || {
            let _ = swap_file::remove_side(x.fs, &n);
        };
        let back = match swap_file::read_back(x.fs, &copy_tmp(&n), side.hash) {
            Ok(b) if b.cache_dropped => b,
            Ok(_) => {
                drop_side();
                return self.leave(file_id);
            }
            Err(_) => {
                drop_side();
                return self.wait(x, file_id);
            }
        };
        let gaps = view.gaps.clone().of_file(side.hash);
        let taken = admitted(&back.bytes, &x.id(&listed, file_id), &gaps);
        if !back.matched || taken.as_ref().is_ok_and(|b| *b != plan.batches) {
            drop_side();
            self.bad_writes += 1;
            return self.wait(x, file_id);
        }
        match taken {
            Ok(_) => {}
            // The job would not take these batches however they are sealed.
            Err(Cause::Unknown) => {
                drop_side();
                return self.leave(file_id);
            }
            Err(_) => {
                drop_side();
                self.bad_writes += 1;
                return self.wait(x, file_id);
            }
        }
        let s = Swap {
            side: Some(side.identity),
            listed,
            new: restated(&view.description, &plan, side.hash),
            finding: view.finding,
            epoch: view.epoch,
        };
        self.go(file_id, listed, Phase::Swap(Box::new(s)))
    }

    /// The swap and its record under one drive, so that nothing plans, releases or records between them.
    fn swap(&mut self, x: &mut Ctx<'_>, file_id: u64, s: Swap) -> Did {
        let n = x.path(&s.listed, file_id);
        let now = x.clock.wall().0;
        let Some(mut d) = x.segments.drive() else {
            let listed = s.listed;
            self.go(file_id, listed, Phase::Swap(Box::new(s)));
            return Did::Busy;
        };
        let still = View::of(&d, file_id, &*x.segments, now).is_some_and(|v| {
            v.listed() == s.listed
                && v.finding == s.finding
                && !v.counted
                && !v.may_come
                && v.can_write
        });
        if !still {
            drop(d);
            let _ = swap_file::remove_side(x.fs, &n);
            return self.wait(x, file_id);
        }
        let swapped = match s.side {
            Some(id) => swap_file::swap_in(x.fs, &n, id, s.epoch),
            // A rename whose directory sync failed, or that a stopped process left in the page cache.
            None => {
                x.fs.sync_dir(n.parent().unwrap_or(x.dir))
                    .map_err(SwapError::Unsynced)
            }
        };
        let listed = Listed::of(&s.new);
        let undo = match swapped {
            Ok(()) => match d.restate_segment(s.new, s.finding, now) {
                Ok(_) => None,
                // A failed write may have reached the disk: the next start reads which it was.
                Err(_) => Some(!d.appender().is_faulted()),
            },
            Err(SwapError::Unsynced(_)) => Some(true),
            Err(e) => {
                drop(d);
                let _ = swap_file::remove_side(x.fs, &n);
                return match e {
                    SwapError::Unsupported => self.leave(file_id),
                    _ => self.wait(x, file_id),
                };
            }
        };
        if let Some(undo) = undo {
            // Q-13067: no finding and no loss keeps the job from this file, so it goes back before the slot does.
            if undo && s.epoch == NO_EPOCH {
                let _ = x.fs.rename(&kept(&n, NO_EPOCH), &n);
            }
            drop(d);
            return self.wait(x, file_id);
        }
        drop(d);
        self.due.remove(&file_id);
        // With no finding nobody is shown the old bytes (Q-10939).
        if s.finding.is_none() && x.fs.remove_file(&kept(&n, s.epoch)).is_ok() {
            let _ = x.fs.sync_dir(n.parent().unwrap_or(x.dir));
        }
        // The job's lock comes before the slot's.
        if let Some(j) = &self.job {
            lock(j).replan();
        }
        Did::Rebuilt(file_id, listed)
    }
}

/// Whether the job takes `bytes`, or refuses them for something a new seal would not change.
fn takes(bytes: &[u8], id: &SegmentIdentity, gaps: &Gaps) -> bool {
    matches!(admitted(bytes, id, gaps), Ok(_) | Err(Cause::Unknown))
}

/// Whether recorded losses hold every described position no batch holds and every byte the plan zeroes.
fn held(view: &View, id: &SegmentIdentity, bytes: &[u8], plan: &Plan) -> bool {
    let (Some(range), Ok(report)) = (view.description.range, scan(bytes, id, ScanLimit::End))
    else {
        return false;
    };
    let g = &view.gaps;
    let f = id.file_id;
    spans(&report, bytes.len() as u64, range)
        .iter()
        .all(|s| g.holds(f, s.start, s.end, s.first, s.last))
        && plan.zeroed.iter().all(|&(a, z)| g.holds_bytes(f, a, z))
}

fn is_own_plan(p: &Plan, bytes: &[u8]) -> bool {
    p.len() == bytes.len() as u64
        && bytes[p.end as usize..] == p.seal
        && p.zeroed
            .iter()
            .all(|&(a, z)| bytes[a as usize..z as usize].iter().all(|b| *b == 0))
}

/// `d` with the hash and the range of the plan's batches.
fn restated(d: &FileDescription, p: &Plan, hash: [u8; 32]) -> FileDescription {
    let g = d.generation;
    let ends = p.batches.first().zip(p.batches.last());
    FileDescription {
        range: ends.map(|(a, z)| ((g, a.first_sequence), (g, z.last_sequence))),
        hash,
        ..d.clone()
    }
}

/// The start's rule for the names a rebuild left in `log/` (Q-10939, Q-13066, Q-13067), given `N`'s entry in `c`.
pub(crate) fn settle_kept(
    fs: &dyn Fs,
    c: &Catalogue,
    n: &Path,
    (f, epoch): (FileRef, u64),
) -> std::io::Result<()> {
    use kvik_files::corruption::Corruption;
    let link = kept(n, epoch);
    let dir = n.parent().unwrap_or(Path::new(""));
    if c.findings()
        .any(|x| x == Corruption::File { file: f, epoch })
    {
        return Ok(());
    }
    let Some(e) = c.file(f) else {
        return Ok(());
    };
    let is_described = || -> std::io::Result<bool> {
        Ok(swap_file::read_back(fs, n, e.description.hash)?.matched)
    };
    let gone = !e.is_live() || c.released().contains_key(&f);
    if gone || is_described()? || kvik_log::fs::same_file(fs, n, &link)? {
        // Row 4b's link in the unrecorded state is the evidence the rebuild resumes by, and is another file.
        fs.remove_file(&link)?;
    } else if epoch == NO_EPOCH {
        fs.rename(&link, n)?;
    } else {
        return Ok(());
    }
    fs.sync_dir(dir)
}
