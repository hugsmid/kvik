//! Losses found while the store is open (spec §3 Recovery rule 2, §11 Health, Q-200), and the merge of the sources of
//! loss reports into one report per loss. [`Finder`] finds them in what a log reader returns, [`Watch`] is the reader
//! that finds them for `losses` and `health` (Q-927), and the [`Latch`] holds what every finder of the process found.

mod finder;
mod held;
mod holes;
mod in_parts;
mod recorded;
mod regions;
pub(crate) mod reports;
mod served;
pub(crate) mod stage;
mod standing;
mod watch;

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use kvik_log::manifest::LostRange;
use kvik_log::reader::{LogReader, TAIL};
use kvik_log::writer::Position as LogPos;

pub(crate) use finder::{Ended, Find, Finder};
pub(crate) use held::Served;
pub(crate) use holes::Hole;
pub(crate) use in_parts::InParts;
pub(crate) use recorded::beyond;
pub(crate) use regions::{Regions, recorded_holds};
pub(crate) use reports::{Reported, Reports, StepError};
pub(crate) use served::{ServedRanges, unserved};
pub(crate) use watch::Watch;

use super::index::log_pos;
use super::manifest::Bell;
use crate::env::Clock;
use crate::health::{LossKind, LossReport};
use crate::types::Position;

#[derive(Debug, Default)]
struct State {
    /// Ordered by first position, no two overlapping.
    found: Vec<LossReport>,
    /// Lost ranges the writer's decisions have not yet taken in.
    fresh: Vec<Fresh>,
    /// Files being listed again or listed since the last decision, for the duplicate check (Q-13257).
    claims: Vec<Claim>,
    /// Every closed range taken, in the order taken, once per region (Q-938).
    closed: Vec<(LogPos, LogPos)>,
    regions: Regions,
    /// Compacted files a check or read-back failed, by generation and `file_id`, with the first failure and
    /// since when it is known: for this process run only.
    damaged: std::collections::BTreeMap<(u32, u64), (String, Duration)>,
    /// How often each compacted file was repaired or read back clean in this run (Q-11994).
    repairs: std::collections::BTreeMap<(u32, u64), u64>,
    /// How many marks were ever made, a mark on a file already marked not counted (Q-13112).
    marks_made: u64,
    /// Compacted files a read refused as a newer or unknown-critical format: never damage, never quarantined, but
    /// they hold release and retirement as a damaged file does (Q-7060).
    unsupported: std::collections::BTreeSet<(u32, u64)>,
    /// Files recorded lost, and marked files a publish retired: none is marked again (corruption-ack design 5, Q-13113).
    gone: std::collections::BTreeSet<(u32, u64)>,
    /// Files a publish of this run retired: a reader on an older cut may still open one, and never marks it (Q-13113).
    retired: std::collections::BTreeSet<(u32, u64)>,
    /// Segments whose found spans were withdrawn, in order (Q-10420).
    withdrawn: Vec<u64>,
    /// Segments the lookups are to scan again, in order: those withdrawn, and those a lost region of which another read
    /// found whole (Q-13773).
    scan_again: Vec<u64>,
    held: held::Held,
    standing: standing::Standing,
    /// The files in the log directory that are no part of the log, as the latest look found them (Q-13694).
    strays: super::manifest::listing::Strays,
    /// Rung at each new mark, while a backup is attached: its thread repairs the file.
    bell: Option<Arc<Bell>>,
    /// Times the marks; without one they are of time zero.
    clock: Option<Arc<dyn Clock>>,
    holes: holes::Holes,
    recorded: recorded::Recorded,
}

impl State {
    /// `None` where the file has a mark or takes none.
    fn mark(
        &mut self,
        file: (u32, u64),
        error: String,
        since: Option<Duration>,
    ) -> Option<Option<Arc<Bell>>> {
        let kept = self.gone.contains(&file) || self.retired.contains(&file);
        if kept || self.damaged.contains_key(&file) {
            return None;
        }
        self.marks_made += 1;
        let now = || Duration::from_nanos(self.clock.as_ref().map_or(0, |c| c.monotonic().0));
        let since = since.unwrap_or_else(now);
        self.damaged.insert(file, (error, since));
        self.standing.changed();
        Some(self.bell.clone())
    }

    fn repaired(&mut self, file: (u32, u64)) {
        if self.damaged.remove(&file).is_some() {
            self.standing.changed();
        }
        *self.repairs.entry(file).or_default() += 1;
    }
}

/// A lost range for the writer's decisions, and whether its find grew the regions found (Q-943): a find of damage
/// already found grows nothing, whatever its range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fresh {
    pub(crate) first: LogPos,
    pub(crate) last: LogPos,
    pub(crate) grew: bool,
}

/// The greatest `t` of each series of a file.
pub(crate) type Newest = std::collections::BTreeMap<u32, i64>;

/// A file on its way back into the listing.
#[derive(Debug)]
struct Claim {
    newest: Arc<Newest>,
    /// Its record is written or has failed.
    settled: bool,
}

/// The losses the scanning readers of a process found, latched for the life of the process: the reports, the
/// ranges for the writer's decisions and for the reader that answers queries, and the regions (Q-926).
#[derive(Debug, Default)]
pub(crate) struct Latch(Mutex<State>);

impl Latch {
    /// A latch that times its marks on `clock`.
    pub(crate) fn timed(clock: Arc<dyn Clock>) -> Self {
        Self(Mutex::new(State {
            clock: Some(clock),
            ..State::default()
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Forgets everything found: the store was replaced by a restored one. Only for the latch of a reader process, whose
    /// finders and closed-range counts start again with it.
    pub(crate) fn clear(&self) {
        let mut s = self.lock();
        *s = State {
            bell: s.bell.take(),
            clock: s.clock.take(),
            ..State::default()
        };
    }

    /// Notes losses found by a read, by any reader of the process, the kept log included (Q-928).
    pub(crate) fn note(&self, found: &[Find]) {
        let mut s = self.lock();
        for f in found {
            let l = &f.report;
            let grew = !s.regions.covers(f.file_id, f.span.0, f.span.1);
            s.regions.insert(f.file_id, f.span.0, f.span.1);
            if let (Some(a), Some(b)) = (l.first, l.last) {
                s.fresh.push(Fresh {
                    first: log_pos(a),
                    last: log_pos(b),
                    grew,
                });
            }
            // A region met again holds no fact a reader still took: its closed range was handed on when first met.
            if grew && f.closed.0 <= f.closed.1 {
                s.closed.push(f.closed);
            }
            s.lose_held(f.closed.0, f.closed.1);
            // A region at the tail is met again with a later last position.
            if grew || !s.found.iter().any(|f| f.kind == l.kind && covers(f, l)) {
                s.standing.changed();
            }
            hold(&mut s.found, l);
        }
    }

    /// Ends losses that a part of a read left open where the next part of it found their end; one that has grown since
    /// keeps its own (Q-12742).
    pub(crate) fn narrow(&self, ended: &[Ended]) {
        let mut s = self.lock();
        for e in ended {
            let own = |l: &&mut LossReport| l.first == Some(e.first) && l.last == Some(e.was);
            if let Some(l) = s.found.iter_mut().find(own) {
                l.last = Some(e.last);
            }
        }
    }

    /// Fills the commit times before and after a held loss that a reader learnt after noting it: the batch after a
    /// region is read after the region is found.
    pub(crate) fn complete(&self, reports: &[LossReport]) {
        let mut s = self.lock();
        for r in reports {
            for f in s.found.iter_mut().filter(|f| f.kind == r.kind) {
                if f.first == r.first && f.commit_time_before.is_none() {
                    f.commit_time_before = r.commit_time_before;
                }
                if f.last == r.last && f.commit_time_after.is_none() {
                    f.commit_time_after = r.commit_time_after;
                }
            }
        }
    }

    /// Marks the end of the start's read; the ranges the start found are not for the decisions, which it built
    /// without them.
    pub(crate) fn started(&self) {
        self.lock().fresh.clear();
    }

    /// The lost ranges found since the last call.
    pub(crate) fn take_fresh(&self) -> Vec<Fresh> {
        std::mem::take(&mut self.lock().fresh)
    }

    /// Tells the writer's decisions, before the record that lists a file again, that the file may hold a fact of each
    /// series of `newest` up to its `t` (Q-13257).
    pub(crate) fn claim(&self, newest: Arc<Newest>) {
        self.lock().claims.push(Claim {
            newest,
            settled: false,
        });
    }

    /// The record of every file claimed is written or has failed.
    pub(crate) fn claims_settled(&self) {
        for c in &mut self.lock().claims {
            c.settled = true;
        }
    }

    /// The claims a decision takes in: each at every decision until its record is settled and once after, since a
    /// decision before the record may have looked a key up without the file.
    pub(crate) fn take_claims(&self) -> Vec<Arc<Newest>> {
        let mut s = self.lock();
        let out = s.claims.iter().map(|c| c.newest.clone()).collect();
        s.claims.retain(|c| !c.settled);
        out
    }

    /// The closed ranges taken after the first `*seen`, which then counts them all.
    pub(crate) fn closed_since(&self, seen: &mut usize) -> Vec<(LogPos, LogPos)> {
        let s = self.lock();
        let new = s.closed.get(*seen..).unwrap_or_default().to_vec();
        *seen = s.closed.len();
        new
    }

    /// How many closed ranges were taken.
    pub(crate) fn closed_count(&self) -> usize {
        self.lock().closed.len()
    }

    /// How many losses are held, and how many closed ranges and withdrawals were ever taken: equal marks, equal state.
    pub(crate) fn marks(&self) -> (usize, usize, usize) {
        let s = self.lock();
        (s.found.len(), s.closed.len(), s.withdrawn.len())
    }

    /// Whether the regions found hold the whole span `start..end` of segment `file_id` (Q-922).
    pub(crate) fn covers(&self, file_id: u64, start: u64, end: u64) -> bool {
        self.lock().regions.covers(file_id, start, end)
    }

    /// Whether the damaged span `start..end` of segment `file_id`, or a span from `start` to the segment's end when
    /// `end` is [`TAIL`], is lost: one rule for every lookup of the process (Q-7790). `mark`: what
    /// [`Latch::followed_by`] gave as the lookup began.
    pub(crate) fn judge(
        &self,
        mark: usize,
        recorded: impl Fn(u64, u64, u64) -> bool,
        file_id: u64,
        start: u64,
        end: u64,
    ) -> bool {
        if end == TAIL {
            // Q-7526: no batch lies above it, so the process's next read checks its last batch again and grows the
            // found loss; damage below a valid batch is never read again and stays NotAvailable (Q-1101).
            return self.lock().regions.holds_start(file_id, start);
        }
        if recorded(file_id, start, end) {
            self.passed_over(mark, file_id, start, end);
            return true;
        }
        let found = self.covers(file_id, start, end);
        if found {
            self.passed_over(mark, file_id, start, end);
        }
        found
    }

    /// The segments a read found a region in.
    pub(crate) fn found_segments(&self) -> Vec<u64> {
        self.lock().regions.segments().collect()
    }

    /// The spans of the regions found in segment `file_id`.
    pub(crate) fn found_spans(&self, file_id: u64) -> Vec<(u64, u64)> {
        let s = self.lock();
        let of = s.regions.spans().filter(|r| r.0 == file_id);
        of.map(|(_, a, z)| (a, z)).collect()
    }

    /// Forgets the regions and losses found in segment `file_id`, for this latch and, through [`Finder::follow`],
    /// every finder: a device read found the segment whole (repair design A1.3 row 1, Q-10420). The closed ranges
    /// already handed on stay taken.
    pub(crate) fn withdraw(&self, file_id: u64) {
        let mut s = self.lock();
        let s = &mut *s;
        s.regions.withdraw(file_id);
        s.found.retain(|f| {
            let kept = f.file_id != Some(file_id);
            if !kept {
                s.standing.withdrawn(f);
                s.held.read_whole(s.standing.recorded(), f);
            }
            kept
        });
        s.withdrawn.push(file_id);
        s.scan_again.push(file_id);
        s.standing.changed();
    }

    /// The segments withdrawn after the first `*seen`, which then counts them all.
    pub(crate) fn withdrawn_since(&self, seen: &mut usize) -> Vec<u64> {
        let s = self.lock();
        let new = s.withdrawn.get(*seen..).unwrap_or_default().to_vec();
        *seen = s.withdrawn.len();
        new
    }

    /// Has the lookups of `reader` scan the segments whose regions read whole since they last did; gives how many
    /// such segments there have been, for [`Latch::judge`].
    pub(crate) fn followed_by(&self, reader: &mut LogReader) -> usize {
        let s = self.lock();
        reader.scan_again(&s.scan_again);
        s.scan_again.len()
    }

    /// Every loss found.
    pub(crate) fn found(&self) -> Vec<LossReport> {
        self.lock().found.clone()
    }

    /// Every loss found that the lost ranges `recorded` do not settle ([`Regions::unrecorded_finds`]).
    pub(crate) fn found_unrecorded(&self, recorded: &[LostRange]) -> Vec<LossReport> {
        let s = self.lock();
        s.regions.unrecorded_finds(&s.found, recorded)
    }

    /// Marks compacted file `file` damaged for the rest of the process run; the first failure is kept. Returns whether
    /// the mark is new.
    pub(crate) fn mark_damaged(&self, file: (u32, u64), error: String) -> bool {
        let made = self.lock().mark(file, error, None);
        rung(made)
    }

    /// [`Latch::mark_damaged`] for a file a finding of an earlier run names: its damage is as old as the run.
    pub(crate) fn mark_known(&self, file: (u32, u64), error: String) -> bool {
        let made = self.lock().mark(file, error, Some(Duration::ZERO));
        rung(made)
    }

    /// [`Latch::mark_damaged`] by a read that took [`Latch::repairs`] as `count` before it opened the file; nothing
    /// once the file was repaired since (Q-11994).
    pub(crate) fn mark_damaged_at(&self, file: (u32, u64), count: u64, error: String) -> bool {
        let mut s = self.lock();
        if s.repairs.get(&file).copied().unwrap_or(0) != count {
            return false;
        }
        let made = s.mark(file, error, None);
        drop(s);
        rung(made)
    }

    /// How many marks were ever made: unlike [`Latch::marks`], it only rises (Q-13112).
    pub(crate) fn marks_made(&self) -> u64 {
        self.lock().marks_made
    }

    /// How often compacted file `file` was repaired in this run: taken before the file is opened.
    pub(crate) fn repairs(&self, file: (u32, u64)) -> u64 {
        self.lock().repairs.get(&file).copied().unwrap_or(0)
    }

    /// Since when compacted file `file_id` is marked damaged, if it is.
    pub(crate) fn damaged_since(&self, file_id: u64) -> Option<Duration> {
        let s = self.lock();
        let mut marks = s.damaged.iter();
        marks.find_map(|((_, id), (_, since))| (*id == file_id).then_some(*since))
    }

    /// Rings `bell` at each new mark from now on, or nothing.
    pub(crate) fn ring_at_marks(&self, bell: Option<Arc<Bell>>) {
        self.lock().bell = bell;
    }

    /// Drops the mark of a file recorded lost and keeps any later one from being made (design 5).
    pub(crate) fn mark_lost(&self, file: (u32, u64)) {
        let mut s = self.lock();
        s.damaged.remove(&file);
        s.gone.insert(file);
        s.standing.changed();
    }

    /// Drops the mark of a file a publish retired and keeps any later one from being made (Q-13113). A file that had a
    /// mark still serves no read; one that had none serves a reader on an older cut.
    pub(crate) fn mark_retired(&self, file: (u32, u64)) {
        let mut s = self.lock();
        if s.damaged.remove(&file).is_some() {
            s.gone.insert(file);
        }
        s.retired.insert(file);
    }

    /// Takes back [`Latch::mark_lost`]: the copy of `file` is swapped in and it is listed again (Q-12876), so it serves
    /// reads and a later failure marks it.
    pub(crate) fn mark_back(&self, file: (u32, u64)) {
        let mut s = self.lock();
        s.repaired(file);
        s.gone.remove(&file);
        s.standing.changed();
    }

    /// Drops the mark of compacted file `file`: its device read-back matched (corruption-ack design 2, W7).
    pub(crate) fn unmark_damaged(&self, file: (u32, u64)) {
        self.lock().repaired(file);
    }

    /// The failure that marked compacted file `file` damaged, if it is marked.
    pub(crate) fn damage(&self, file: (u32, u64)) -> Option<String> {
        self.lock().damaged.get(&file).map(|(e, _)| e.clone())
    }

    /// The health reasons of the files marked damaged.
    pub(crate) fn damage_reasons(&self) -> Vec<crate::health::Reason> {
        self.damaged()
            .into_iter()
            .map(
                |((generation, file_id), error)| crate::health::Reason::CompactedFileDamaged {
                    generation,
                    file_id,
                    error,
                },
            )
            .collect()
    }

    /// Replaces the strays by those a look at the whole log directory found.
    pub(crate) fn set_strays(&self, strays: super::manifest::listing::Strays) {
        self.lock().strays = strays;
    }

    /// One reason a stray file, in name order.
    pub(crate) fn stray_reasons(&self) -> Vec<crate::health::Reason> {
        let state = self.lock();
        let named = state.strays.named.iter().map(|&(generation, file_id)| {
            let n = kvik_log::name::SegmentName {
                generation,
                file_id,
                sealed: true,
            };
            n.to_string()
        });
        let mut names: Vec<_> = named.chain(state.strays.aside.iter().cloned()).collect();
        names.sort_unstable();
        let file = |n| format!("{}/{n}", kvik_log::store::LOG_DIR);
        names
            .into_iter()
            .map(|n| crate::health::Reason::StrayFile { file: file(n) })
            .collect()
    }

    /// Notes that a read refused compacted file `file` as a version refusal, for the rest of the process run.
    pub(crate) fn mark_unsupported(&self, file: (u32, u64)) {
        let mut s = self.lock();
        if s.unsupported.insert(file) {
            s.standing.changed();
        }
    }

    /// Every compacted file a read refused as a version refusal.
    pub(crate) fn unsupported(&self) -> Vec<(u32, u64)> {
        self.lock().unsupported.iter().copied().collect()
    }

    /// Every compacted file marked damaged, with its first failure.
    pub(crate) fn damaged(&self) -> Vec<((u32, u64), String)> {
        self.lock()
            .damaged
            .iter()
            .map(|(k, (e, _))| (*k, e.clone()))
            .collect()
    }
}

/// Rings the bell of a mark that [`State::mark`] made, with the latch unlocked, and gives whether it made one.
fn rung(made: Option<Option<Arc<Bell>>>) -> bool {
    if let Some(Some(b)) = &made {
        b.ring();
    }
    made.is_some()
}

/// Adds lost-data report `l` to `found`, ordered by first position: a report it overlaps is the same loss and grows
/// to hold it, and reports it bridges become one under the identity of the lowest (Q-940).
fn hold(found: &mut Vec<LossReport>, l: &LossReport) {
    let lo = found.partition_point(|f| f.last < l.first);
    let hi = found.partition_point(|f| f.first <= l.last);
    if lo >= hi {
        found.insert(lo, l.clone());
        return;
    }
    let mut merged = found[lo].clone();
    for f in found.drain(lo + 1..hi).collect::<Vec<_>>() {
        widen(&mut merged, &f);
    }
    widen(&mut merged, l);
    found[lo] = merged;
}

/// Whether two reports stand for one loss: of one kind, with the same identity or, for lost data, overlapping ranges
/// (a record that extends a range is the same loss, spec §3 Order of a start step 4). A recovery entry's
/// `possible_loss` and the lost range of its gap share an identity and are two losses.
fn same_loss(a: &LossReport, b: &LossReport) -> bool {
    if a.kind != b.kind {
        return false;
    }
    if a.identity == b.identity {
        return true;
    }
    match (a.kind, a.first, a.last, b.first, b.last) {
        (LossKind::DataLost, Some(a0), Some(a1), Some(b0), Some(b1)) => a0 <= b1 && b0 <= a1,
        _ => false,
    }
}

fn covers(a: &LossReport, b: &LossReport) -> bool {
    a.first <= b.first && b.last <= a.last
}

/// Grows lost range `into` to hold `by`, a report of the same loss, keeping its identity (spec §3 Order of a start
/// step 4). The grown loss is recorded only if a recorded report covers it (Q-200). Returns whether it grew.
pub(crate) fn widen(into: &mut LossReport, by: &LossReport) -> bool {
    if into.kind != LossKind::DataLost || covers(into, by) {
        return false;
    }
    into.recorded = by.recorded && covers(by, into);
    if by.first < into.first {
        into.first = by.first;
        into.commit_time_before = by.commit_time_before;
    }
    if by.last > into.last {
        into.last = by.last;
        into.commit_time_after = by.commit_time_after;
    }
    into.bytes = into.bytes.max(by.bytes);
    true
}

/// Whether ranges acknowledged under `ids`, the identities of one loss, cover every position of `first..=last`
/// (Q-1108); positions follow one another within a generation.
pub(crate) fn acknowledged(
    ids: impl Iterator<Item = Position>,
    (first, last): (Position, Position),
    range: impl Fn(Position) -> Option<(Position, Position)>,
) -> bool {
    let mut ranges: Vec<_> = ids.filter_map(range).collect();
    ranges.sort();
    let mut need = first;
    for (a, b) in ranges {
        if a > need {
            return false;
        }
        if b >= last {
            return true;
        }
        if b >= need {
            let Some(s) = b.sequence.checked_add(1) else {
                return false;
            };
            need = Position::new(b.generation, s);
        }
    }
    false
}

/// Notes in `into` that `by` is folded into it: `by`'s identity when it has a record, whatever `by.recorded` now
/// says, and those `by` absorbed (Q-1108).
fn absorb(into: &mut LossReport, by: &LossReport, has_record: bool) {
    let own = has_record && by.identity != into.identity;
    into.absorbed.extend(own.then_some(by.identity));
    into.absorbed.extend(by.absorbed.iter().copied());
    into.absorbed.retain(|i| *i != into.identity);
    into.absorbed.sort();
    into.absorbed.dedup();
}

/// Recorded lost data of identities whose ranges overlap, as one loss under the lowest identity (Q-1102); the rest
/// unchanged, in no particular order.
pub(crate) fn fold_recorded(reports: Vec<LossReport>) -> Vec<LossReport> {
    let (mut data, mut out): (Vec<_>, Vec<_>) = reports
        .into_iter()
        .partition(|l| l.kind == LossKind::DataLost && l.recorded);
    data.sort_by_key(|l| l.first);
    let mut folded: Vec<LossReport> = Vec::with_capacity(data.len());
    for l in data {
        match folded.last_mut() {
            Some(f) if l.first <= f.last => {
                let by = if l.identity < f.identity {
                    std::mem::replace(f, l)
                } else {
                    l
                };
                if by.first < f.first {
                    f.first = by.first;
                    f.commit_time_before = by.commit_time_before;
                }
                if by.last > f.last {
                    f.last = by.last;
                    f.commit_time_after = by.commit_time_after;
                }
                f.bytes = f.bytes.max(by.bytes);
                absorb(f, &by, true);
            }
            _ => folded.push(l),
        }
    }
    out.extend(folded);
    out
}

/// Identities of the lost-range records `recorded`, ascending, for [`merge`].
pub(crate) fn identities(recorded: &[LostRange]) -> Vec<Position> {
    let mut out: Vec<_> = recorded
        .iter()
        .map(|l| Position::new(l.identity.0, l.identity.1))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Adds to `into` each report of `extra` that stands for no loss already there, grows the loss it stands for
/// otherwise, then orders them by identity. A report that stands for several makes them one under the lowest
/// identity (Q-940, Q-1102); `records`, ascending, are the identities that have a record.
pub(crate) fn merge(
    into: &mut Vec<LossReport>,
    extra: impl IntoIterator<Item = LossReport>,
    records: &[Position],
) {
    for l in extra {
        let (mut same, rest): (Vec<_>, Vec<_>) = into.drain(..).partition(|x| same_loss(x, &l));
        *into = rest;
        same.sort_by_key(|x| x.identity);
        let mut it = same.into_iter();
        let Some(mut kept) = it.next() else {
            into.push(l);
            continue;
        };
        for by in it.chain(std::iter::once(l)) {
            widen(&mut kept, &by);
            absorb(&mut kept, &by, records.binary_search(&by.identity).is_ok());
        }
        into.push(kept);
    }
    into.sort_by_key(|l| (l.identity, l.kind == LossKind::PossibleLoss));
}

#[cfg(test)]
mod end_tests;
#[cfg(test)]
mod generation_tests;
#[cfg(test)]
mod tests;
