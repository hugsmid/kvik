//! The examination of a hole in the log: positions a reader found in no segment, and those of a damaged segment that
//! no record lists (Q-13018). Two looks at the device that agree, at least [`DESCRIBE_RETRY_INTERVAL`] apart, make them
//! a recorded loss; one look, an I/O error or a doubtful listing never does.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use kvik_files::catalogue::Catalogue;
use kvik_log::fs::Fs;
use kvik_log::writer::share::{Background, Next};

use super::loss::{LossOutcome, LostSpan};
use super::slot::Left;
use super::{Examine, Listed, Retry, Segments, SlotSegments};
use crate::durable::loss::{Hole, Latch};
use crate::durable::manifest::listing::Blocks;
use crate::durable::manifest::{DriveError, Driver};
use crate::durable::scrub::PIECE;
use crate::env::Clock;

mod describe;
mod look;
pub(crate) mod ranges;
pub(crate) use describe::{Described, Stands};
use look::{Look, Piece, Place, Seen, Target};
use ranges::Ranges;
#[cfg(test)]
use ranges::{minus, within};

#[cfg(test)]
#[path = "hole_property.rs"]
mod property;
#[cfg(test)]
#[path = "hole_tests.rs"]
mod tests;

/// Asks the log writer for the segments never examined (Q-13246), the newest file's among them; `None` once the store
/// cannot write. Set when the log runs, after the examination is built.
pub(crate) type LogCell = Arc<OnceLock<Box<dyn Fn() -> Option<Arc<BTreeSet<u64>>> + Send + Sync>>>;

/// What the records say below a hole.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Below {
    /// The highest id described there, 0 for none, and the last position it is described with.
    pub(crate) id: u64,
    pub(crate) last: u64,
}

/// The catalogue and the log writer as this examination sees them; `None` while they cannot be asked.
pub(crate) trait Records: Segments {
    /// The positions of `first..=last` that no record explains and no compacted file serves.
    fn owed(&mut self, generation: u32, first: u64, last: u64) -> Option<Ranges>;
    /// The highest segment under `file_id` that a record describes with positions below `first` only.
    fn below(&mut self, generation: u32, file_id: u64, first: u64) -> Option<Below>;
    /// Records the positions of `l`, noted in the latch once it is known that they are recorded now.
    fn record_hole(&mut self, l: &HoleLoss<'_>, now: i64) -> Option<Result<LossOutcome, String>>;
    fn on_way(&self) -> Option<Arc<BTreeSet<u64>>>;
    /// The damaged segments that hold back the listing.
    fn blocked(&self) -> Vec<(u32, u64)>;
    /// Records the lost positions of `s`, then its description, under one drive.
    fn describe(&mut self, s: &Stands, now: i64) -> Option<Result<Described, String>>;
}

/// Lost positions that no record of a listed segment's own examination names.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HoleLoss<'a> {
    pub(crate) generation: u32,
    pub(crate) file_id: u64,
    pub(crate) listed: Option<Listed>,
    pub(crate) spans: &'a [LostSpan],
}

#[derive(Clone)]
pub(crate) struct SlotRecords {
    pub(crate) segments: SlotSegments,
    pub(crate) log: LogCell,
    pub(crate) blocks: Arc<Blocks>,
}

impl Segments for SlotRecords {
    fn segment(&mut self, file_id: u64) -> Option<Option<Listed>> {
        self.segments.segment(file_id)
    }

    fn quarantine(
        &mut self,
        file_id: u64,
        hash: [u8; 32],
        now: i64,
    ) -> Option<Result<bool, String>> {
        self.segments.quarantine(file_id, hash, now)
    }

    fn record_loss(
        &mut self,
        l: &super::SegmentLoss<'_>,
        ask_copy: bool,
        now: i64,
    ) -> Option<Result<LossOutcome, String>> {
        self.segments.record_loss(l, ask_copy, now)
    }

    fn findings(&mut self) -> Option<Left> {
        self.segments.findings()
    }

    fn drive(&mut self) -> Option<Driver> {
        self.segments.drive()
    }

    fn may_come(&self, c: &Catalogue, file_id: u64, now: i64) -> bool {
        self.segments.may_come(c, file_id, now)
    }
}

impl Records for SlotRecords {
    fn owed(&mut self, generation: u32, first: u64, last: u64) -> Option<Ranges> {
        let d = self.segments.slot.0.get()?.drive().ok()?;
        let marked = crate::durable::compact::job::release_holds(&self.segments.latch);
        d.owed_positions(generation, (first, last), marked)
    }

    fn below(&mut self, generation: u32, file_id: u64, first: u64) -> Option<Below> {
        let d = self.segments.slot.0.get()?.drive().ok()?;
        Some(d.described_below(generation, file_id, first))
    }

    fn record_hole(&mut self, l: &HoleLoss<'_>, now: i64) -> Option<Result<LossOutcome, String>> {
        let mut d = self.segments.slot.0.get()?.drive().ok()?;
        let oracle = self.segments.oracle(d.appender().catalogue());
        let latch = &self.segments.latch;
        let marked = crate::durable::compact::job::release_holds(latch);
        let found = |s: &LostSpan| latch.note_lost(l.generation, l.file_id, s);
        let r = d.record_hole_loss(l, &oracle, marked, self.segments.by, now, &found);
        Some(r.map_err(|e| e.to_string()))
    }

    fn on_way(&self) -> Option<Arc<BTreeSet<u64>>> {
        self.log.get().and_then(|f| f())
    }

    fn blocked(&self) -> Vec<(u32, u64)> {
        self.blocks.named()
    }

    fn describe(&mut self, s: &Stands, now: i64) -> Option<Result<Described, String>> {
        let mut d = self.segments.slot.0.get()?.drive().ok()?;
        let latch = &self.segments.latch;
        let marked = crate::durable::compact::job::release_holds(latch);
        let found = |l: &LostSpan| latch.note_lost(s.generation, s.file_id, l);
        let r = match d.describe_as_it_stands(s, marked, self.segments.by, now, &found) {
            Err(DriveError::AboveMark { .. }) => Ok(Described::Later),
            r => r.map_err(|e| e.to_string()),
        };
        if r == Ok(Described::Listed) {
            self.blocks.listed((s.generation, s.file_id));
        }
        Some(r)
    }
}

/// What is examined.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Subject {
    Hole(Hole),
    /// A listed segment whose file is gone, by a finding of it.
    Gone(u64),
    /// A segment no record lists that a read found damaged.
    Damaged(u64),
}

#[derive(Debug, Default)]
struct Item {
    /// The last look's pieces, if it kept any and nothing has spoken against them since.
    kept: Option<Vec<Piece>>,
    retry: Option<Retry>,
    /// The regions of a damaged segment that is settled: it is not read again for them.
    settled: Option<Vec<(u64, u64)>>,
    /// Files whose loss is in the latch and in no record: the append failed.
    noted: BTreeSet<u64>,
}

pub(crate) struct Holes {
    fs: Arc<dyn Fs>,
    dir: PathBuf,
    store_id: [u8; 16],
    clock: Arc<dyn Clock>,
    latch: Arc<Latch>,
    records: Box<dyn Records>,
    /// Listed segments the segments' examination found gone.
    gone: BTreeMap<u64, Listed>,
    items: BTreeMap<Subject, Item>,
    looking: Option<(Subject, Look)>,
    /// Agreed on, and not all asked for yet.
    agreed: Option<(Subject, Vec<Piece>)>,
    /// Present listed segments with the spans both looks gave, for the segments' examination.
    handed: Vec<(u64, Vec<LostSpan>)>,
    busy: bool,
}

/// How one examination of a subject ended.
enum Ended {
    /// Nothing is owed, or every position was found.
    Settled,
    /// Asked again after a wait, from the first look.
    Again,
    /// Asked again after a wait, with the looks so far.
    Kept,
}

impl Holes {
    pub(crate) fn new(p: &super::Parts, records: Box<dyn Records>) -> Self {
        Self {
            fs: p.fs.clone(),
            dir: p.dir.clone(),
            store_id: p.store_id,
            clock: p.clock.clone(),
            latch: p.latch.clone(),
            records,
            gone: BTreeMap::new(),
            items: BTreeMap::new(),
            looking: None,
            agreed: None,
            handed: Vec::new(),
            busy: false,
        }
    }

    fn mono(&self) -> u64 {
        self.clock.monotonic().0
    }

    /// The next subject not waiting. A hole that a wider one above it holds is that one.
    fn candidate(&self) -> Option<Subject> {
        let mono = self.mono();
        let holes = self.latch.holes();
        let inner = |h: &Hole| {
            holes.iter().any(|o| {
                o.generation == h.generation
                    && o.next > h.next
                    && o.first <= h.first
                    && h.last <= o.last
            })
        };
        let own = holes
            .iter()
            .filter(|h| !inner(h))
            .map(|h| Subject::Hole(*h));
        own.chain(self.gone.keys().map(|f| Subject::Gone(*f)))
            .chain(
                self.latch
                    .found_segments()
                    .into_iter()
                    .map(Subject::Damaged),
            )
            .find(|s| {
                self.items.get(s).is_none_or(|i| {
                    i.retry.as_ref().is_none_or(|r| r.at <= mono) && !self.is_settled(*s, i)
                })
            })
    }

    fn is_settled(&self, s: Subject, i: &Item) -> bool {
        match (s, &i.settled) {
            (Subject::Damaged(f), Some(spans)) => *spans == self.latch.found_spans(f),
            _ => false,
        }
    }

    fn start(&mut self) {
        let Some(s) = self.candidate() else {
            return;
        };
        // The store cannot write, or its log does not run yet.
        let Some(way) = self.records.on_way() else {
            return self.end(s, Ended::Again);
        };
        match self.aim(s, &way) {
            Ok(Some(look)) => self.looking = Some((s, look)),
            Ok(None) => self.busy = true,
            Err(seen) => self.seen(s, seen),
        }
    }

    /// Lists the log and finds the files to read for `s`; `Ok(None)` while the records cannot be asked.
    fn aim(&mut self, s: Subject, way: &BTreeSet<u64>) -> Result<Option<Look>, Seen> {
        const WAIT: Seen = Seen::Undecided(None);
        let file_id = match s {
            Subject::Hole(h) => h.next - 1,
            Subject::Gone(f) => f,
            Subject::Damaged(f) => match self.records.segment(f) {
                None => return Ok(None),
                // The segments' examination has it.
                Some(Some(_)) => return Err(Seen::Whole),
                Some(None) => f,
            },
        };
        if let Subject::Hole(h) = s {
            match self.records.owed(h.generation, h.first, h.last) {
                None => return Ok(None),
                Some(o) if o.is_empty() => return Err(Seen::Whole),
                Some(_) => {}
            }
        }
        let place = Place {
            fs: &*self.fs,
            dir: &self.dir,
            store_id: self.store_id,
        };
        let doubt = |_| Seen::Undecided(Some(file_id));
        let names = place.list().map_err(doubt)?;
        // A directory without the newest file is not the log's: the open segment, or the mark's.
        if way.last().is_none_or(|f| names.get(*f).is_none()) {
            return Err(Seen::Undecided(Some(file_id)));
        }
        let (generation, first, last, next) = match s {
            Subject::Hole(h) => (h.generation, Some(h.first), h.last, h.next),
            Subject::Gone(f) => {
                let l = self.gone[&f];
                let (a, z) = l.range.ok_or(Seen::Whole)?;
                let above = place.base_above(&names, l.generation, f).map_err(doubt)?;
                let (next, base) = above.ok_or(Seen::Undecided(Some(f)))?;
                (l.generation, Some(a.1), z.1.max(base - 1), next)
            }
            Subject::Damaged(f) => {
                let n = names.get(f).ok_or(WAIT)?;
                let above = place.base_above(&names, n.generation, f).map_err(doubt)?;
                let (next, base) = above.ok_or(WAIT)?;
                let first = place.own_base(n).map_err(doubt)?;
                (n.generation, first, base - 1, next)
            }
        };
        let limit = first.unwrap_or(u64::MAX);
        let under = if first.is_some() { next } else { file_id };
        let Some(below) = self.records.below(generation, under, limit) else {
            return Ok(None);
        };
        let start = match below.id {
            0 if generation == 0 => Some(1),
            0 => None,
            _ => Some(below.last + 1),
        };
        let target = Target {
            generation,
            first,
            damaged: matches!(s, Subject::Damaged(_)).then_some(file_id),
            start: first.or(start),
            last,
            next,
            floor: below.id,
        };
        let look = Look::begin(place, &names, target)?;
        if look.ids().any(|f| way.contains(&f)) {
            return Err(WAIT);
        }
        Ok(Some(look))
    }

    fn read(&mut self) {
        let Some((s, mut look)) = self.looking.take() else {
            return;
        };
        let place = Place {
            fs: &*self.fs,
            dir: &self.dir,
            store_id: self.store_id,
        };
        match look.step(place, self.clock.wall().0, &mut *self.records) {
            None => self.looking = Some((s, look)),
            Some(seen) => self.seen(s, seen),
        }
    }

    /// Takes what a look found: two that agree are acted on.
    fn seen(&mut self, s: Subject, seen: Seen) {
        match seen {
            Seen::Whole => self.end(s, Ended::Settled),
            Seen::Sound => {
                if let Subject::Damaged(f) = s {
                    self.latch.withdraw(f);
                }
                self.end(s, Ended::Settled);
            }
            Seen::Undecided(file) => {
                self.name(s, file);
                self.end(s, Ended::Again);
            }
            Seen::Lost(pieces) => {
                let named = pieces.first().map(|p| p.file_id);
                self.name(s, named);
                let mono = self.mono();
                let item = self.items.entry(s).or_default();
                if item.kept.as_ref() == Some(&pieces) {
                    self.agreed = Some((s, pieces));
                    return;
                }
                item.kept = Some(pieces);
                item.retry = Some(Retry::after(None, mono));
            }
        }
    }

    /// Asks for what the looks agreed on. Every request is one that may be made again.
    fn act(&mut self) {
        let Some((s, pieces)) = self.agreed.take() else {
            return;
        };
        let now = self.clock.wall().0;
        let mut ended = Ended::Settled;
        for p in &pieces {
            let r = match (p.listed, p.gone) {
                (Some(_), false) => {
                    self.handed.push((p.file_id, p.spans.clone()));
                    ended = Ended::Kept;
                    continue;
                }
                (Some(l), true) => match self.records.quarantine(p.file_id, l.hash, now) {
                    Some(Ok(_)) => self.record(s, p, now),
                    None => None,
                    Some(Err(e)) => Some(Err(e)),
                },
                (None, _) => self.record(s, p, now),
            };
            match r {
                None => {
                    self.busy = true;
                    self.agreed = Some((s, pieces));
                    return;
                }
                Some(Ok(LossOutcome::MayCome)) => {
                    // The finding speaks for it.
                    ended = Ended::Kept;
                }
                Some(Ok(LossOutcome::Conflict) | Err(_)) => return self.end(s, Ended::Again),
                Some(Ok(
                    LossOutcome::Recorded(_) | LossOutcome::Nothing | LossOutcome::Covered,
                )) => {}
            }
        }
        self.name(s, None);
        self.end(s, ended);
    }

    fn record(&mut self, s: Subject, p: &Piece, now: i64) -> Option<Result<LossOutcome, String>> {
        let l = HoleLoss {
            generation: p.generation,
            file_id: p.file_id,
            listed: p.listed,
            spans: &p.spans,
        };
        let r = self.records.record_hole(&l, now);
        let noted = &mut self.items.entry(s).or_default().noted;
        match r {
            Some(Err(_)) => noted.insert(p.file_id),
            Some(Ok(_)) => noted.remove(&p.file_id),
            None => false,
        };
        r
    }

    fn name(&self, s: Subject, file_id: Option<u64>) {
        self.latch.name_hole(key(s), file_id);
    }

    fn end(&mut self, s: Subject, how: Ended) {
        let mono = self.mono();
        let item = self.items.entry(s).or_default();
        item.retry = Some(Retry::after(item.retry.as_ref(), mono));
        match how {
            Ended::Settled => {
                item.kept = None;
                // The file is back, or a compacted one holds it, after an append that failed.
                for f in std::mem::take(&mut item.noted) {
                    self.latch.withdraw(f);
                }
                self.name(s, None);
                match s {
                    Subject::Hole(h) => self.latch.settle_hole(&h),
                    Subject::Gone(f) => {
                        self.gone.remove(&f);
                    }
                    Subject::Damaged(f) => {
                        let spans = self.latch.found_spans(f);
                        self.items.entry(s).or_default().settled = Some(spans);
                    }
                }
            }
            Ended::Again => item.kept = None,
            Ended::Kept => {}
        }
    }
}

/// By what health's names are kept: the kind of subject, and the segment.
fn key(s: Subject) -> (u8, u64, u64) {
    match s {
        Subject::Hole(h) => (0, h.next, h.first),
        Subject::Gone(f) => (1, f, 0),
        Subject::Damaged(f) => (2, f, 0),
    }
}

impl Background for Holes {
    fn next(&mut self) -> Next {
        if std::mem::take(&mut self.busy) {
            Next::Idle
        } else if self.agreed.is_some() {
            Next::Device(0)
        } else if self.looking.is_some() || self.candidate().is_some() {
            Next::Device(PIECE as u64)
        } else {
            Next::Idle
        }
    }

    fn step(&mut self) {
        if self.agreed.is_some() {
            self.act();
        } else if self.looking.is_some() {
            self.read();
        } else {
            self.start();
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum At {
    Segments,
    Holes,
    Describe,
}

/// The examinations as one turn of the maintenance thread, in this order.
pub(crate) struct Examination {
    pub(crate) segments: Examine,
    pub(crate) holes: Holes,
    describe: describe::Describe,
    /// Whose step [`Background::next`] named.
    at: At,
}

impl Examination {
    pub(crate) fn new(p: super::Parts, records: impl Records + Clone + 'static) -> Self {
        let holes = Holes::new(&p, Box::new(records.clone()));
        let describe = describe::Describe::new(&p, Box::new(records));
        Self {
            segments: Examine::new(p),
            holes,
            describe,
            at: At::Segments,
        }
    }
}

impl Background for Examination {
    fn next(&mut self) -> Next {
        self.holes.gone.append(&mut self.segments.gone);
        self.at = At::Segments;
        let mut n = self.segments.next();
        if n == Next::Idle {
            self.at = At::Holes;
            n = self.holes.next();
        }
        if n == Next::Idle {
            self.at = At::Describe;
            n = self.describe.next();
        }
        n
    }

    fn step(&mut self) {
        match self.at {
            At::Segments => self.segments.step(),
            At::Holes => {
                self.holes.step();
                self.segments.handed.extend(self.holes.handed.drain(..));
            }
            At::Describe => self.describe.step(),
        }
    }
}
