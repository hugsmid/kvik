//! The examination of a sealed segment that a read or the scheduled check found damaged: one device read, begun with
//! a fresh drop, feeds the hash and the log scan the same bytes, and repair design A1.3's table decides what is
//! written (Q-10420, Q-10421, Q-11567). A lost position is recorded once no copy may come and no compacted run holds it
//! (A2.3); a file whose losses are finished goes to the rebuild.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::Fs;
use kvik_log::scan::{InvalidRegion, ScanLimit, scan};
use kvik_log::writer::share::{Background, Next};
use kvik_log::writer::{DESCRIBE_RETRY_INTERVAL, DESCRIBE_RETRY_MAX};

use super::copy::{Attachment, CopyAnswer, CopyOracle, Oracle};
use super::driver::{RepairDriver, SeriesSpans};
use super::rebuild::{self, Asked, Did, Rebuild};
use crate::durable::loss::Latch;
use crate::durable::manifest::Driver;
use crate::durable::release::DeviceReadBack;
use crate::durable::scrub::{Handle, PIECE, SlotSource};
use crate::env::Clock;

pub(crate) mod loss;
use loss::{LossOutcome, LostSpan, Range, Recorder, SegmentLoss, series, spans};

#[cfg(test)]
pub(crate) mod loss_tests;
#[cfg(test)]
mod series_tests;
#[cfg(test)]
pub(crate) mod tests;

/// What put a segment up for examination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    /// The scheduled check's set: two reads mismatched.
    Check,
    /// A reader's found span.
    Reader,
    /// An uncleared finding with no examination in this run (Q-12738).
    Finding,
    /// A recorded loss names it: a rebuild that never ran or never got its record leaves nothing else.
    Loss,
    /// The chunk job is stalled at it.
    Stalled,
}

impl Why {
    /// Read for what an earlier run or the job left: nothing says this run's reads found damage.
    fn left(self) -> bool {
        matches!(self, Self::Finding | Self::Loss | Self::Stalled)
    }
}

/// A listed, live, sealed segment on hot, as the catalogue gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Listed {
    pub(crate) generation: u32,
    pub(crate) range: Option<Range>,
    pub(crate) hash: [u8; 32],
}

impl Listed {
    pub(crate) fn of(d: &FileDescription) -> Self {
        Self {
            generation: d.generation,
            range: d.range,
            hash: d.hash,
        }
    }
}

/// What an examination decided (repair design A1.3's table), kept for the run as the examined mark.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Examined {
    pub(crate) listed: Listed,
    /// The deciding read's hash is the catalogue's.
    pub(crate) matched: bool,
    /// The log scan's invalid regions in the deciding read's bytes.
    pub(crate) regions: Vec<InvalidRegion>,
    /// The described positions no batch of those bytes holds.
    pub(crate) lost: Vec<LostSpan>,
    /// The segment's series, where its index lists every one.
    pub(crate) series: Option<SeriesSpans>,
    /// The deciding read began with the file's cached pages dropped.
    pub(crate) cache_dropped: bool,
    /// The file was rebuilt in this run, or its rebuild's record is due: `listed` says as what.
    pub(crate) rebuilt: bool,
}

impl Examined {
    /// Whether a reader's span on the file is accounted for.
    fn marks(&self) -> bool {
        self.rebuilt || self.row() != 1
    }

    /// A1.3's row: 1 whole, 2 damage where no batch is, 3 damaged batches, 4 a sealed bad batch.
    pub(crate) fn row(&self) -> u8 {
        match (self.matched, whole(&self.regions, &self.lost)) {
            (true, true) => 1,
            (false, true) => 2,
            (false, false) => 3,
            (true, false) => 4,
        }
    }
}

/// Whether a scan found every batch: a lost position counts as a region, as a damaged last batch beside an unreadable
/// trailer is the scan's tail and no region (Q-12739).
fn whole(regions: &[InvalidRegion], lost: &[LostSpan]) -> bool {
    regions.is_empty() && lost.is_empty()
}

/// The catalogue as the examination sees it; `None` while the slot is driven.
pub(crate) trait Segments: Send {
    /// Segment `file_id` if listed, live, sealed and on hot; `Some(None)` if not.
    fn segment(&mut self, file_id: u64) -> Option<Option<Listed>>;
    /// Appends a `0x26` reason 1 naming the segment if it is still listed with `hash` and no uncleared record names
    /// it: whether one was appended, or why the append failed.
    fn quarantine(
        &mut self,
        file_id: u64,
        hash: [u8; 32],
        now: i64,
    ) -> Option<Result<bool, String>>;
    /// Records the lost spans of `l`; `ask_copy` where a copy, if one may come, holds other bytes than the file (I-9).
    fn record_loss(
        &mut self,
        l: &SegmentLoss<'_>,
        ask_copy: bool,
        now: i64,
    ) -> Option<Result<LossOutcome, String>>;
    /// The listed, live segments on hot an uncleared record says are damaged there, and those a loss names.
    fn findings(&mut self) -> Option<Left>;
    /// The manifest, for the rebuild's re-check and record; `None` while the slot is driven.
    fn drive(&mut self) -> Option<Driver>;
    /// Whether a copy of `file_id` may still come from the backup.
    fn may_come(&self, c: &Catalogue, file_id: u64, now: i64) -> bool;
}

/// The segments earlier runs left something of.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Left {
    pub(crate) findings: BTreeSet<u64>,
    pub(crate) losses: BTreeSet<u64>,
}

/// The slot's catalogue plus whether a backup is attached in this run (A1.3 step 1).
#[derive(Clone)]
pub(crate) struct SlotSegments {
    pub(crate) slot: SlotSource,
    pub(crate) attached: Arc<crate::durable::backup::Gauge>,
    pub(crate) latch: Arc<Latch>,
    pub(crate) by: Recorder,
    pub(crate) driver: Arc<RepairDriver>,
}

impl SlotSegments {
    fn oracle(&self, c: &Catalogue) -> Oracle<'_> {
        Oracle {
            attachment: Attachment::of(c, self.attached.attached.load(Ordering::SeqCst)),
            answers: &self.attached.answers,
        }
    }
}

impl Segments for SlotSegments {
    fn segment(&mut self, file_id: u64) -> Option<Option<Listed>> {
        let d = self.drive()?;
        let e = crate::durable::manifest::segment_loss::listed(d.appender().catalogue(), file_id);
        Some(e.map(|e| Listed::of(&e.description)))
    }

    fn quarantine(
        &mut self,
        file_id: u64,
        hash: [u8; 32],
        now: i64,
    ) -> Option<Result<bool, String>> {
        let mut d = self.slot.0.get()?.drive().ok()?;
        Some(
            d.quarantine_segment(file_id, hash, now)
                .map(|e| e.is_some())
                .map_err(|e| e.to_string()),
        )
    }

    fn record_loss(
        &mut self,
        l: &SegmentLoss<'_>,
        ask_copy: bool,
        now: i64,
    ) -> Option<Result<LossOutcome, String>> {
        let mut d = self.slot.0.get()?.drive().ok()?;
        // Asked under the drive of the append (I-9).
        let oracle = self.oracle(d.appender().catalogue());
        let copy = ask_copy.then_some(&oracle as &dyn CopyOracle);
        let marked = crate::durable::compact::job::release_holds(&self.latch);
        let r = d.record_segment_loss(l, copy, marked, self.by, now);
        if let (Ok(LossOutcome::Recorded(_) | LossOutcome::Nothing), Some(s), Some(range)) =
            (&r, l.series, l.range)
        {
            self.driver
                .note_series(d.appender().catalogue(), range, l.spans, s);
        }
        Some(r.map_err(|e| e.to_string()))
    }

    fn findings(&mut self) -> Option<Left> {
        use crate::durable::manifest::{findings, segment_loss::named_by_losses};
        let d = self.drive()?;
        let c = d.appender().catalogue();
        Some(Left {
            findings: findings(c).map(|e| e.description.file_id).collect(),
            losses: named_by_losses(c).map(|e| e.description.file_id).collect(),
        })
    }

    fn drive(&mut self) -> Option<Driver> {
        self.slot.0.get()?.drive().ok()
    }

    fn may_come(&self, c: &Catalogue, file_id: u64, now: i64) -> bool {
        let file = FileRef {
            kind: kind::LOG_SEGMENT,
            file_id,
        };
        self.oracle(c).answer(file, now) == CopyAnswer::MayCome
    }
}

/// One device read of the examination.
#[derive(Clone, Debug)]
struct Pass {
    matched: bool,
    regions: Vec<InvalidRegion>,
    lost: Vec<LostSpan>,
    series: Option<SeriesSpans>,
    cache_dropped: bool,
}

impl Pass {
    fn examined(self, listed: Listed) -> Examined {
        Examined {
            listed,
            matched: self.matched,
            regions: self.regions,
            lost: self.lost,
            series: self.series,
            cache_dropped: self.cache_dropped,
            rebuilt: false,
        }
    }
}

struct Reading {
    file_id: u64,
    why: Why,
    listed: Listed,
    rb: DeviceReadBack,
    bytes: Vec<u8>,
    first: Option<Pass>,
}

/// A read the rebuild is asked about before anything is decided from it.
struct Judging {
    file_id: u64,
    why: Why,
    listed: Listed,
    bytes: Vec<u8>,
    pass: Pass,
    first: Option<Pass>,
}

/// A file whose examination decided nothing yet: tried again after `wait`, doubling to the cap (A-3's retry set).
#[derive(Clone, Copy, Debug)]
pub(super) struct Retry {
    wait: Duration,
    /// Monotonic nanoseconds.
    pub(super) at: u64,
}

impl Retry {
    pub(super) fn after(last: Option<&Retry>, mono: u64) -> Self {
        let wait = last.map_or(DESCRIBE_RETRY_INTERVAL, |r| {
            (r.wait * 2).min(DESCRIBE_RETRY_MAX)
        });
        Self {
            wait,
            at: mono.saturating_add(wait.as_nanos() as u64),
        }
    }
}

/// What the examination is built from.
pub(crate) struct Parts {
    pub(crate) fs: Arc<dyn Fs>,
    pub(crate) dir: PathBuf,
    pub(crate) store_id: [u8; 16],
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) segments: Box<dyn Segments>,
    pub(crate) latch: Arc<Latch>,
    pub(crate) check: Option<Arc<Handle>>,
    /// Rebuilds in place; `None` leaves a damaged file as it is.
    pub(crate) rebuild: Option<rebuild::Parts>,
}

/// The examination: one turn of the maintenance thread, after the chunk job's and before the check's (A1.3).
pub(crate) struct Examine {
    fs: Arc<dyn Fs>,
    dir: PathBuf,
    store_id: [u8; 16],
    clock: Arc<dyn Clock>,
    segments: Box<dyn Segments>,
    latch: Arc<Latch>,
    check: Option<Arc<Handle>>,
    /// The examined mark, for the run: a reader's span on a segment here is not read again.
    examined: BTreeMap<u64, Examined>,
    retry: BTreeMap<u64, Retry>,
    reading: Option<Box<Reading>>,
    judging: Option<Box<Judging>>,
    /// A decision whose `0x26` is not appended yet.
    to_record: Option<(u64, Examined)>,
    /// Files whose lost spans are not recorded yet, with when to ask again; `None` at once.
    owed: BTreeMap<u64, Option<Retry>>,
    /// What earlier runs left and this one has not examined; `None` until the catalogue was asked.
    findings: Option<BTreeMap<u64, Why>>,
    /// The segments read in this run because the job stalled at them.
    stalled: BTreeSet<u64>,
    rebuild: Option<Rebuild>,
    busy: bool,
}

impl Examine {
    pub(crate) fn new(p: Parts) -> Self {
        Self {
            fs: p.fs,
            dir: p.dir,
            store_id: p.store_id,
            clock: p.clock,
            segments: p.segments,
            latch: p.latch,
            check: p.check,
            examined: BTreeMap::new(),
            retry: BTreeMap::new(),
            reading: None,
            judging: None,
            to_record: None,
            owed: BTreeMap::new(),
            findings: None,
            stalled: BTreeSet::new(),
            rebuild: p.rebuild.map(Rebuild::new),
            busy: false,
        }
    }

    /// What the examination decided of segment `file_id` in this run.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn examined(&self, file_id: u64) -> Option<&Examined> {
        self.examined.get(&file_id)
    }

    #[cfg(test)]
    pub(crate) fn rebuild_with(&mut self, p: rebuild::Parts) {
        self.rebuild = Some(Rebuild::new(p));
    }

    #[cfg(test)]
    pub(crate) fn over(&mut self, segments: Box<dyn Segments>) {
        self.segments = segments;
    }

    #[cfg(test)]
    pub(crate) fn bad_writes(&self) -> u64 {
        self.rebuild.as_ref().map_or(0, Rebuild::bad_writes)
    }

    fn mono(&self) -> u64 {
        self.clock.monotonic().0
    }

    /// The segment the job is stalled at, unless this run has read it.
    fn stalled(&self) -> Option<u64> {
        let r = self.rebuild.as_ref()?;
        r.stalled().filter(|f| {
            !self.stalled.contains(f)
                && !r.holds(*f)
                && !self.examined.get(f).is_some_and(|e| e.marks())
        })
    }

    /// The next segment to examine: the check's set first, then a reader's span not yet examined, then
    /// what an earlier run left and what the job is stalled at.
    fn candidate(&self) -> Option<(u64, Why)> {
        let mono = self.mono();
        let waiting = |f: &u64| self.retry.get(f).is_some_and(|r| mono < r.at);
        let check = self
            .check
            .as_ref()
            .map(|h| h.damaged_segments())
            .unwrap_or_default();
        check
            .into_iter()
            .map(|(f, _)| (f, Why::Check))
            .chain(
                self.latch
                    .found_segments()
                    .into_iter()
                    .filter(|f| !self.examined.get(f).is_some_and(Examined::marks))
                    .map(|f| (f, Why::Reader)),
            )
            .chain(self.findings.iter().flatten().map(|(&f, &why)| (f, why)))
            .chain(self.stalled().map(|f| (f, Why::Stalled)))
            .find(|(f, _)| !waiting(f))
    }

    fn wait(&mut self, file_id: u64) {
        let r = Retry::after(self.retry.get(&file_id), self.mono());
        self.retry.insert(file_id, r);
    }

    fn path(&self, generation: u32, file_id: u64) -> PathBuf {
        crate::durable::release_executor::segment_path(&self.dir, generation, file_id)
    }

    fn begin(&mut self, file_id: u64, why: Why, listed: Listed, first: Option<Pass>) {
        let path = self.path(listed.generation, file_id);
        let now = self.clock.wall().0;
        match DeviceReadBack::start(&*self.fs, &path, listed.hash, now) {
            Ok(rb) => {
                self.reading = Some(Box::new(Reading {
                    file_id,
                    why,
                    listed,
                    rb,
                    bytes: Vec::new(),
                    first,
                }));
            }
            Err(_) => self.wait(file_id),
        }
    }

    fn start(&mut self) {
        let Some((file_id, why)) = self.candidate() else {
            if self.findings.is_none() {
                let Some(left) = self.segments.findings() else {
                    self.busy = true;
                    return;
                };
                let losses = left.losses.iter().filter(|_| self.rebuild.is_some());
                let mut f: BTreeMap<_, _> = losses.map(|f| (*f, Why::Loss)).collect();
                f.extend(left.findings.iter().map(|f| (*f, Why::Finding)));
                f.retain(|f, _| !self.examined.contains_key(f));
                self.findings = Some(f);
            }
            return;
        };
        match self.segments.segment(file_id) {
            None => self.busy = true,
            Some(None) => {
                self.found(file_id);
                self.wait(file_id);
            }
            Some(Some(listed)) => self.begin(file_id, why, listed, None),
        }
    }

    fn read(&mut self) {
        let Some(mut r) = self.reading.take() else {
            return;
        };
        let bytes = &mut r.bytes;
        let rb = match r
            .rb
            .step_feeding(PIECE, &mut |b| bytes.extend_from_slice(b))
        {
            Ok(None) => {
                self.reading = Some(r);
                return;
            }
            Ok(Some(rb)) => rb,
            Err(_) => return self.wait(r.file_id),
        };
        let id = SegmentIdentity {
            store_id: self.store_id,
            file_id: r.file_id,
            generation: r.listed.generation,
        };
        // A refusal (another store, a newer version) names no region and no lost position: only the hash speaks for
        // the file, and nothing is recorded lost (Q-12739).
        let (regions, lost, series) = scan(&r.bytes, &id, ScanLimit::End)
            .map(|s| {
                let range = r.listed.range;
                let lost = range.map(|d| spans(&s, r.bytes.len() as u64, d));
                let series = range.and_then(|d| series(&s, d));
                (s.regions, lost.unwrap_or_default(), series)
            })
            .unwrap_or_default();
        let pass = Pass {
            matched: rb.matched,
            regions,
            lost,
            series,
            cache_dropped: rb.cache_dropped,
        };
        let j = Judging {
            file_id: r.file_id,
            why: r.why,
            listed: r.listed,
            bytes: r.bytes,
            pass,
            first: r.first,
        };
        // A file renamed into place whose record is due must not be called damaged, and one the job takes as it is
        // needs no second read.
        if self.rebuild.is_some() && j.pass.cache_dropped && (!j.pass.matched || j.why.left()) {
            self.judging = Some(Box::new(j));
            return self.judge();
        }
        self.passed(j);
    }

    fn judge(&mut self) {
        let Some(j) = self.judging.take() else {
            return;
        };
        let asked =
            self.with_rebuild(|r, x| r.ask(x, j.file_id, &j.listed, &j.bytes, j.pass.matched));
        match asked {
            Some(Asked::Busy) => {
                self.busy = true;
                self.judging = Some(j);
            }
            Some(a @ (Asked::Whole | Asked::Resumed)) => {
                self.read_for(j.file_id, j.why);
                self.retry.remove(&j.file_id);
                let mut ex = j.pass.examined(j.listed);
                ex.rebuilt = a == Asked::Resumed;
                self.examined.insert(j.file_id, ex);
                self.found(j.file_id);
            }
            Some(Asked::Later) => self.wait(j.file_id),
            Some(Asked::No) | None => self.passed(*j),
        }
    }

    /// Runs `f` with what the rebuild needs of the examination.
    fn with_rebuild<T>(
        &mut self,
        f: impl FnOnce(&mut Rebuild, &mut rebuild::Ctx<'_>) -> T,
    ) -> Option<T> {
        let mut x = rebuild::Ctx {
            fs: &*self.fs,
            dir: &self.dir,
            store_id: self.store_id,
            clock: &*self.clock,
            segments: &mut *self.segments,
        };
        self.rebuild.as_mut().map(|r| f(r, &mut x))
    }

    fn rebuild(&mut self) {
        match self.with_rebuild(Rebuild::step) {
            Some(Did::Busy) => self.busy = true,
            Some(Did::Back(file_id)) => {
                self.examined.remove(&file_id);
                self.findings
                    .get_or_insert_default()
                    .insert(file_id, Why::Finding);
                self.wait(file_id);
            }
            Some(Did::Rebuilt(file_id, listed)) => {
                let ex = Examined {
                    listed,
                    matched: true,
                    regions: Vec::new(),
                    lost: Vec::new(),
                    series: None,
                    cache_dropped: true,
                    rebuilt: true,
                };
                self.examined.insert(file_id, ex);
                self.found(file_id);
            }
            Some(Did::Step) | None => {}
        }
    }

    /// Hands a file whose losses are finished to the rebuild.
    fn hand(&mut self, file_id: u64) {
        if let Some(r) = &mut self.rebuild {
            r.hand(file_id);
        }
    }

    fn passed(&mut self, j: Judging) {
        let Judging {
            file_id,
            why,
            listed,
            pass,
            first,
            ..
        } = j;
        if first.is_none() && second_read(why, &pass) {
            return self.begin(file_id, why, listed, Some(pass));
        }
        // Q-10256, Q-11569: a matching read then a mismatching one decides nothing, whatever the cache.
        if first.is_some_and(|f| f.matched) && !pass.matched {
            return self.wait(file_id);
        }
        self.decide(file_id, why, pass.examined(listed));
    }

    fn decide(&mut self, file_id: u64, why: Why, ex: Examined) {
        self.retry.remove(&file_id);
        self.owed.remove(&file_id);
        self.found(file_id);
        self.read_for(file_id, why);
        match ex.row() {
            // The uncleared finding stands whatever this read says (Q-12738); a described file the job does not take
            // is sealed badly.
            1 if why.left() => {
                if ex.cache_dropped {
                    self.hand(file_id);
                }
            }
            // Q-11768: no mark for row 1; a span found again is examined after the retry wait.
            1 => {
                self.latch.withdraw(file_id);
                self.handed(file_id, true);
                self.wait(file_id);
            }
            4 => {
                self.handed(file_id, false);
                self.owe(file_id, &ex);
            }
            _ => self.to_record = Some((file_id, ex.clone())),
        }
        self.examined.insert(file_id, ex);
        if self.to_record.is_some() {
            self.record();
        }
    }

    /// The finding of segment `file_id` needs no further read in this run.
    fn found(&mut self, file_id: u64) {
        if let Some(f) = &mut self.findings {
            f.remove(&file_id);
        }
    }

    /// The job's stall at `file_id` needs no further read in this run.
    fn read_for(&mut self, file_id: u64, why: Why) {
        if why.left() {
            self.stalled.insert(file_id);
        }
    }

    /// Q-10378: nothing is recorded lost, and nothing rebuilt, from a read that may be the page cache's.
    fn owe(&mut self, file_id: u64, ex: &Examined) {
        match (ex.cache_dropped, ex.lost.is_empty()) {
            (true, false) => {
                self.owed.insert(file_id, None);
            }
            (true, true) => self.hand(file_id),
            (false, _) => {}
        }
    }

    /// The next file whose lost spans are to be asked for again now.
    fn owing(&self) -> Option<u64> {
        let mono = self.mono();
        self.owed
            .iter()
            .find(|(_, r)| r.is_none_or(|r| r.at <= mono))
            .map(|(f, _)| *f)
    }

    fn record_loss(&mut self, file_id: u64) {
        let Some(ex) = self.examined.get(&file_id) else {
            self.owed.remove(&file_id);
            return;
        };
        let loss = SegmentLoss {
            file_id,
            generation: ex.listed.generation,
            range: ex.listed.range,
            hash: ex.listed.hash,
            spans: &ex.lost,
            series: ex.series.as_ref(),
        };
        let now = self.clock.wall().0;
        // Row 4's bytes are the described ones, so any copy holds the same (Q-10421).
        match self.segments.record_loss(&loss, !ex.matched, now) {
            None => self.busy = true,
            Some(Ok(LossOutcome::Recorded(_) | LossOutcome::Nothing)) => {
                self.owed.remove(&file_id);
                self.hand(file_id);
            }
            Some(Ok(LossOutcome::Conflict)) => {
                self.owed.remove(&file_id);
                self.examined.remove(&file_id);
                // Asked again, so that a finding of the file as now described is read again.
                self.findings = None;
                self.wait(file_id);
            }
            Some(Ok(LossOutcome::MayCome | LossOutcome::Covered) | Err(_)) => {
                let last = self.owed.get(&file_id).and_then(Option::as_ref);
                let r = Retry::after(last, self.mono());
                self.owed.insert(file_id, Some(r));
            }
        }
    }

    fn handed(&self, file_id: u64, transient: bool) {
        if let Some(h) = &self.check {
            h.examined(file_id, transient);
        }
    }

    fn record(&mut self) {
        let Some((file_id, ex)) = self.to_record.take() else {
            return;
        };
        let now = self.clock.wall().0;
        match self.segments.quarantine(file_id, ex.listed.hash, now) {
            None => {
                self.busy = true;
                self.to_record = Some((file_id, ex));
            }
            Some(Ok(_)) => {
                self.handed(file_id, false);
                self.owe(file_id, &ex);
            }
            Some(Err(_)) => {
                self.examined.remove(&file_id);
                self.wait(file_id);
            }
        }
    }
}

/// The two-read rule, whoever reads: a reader's span or an earlier run's finding with a mismatch or a region is read
/// again with a fresh drop, and a mismatch read through the cache is read again (A1.3, Q-10256).
fn second_read(why: Why, p: &Pass) -> bool {
    (why != Why::Check && (!p.matched || !whole(&p.regions, &p.lost)))
        || (!p.matched && !p.cache_dropped)
}

impl Background for Examine {
    fn next(&mut self) -> Next {
        if std::mem::take(&mut self.busy) {
            return Next::Idle;
        }
        let rebuild = self
            .rebuild
            .as_ref()
            .map(|r| (r.working(), r.next(self.mono())));
        if self.to_record.is_some() || self.owing().is_some() {
            Next::Device(0)
        } else if self.judging.is_some() {
            Next::Cpu
        } else if let Some((true, n)) = rebuild {
            // One segment in memory at a time.
            n
        } else if self.reading.is_some() || self.candidate().is_some() {
            Next::Device(PIECE as u64)
        } else if self.findings.is_none() {
            Next::Device(0)
        } else {
            rebuild.map_or(Next::Idle, |(_, n)| n)
        }
    }

    fn step(&mut self) {
        if self.to_record.is_some() {
            self.record();
        } else if let Some(file_id) = self.owing() {
            self.record_loss(file_id);
        } else if self.judging.is_some() {
            self.judge();
        } else if self.rebuild.as_ref().is_some_and(Rebuild::working) {
            self.rebuild();
        } else if self.reading.is_some() {
            self.read();
        } else if self.candidate().is_some() || self.findings.is_none() {
            self.start();
        } else {
            self.rebuild();
        }
    }
}
