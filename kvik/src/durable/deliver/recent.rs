//! What the deliverer holds of the facts (roadmap 11.0): per series a recent window, every fact taken with `t` at or
//! above its floor, and for anything older the local log through [`crate::durable::keys`]. The floor follows the
//! earlier of the series' latest `t` and `now`, less the window's span (spec §5.1), so the facts a live-state fact
//! may come from as `now` advances stay in memory; at most [`WINDOW_FACTS`] facts below that point are kept.
//!
//! A key's earlier facts (whether a fact was outranked when committed, `spec.md` §4), a series' current facts before
//! its window (live state, held-for history) and the records a consumer behind needs are read from the log, counted
//! in `DeliveryStats::slow_path`. Damage there reads as no fact (Q-750).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use kvik_log::content::Item;
use kvik_log::reader::{FoundFact, GoneRun, LogReader, ReadEvent, ReaderError};
use kvik_log::writer::Position as LogPos;

use super::holes::{hole_ends, lost_from};
use super::{Ctx, Deliverer, FactRec, next};
use crate::durable::history::{Key, WINDOW_FACTS};
use crate::durable::index::Stored;
use crate::durable::keys::{Found, OnLog};
use crate::durable::loss::{Latch, beyond};
use crate::durable::pass_missing::{file_of, pass_missing};
use crate::durable::read::chunks::Chunks;

/// Items a read of the log for a consumer behind takes at a time.
const PART: usize = 1 << 16;

/// How much further back each read of a series' facts before its window reaches than the one before.
const WIDEN: i64 = 16;

#[derive(Debug)]
struct Win {
    latest: i64,
    floor: i64,
    span: i64,
    /// In `(t, position)` order.
    facts: VecDeque<Arc<FactRec>>,
}

fn tp(f: &FactRec) -> (i64, LogPos) {
    (f.stored.row.t, f.stored.position)
}

/// Bytes a fact takes in a window: its slot, its shared record and a text value's bytes.
fn fact_bytes(f: &FactRec) -> usize {
    let heap = match &f.stored.row.value {
        kvik_log::facts::Value::Text(t) => t.capacity(),
        _ => 0,
    };
    std::mem::size_of::<Arc<FactRec>>()
        + std::mem::size_of::<FactRec>()
        + 2 * std::mem::size_of::<usize>()
        + heap
}

/// See the module documentation. Memory is bounded per series by the window's span and `cap` facts whatever `now`
/// is, and over all series by `budget` bytes, above which each series' oldest key leaves in turn (Q-751).
#[derive(Debug)]
pub(super) struct Recent {
    cap: usize,
    budget: usize,
    bytes: usize,
    series: HashMap<u32, Win>,
    order: Vec<u32>,
    cursor: usize,
}

impl Default for Recent {
    fn default() -> Self {
        Recent::with_limits(WINDOW_FACTS, usize::MAX)
    }
}

impl Recent {
    /// Windows of at most `cap` facts a series and `budget` bytes in all.
    pub(super) fn with_limits(cap: usize, budget: usize) -> Self {
        Recent {
            cap,
            budget,
            bytes: 0,
            series: HashMap::new(),
            order: Vec::new(),
            cursor: 0,
        }
    }

    /// Takes in a fact taken from the log at `now`, of a series whose window span `span` gives, asked once per
    /// series.
    pub(super) fn note(&mut self, rec: &Arc<FactRec>, span: impl FnOnce() -> i64, now: i64) {
        let t = rec.stored.row.t;
        let id = rec.stored.row.series_id;
        let w = match self.series.entry(id) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                self.order.push(id);
                e.insert(Win {
                    latest: t,
                    floor: i64::MIN,
                    span: span(),
                    facts: VecDeque::new(),
                })
            }
        };
        if t < w.floor {
            return;
        }
        // In-order data goes at the end; only a late fact searches.
        let at = if w.facts.back().is_none_or(|f| tp(f) <= tp(rec)) {
            w.facts.len()
        } else {
            w.facts.partition_point(|f| tp(f) <= tp(rec))
        };
        if w.facts.len() >= self.cap && w.facts.len() == w.facts.capacity() {
            w.facts.reserve_exact(1);
        }
        w.facts.insert(at, rec.clone());
        self.bytes += fact_bytes(rec);
        w.latest = w.latest.max(t);
        let edge = w.latest.min(now);
        w.floor = w.floor.max(edge.saturating_sub(w.span));
        let mut freed = 0;
        while w.facts.front().is_some_and(|f| f.stored.row.t < w.floor) {
            freed += w.facts.pop_front().map_or(0, |f| fact_bytes(&f));
        }
        // The cap holds whatever `now` is: a fact at or ahead of it that leaves is read from the log when needed.
        while w.facts.len() > self.cap {
            let t0 = w.facts[0].stored.row.t;
            while w.facts.front().is_some_and(|f| f.stored.row.t == t0) {
                freed += w.facts.pop_front().map_or(0, |f| fact_bytes(&f));
            }
            w.floor = t0.saturating_add(1);
        }
        self.bytes -= freed;
        self.keep_budget();
    }

    /// Takes in a series as a seeded start finds it below the seed: its latest `t`, with a floor above it, so that
    /// every fact at or below it is read from the log (`spec.md` §3 Order of a start).
    pub(super) fn seed(&mut self, series: u32, latest: i64, span: i64) {
        if !self.series.contains_key(&series) {
            self.order.push(series);
        }
        let old = self.series.insert(
            series,
            Win {
                latest,
                floor: latest.saturating_add(1),
                span,
                facts: VecDeque::new(),
            },
        );
        self.bytes -= old.map_or(0, |w| w.facts.iter().map(|f| fact_bytes(f)).sum());
    }

    /// Takes in a series' facts held only by the compacted copy, through `t`: every fact at or below `t` is read
    /// from the log and the compacted copy (Q-11702).
    pub(super) fn claim_through(&mut self, series: u32, t: i64, span: i64) {
        let w = match self.series.entry(series) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                self.order.push(series);
                e.insert(Win {
                    latest: t,
                    floor: i64::MIN,
                    span,
                    facts: VecDeque::new(),
                })
            }
        };
        w.latest = w.latest.max(t);
        w.floor = w.floor.max(t.saturating_add(1));
        let mut freed = 0;
        while w.facts.front().is_some_and(|f| f.stored.row.t <= t) {
            freed += w.facts.pop_front().map_or(0, |f| fact_bytes(&f));
        }
        self.bytes -= freed;
    }

    #[cfg(test)]
    pub(super) fn budget(&self) -> usize {
        self.budget
    }

    /// Sets the byte budget over all series and keeps to it.
    pub(super) fn set_budget(&mut self, budget: usize) {
        self.budget = budget;
        self.keep_budget();
    }

    /// Takes each series' oldest key in turn until the bytes held are within the budget.
    fn keep_budget(&mut self) {
        let mut idle = 0;
        while self.bytes > self.budget && idle < self.order.len() {
            self.cursor = (self.cursor + 1) % self.order.len();
            let Some(w) = self.series.get_mut(&self.order[self.cursor]) else {
                idle += 1;
                continue;
            };
            let Some(t0) = w.facts.front().map(|f| f.stored.row.t) else {
                idle += 1;
                continue;
            };
            idle = 0;
            while w.facts.front().is_some_and(|f| f.stored.row.t == t0) {
                self.bytes -= w.facts.pop_front().map_or(0, |f| fact_bytes(&f));
            }
            w.floor = w.floor.max(t0.saturating_add(1));
            if w.facts.capacity() > 2 * w.facts.len() + 16 {
                w.facts.shrink_to(w.facts.len() + w.facts.len() / 2);
            }
        }
    }

    /// Forgets the facts above `above`.
    pub(super) fn void(&mut self, above: LogPos) {
        let mut freed = 0;
        for w in self.series.values_mut() {
            w.facts.retain(|f| {
                let keep = f.stored.position <= above;
                if !keep {
                    freed += fact_bytes(f);
                }
                keep
            });
        }
        self.bytes -= freed;
    }

    /// The facts of a key in position order, or `None` when the key is below the window.
    pub(super) fn key(&self, (series, t): Key) -> Option<Vec<&Stored>> {
        let Some(w) = self.series.get(&series) else {
            return Some(Vec::new());
        };
        if t < w.floor {
            return None;
        }
        let a = w.facts.partition_point(|f| f.stored.row.t < t);
        let z = w.facts.partition_point(|f| f.stored.row.t <= t);
        Some(w.facts.range(a..z).map(|f| &f.stored).collect())
    }

    /// Every fact of the series with `t` at or above the floor is held; `i64::MIN` for a series with none.
    pub(super) fn floor(&self, series: u32) -> i64 {
        self.series.get(&series).map_or(i64::MIN, |w| w.floor)
    }

    /// The latest `t` of a series' facts taken, whatever became of them since.
    pub(super) fn latest(&self, series: u32) -> Option<i64> {
        self.series.get(&series).map(|w| w.latest)
    }

    /// The window's facts of a series with `t ≤ to`, newest first.
    fn newest_first(&self, series: u32, to: i64) -> impl Iterator<Item = &Stored> {
        let w = self.series.get(&series);
        let z = w.map_or(0, |w| w.facts.partition_point(|f| f.stored.row.t <= to));
        w.into_iter()
            .flat_map(move |w| w.facts.range(..z).rev().map(|f| &f.stored))
    }

    /// Facts held, over all series.
    #[cfg(test)]
    pub(super) fn held(&self) -> usize {
        self.series.values().map(|w| w.facts.len()).sum()
    }

    /// Bytes held, over all series.
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    /// Slots allocated, over all series.
    #[cfg(test)]
    pub(super) fn capacity(&self) -> usize {
        self.series.values().map(|w| w.facts.capacity()).sum()
    }
}

/// The rank of a fact (`spec.md` §2.2): its position, or `(changed_at, position)` in a versioned series.
fn rank(versioned: bool, s: &Stored) -> (Option<u64>, LogPos) {
    (if versioned { s.row.changed_at } else { None }, s.position)
}

/// Visits the current facts among `facts` (newest first, those of one `t` together), newest first, while `visit`
/// returns `true`; returns whether it was never stopped.
fn current_newest_first<'a>(
    versioned: bool,
    facts: impl Iterator<Item = &'a Stored>,
    visit: &mut dyn FnMut(&Stored) -> bool,
) -> bool {
    let mut best: Option<&Stored> = None;
    for f in facts {
        match best {
            Some(b) if b.row.t == f.row.t => {
                if rank(versioned, f) > rank(versioned, b) {
                    best = Some(f);
                }
            }
            Some(b) => {
                if !visit(b) {
                    return false;
                }
                best = Some(f);
            }
            None => best = Some(f),
        }
    }
    best.is_none_or(visit)
}

fn stored(f: FoundFact) -> Stored {
    Stored {
        position: f.position,
        received_at: f.received_at,
        row: f.row,
    }
}

impl Deliverer {
    pub(super) fn local(&self) -> Option<std::cell::RefMut<'_, kvik_log::reader::LogReader>> {
        std::cell::RefMut::filter_map(self.reader.borrow_mut(), Option::as_mut).ok()
    }

    /// Every local fact of each key, read from the log and the compacted files.
    pub(crate) fn read_keys(&self, keys: &[Key]) -> Found {
        self.slow.set(self.slow.get() + 1);
        self.keys_found(keys)
    }

    /// [`Deliverer::read_keys`] without counting a slow read.
    pub(super) fn keys_found(&self, keys: &[Key]) -> Found {
        let chunks = self.chunks.borrow();
        match self.local() {
            Some(mut r) => crate::durable::keys::chunks::layered_at(
                &mut OnLog {
                    reader: &mut r,
                    lost: &self.damaged,
                    latch: &self.latch,
                },
                &chunks,
                keys,
            ),
            None => crate::durable::keys::chunks::merge(
                Found {
                    unreadable: keys.iter().copied().collect(),
                    ..Found::default()
                },
                chunks.found(keys),
            ),
        }
    }

    /// Visits the current facts of a series with `t ≤ to`, newest first, while `visit` returns `true`: the window's,
    /// then the log's before it, read a span at a time.
    pub(super) fn back(&self, series: u32, to: i64, visit: &mut dyn FnMut(&Stored) -> bool) {
        let versioned = self
            .view
            .registry
            .get(series)
            .is_some_and(|s| s.def.versioning != kvik_log::entries::Versioning::None);
        if !current_newest_first(versioned, self.recent.newest_first(series, to), visit) {
            return;
        }
        let floor = self.recent.floor(series);
        if floor == i64::MIN {
            return;
        }
        let span = crate::durable::history::span_of(&self.view.registry, series);
        let mut hi = to.min(floor - 1);
        let mut width = span;
        loop {
            let lo = hi.saturating_sub(width);
            self.slow.set(self.slow.get() + 1);
            let read = self.local().map(|mut r| {
                crate::durable::keys::chunks::layered_between(
                    &mut OnLog {
                        reader: &mut r,
                        lost: &self.damaged,
                        latch: &self.latch,
                    },
                    &self.chunks.borrow(),
                    series,
                    (lo, hi),
                )
            });
            let Some((found, true)) = read else {
                self.incomplete.set(true);
                return;
            };
            // Only what has been taken: a batch read and not yet taken is not yet in force.
            let head = self.head;
            let mut facts: Vec<Stored> = found
                .into_iter()
                .filter(|f| f.position <= head)
                .map(stored)
                .collect();
            facts.sort_by_key(|f| std::cmp::Reverse((f.row.t, f.position)));
            if !current_newest_first(versioned, facts.iter(), visit) || lo == i64::MIN {
                return;
            }
            hi = lo - 1;
            width = width.saturating_mul(WIDEN);
        }
    }

    /// Whether a fact of a versioned series at `p` with `changed_at` `c` was outranked when committed: an earlier fact
    /// of its key has a higher `changed_at` (`spec.md` §4); and whether that rests on fewer than all its key's earlier
    /// facts. `read` holds the keys read from the log in this pass, each with whether it could not all be read.
    pub(super) fn outranked(
        &self,
        key: Key,
        p: LogPos,
        c: u64,
        read: &HashMap<Key, (Vec<FoundFact>, bool)>,
    ) -> (bool, bool) {
        let higher = |q: LogPos, d: Option<u64>| q < p && d.is_some_and(|d| d > c);
        match self.recent.key(key) {
            Some(facts) => (
                facts.iter().any(|f| higher(f.position, f.row.changed_at)),
                false,
            ),
            None => match read.get(&key) {
                Some((facts, unreadable)) => {
                    let outranked = facts.iter().any(|f| higher(f.position, f.row.changed_at));
                    (outranked, *unreadable && !outranked)
                }
                None => (false, true),
            },
        }
    }

    /// The facts with positions from `at` up to `to` (not included), read from the log, each with whether it was
    /// outranked when committed and whether that rests on fewer than all its key's earlier facts, and their batches; an
    /// error when the log could not be read to `to` or no longer holds `at`. The read starts in the segment that holds
    /// `at`, or at the log's start when none kept does (Q-13339), and ends at a hole on the way.
    pub(super) fn facts_between(
        &self,
        at: LogPos,
        to: LogPos,
        ctx: &Ctx<'_>,
    ) -> Result<Span<ReadFact>, Unread> {
        self.slow.set(self.slow.get() + 1);
        read_facts(
            (ctx.dir, ctx.env, &self.store_id),
            (at, to),
            (&self.latch, self.ranges_seen()),
            &mut |file_id, start, end| self.note_unread(file_id, start, end),
            &mut |keys| self.read_keys(keys),
        )
    }

    /// Counts an invalid region a read met that the open did not pass over: the consumer misses what it held (Q-750).
    /// Health counts it while no scanning reader of the process has reported it (Q-929).
    pub(crate) fn note_unread(&self, file_id: u64, start: u64, end: u64) {
        if !self.damaged.covers(file_id, start, end) {
            let mut unread = self.unread.borrow_mut();
            if !unread.covers(file_id, start, end) {
                unread.insert(file_id, start, end);
                self.regions_unread.set(self.regions_unread.get() + 1);
            }
        }
    }
}

/// The facts of `span`, its end not included, as [`Deliverer::facts_between`] gives them: each invalid region met
/// goes to `region`, and `lookup` finds every fact of the keys of versioned facts. A loss recorded after the first `seen`
/// ranges of this run is waited for as a hole is: no reset point stands for it yet.
pub(super) fn read_facts(
    (dir, env, store_id): (&std::path::Path, &crate::env::Env, &[u8; 16]),
    (at, to): (LogPos, LogPos),
    (latch, seen): (&Latch, usize),
    region: &mut dyn FnMut(u64, u64, u64),
    lookup: &mut dyn FnMut(&[Key]) -> Found,
) -> Result<Span<ReadFact>, Unread> {
    let mut reader =
        crate::durable::start::log_reader(dir, env).map_err(|e| Unread::Failed(file_of(&e)))?;
    let chunks =
        Chunks::try_read(&*env.fs, dir, store_id, u64::MAX).map_err(|_| Unread::Failed(None))?;
    // A search that fails leaves the read of the whole log.
    let placed = reader.start_from(super::before(at)).unwrap_or(false);
    let read = read_positions(&mut reader, (at, to), placed, (&chunks, latch), region);
    let _ = reader.close();
    let (mut read, past) = read?;
    let lost = if past.jumped || past.short.is_some() {
        lost_from(at, dir, env)?
    } else {
        Vec::new()
    };
    let unnamed = past.short.and_then(|from| {
        beyond((from, super::before(to)), [&lost, &[]])
            .into_iter()
            .min()
    });
    // A loss recorded since the reset points were last brought up is waited for, not passed. The pass judged it by
    // the manifest of that moment, so the list is read after it.
    if let Some((first, last)) = latch.untold(lost, seen)
        && first < read.until.unwrap_or(to)
        && unnamed.is_none_or(|u| first < u.0)
    {
        if first <= at {
            let found_at = chunks.found_at(first, last);
            return Err(Unread::Owed { last, found_at });
        }
        read.facts.retain(|s| s.position < first);
        read.commits.retain(|(p, _)| *p < first);
        read.until = Some(first);
    } else if let Some(end) = unnamed.and_then(|u| hole_ends(u, (at, to), &chunks)) {
        read.until = end?;
    }
    let Span {
        facts: out,
        commits,
        after,
        until,
    } = read;
    let mut keys: Vec<Key> = out
        .iter()
        .filter(|s| s.row.changed_at.is_some())
        .map(|s| (s.row.series_id, s.row.t))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    let found = if keys.is_empty() {
        Found::default()
    } else {
        lookup(&keys)
    };
    let facts = out
        .into_iter()
        .map(|s| {
            let key = (s.row.series_id, s.row.t);
            let Some(c) = s.row.changed_at else {
                return (s, false, false);
            };
            let mut others = found.facts.get(&key).into_iter().flatten();
            let outranked =
                others.any(|f| f.position < s.position && f.row.changed_at.is_some_and(|d| d > c));
            let unchecked = !outranked && found.unreadable.contains(&key);
            (s, outranked, unchecked)
        })
        .collect();
    Ok(Span {
        facts,
        commits,
        after,
        until,
    })
}

/// Whether a generation whose first kept batch starts at `first` lacks `at`: same generation, and above `at` and above the
/// generation's first position.
fn starts_above(first: LogPos, at: LogPos) -> bool {
    first.generation == at.generation && first.sequence > at.sequence.max(1)
}

/// A fact read back, whether it was outranked when committed, and whether that is unchecked.
pub(super) type ReadFact = (Stored, bool, bool);

/// What a read of a span of positions gave.
#[derive(Debug)]
pub(super) struct Span<F> {
    pub(super) facts: Vec<F>,
    /// The last position and commit time of each batch with a position in the span, in order.
    pub(super) commits: Vec<(LogPos, i64)>,
    /// The generation of the first position kept from the span's end on.
    pub(super) after: Option<u32>,
    /// The first position of a hole that ended the read before the span's end.
    pub(super) until: Option<LogPos>,
}

/// Positions of a span that no batch held and no hole named.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Past {
    /// Some, from the span's start on, lie before a batch.
    jumped: bool,
    /// The log ended before the span did: the first of them. With no batch above it nothing names that hole.
    short: Option<LogPos>,
}

/// Why the log gave no facts for a span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unread {
    /// A part of it could not be read, of this segment where it is known.
    Failed(Option<u64>),
    /// Its first position is in a segment no longer kept, whether or not later ones of its generation are (Q-4402).
    Below,
    /// Its first position is in a hole, up to `last`, that no record explains and no compacted file serves; and when a
    /// finding of the segment it was in was recorded.
    Owed { last: LogPos, found_at: Option<i64> },
}

/// The log as [`read_positions`] takes it.
trait Parts {
    /// Up to `size` events more, and whether others follow.
    fn part(&mut self, size: usize) -> Result<(Vec<ReadEvent>, bool), ReaderError>;
    /// Starts past segment `file_id`, which is gone ([`pass_missing`]): the positions passed over.
    fn pass(
        &mut self,
        file_id: u64,
        of: (&Chunks, &Latch),
        read: Option<LogPos>,
    ) -> Option<GoneRun>;
}

impl Parts for LogReader {
    fn part(&mut self, size: usize) -> Result<(Vec<ReadEvent>, bool), ReaderError> {
        let (r, more) = self.refresh_some(size)?;
        Ok((r.events, more))
    }

    fn pass(
        &mut self,
        file_id: u64,
        of: (&Chunks, &Latch),
        read: Option<LogPos>,
    ) -> Option<GoneRun> {
        self.restart();
        let passed = pass_missing(self, file_id, of.0, of.1, read);
        passed.ok().flatten().map(|p| p.run)
    }
}

/// The facts with positions from `at` up to `to` (not included) and their batches, each invalid region met given to
/// `region`, and what was passed. An error if a part of the log could not be read before `to` was reached, if `at` is in
/// a hole, or if `at` is compacted and the log holds none of its generation or only what is above it. `placed`: the read
/// starts in a kept segment that reaches down to `at`, so nothing above `at` tells that. Every hole met is noted; one
/// above `at` ends the read.
fn read_positions(
    log: &mut impl Parts,
    (at, to): (LogPos, LogPos),
    placed: bool,
    (chunks, latch): (&Chunks, &Latch),
    region: &mut dyn FnMut(u64, u64, u64),
) -> Result<(Span<Stored>, Past), Unread> {
    // A placed read stops near `to`, not a whole part past it.
    let size = match to.sequence.checked_sub(at.sequence) {
        Some(n) if placed && to.generation == at.generation => {
            usize::try_from(n).map_or(PART, |n| n.clamp(1, PART))
        }
        _ => PART,
    };
    // X-7: a position in a released segment is never replayed from a later one. It is in one when no batch of its
    // generation is `met` before what is above it, or before the log's end.
    let gone = !placed && chunks.compacted(at);
    let mut met = false;
    let mut out = Span {
        facts: Vec::new(),
        commits: Vec::new(),
        after: None,
        until: None,
    };
    // The last position read; of a placed read, none is known below its first batch.
    let mut read = (!placed).then(LogPos::default);
    let mut past = Past::default();
    loop {
        let (events, more) = match log.part(size) {
            Ok(r) => r,
            Err(ReaderError::SegmentMissing { file_id }) => {
                let Some(run) = log.pass(file_id, (chunks, latch), read) else {
                    return Err(Unread::Failed(Some(file_id)));
                };
                let first = read.map_or(run.first, |r| run.first.max(next(r)));
                match hole_ends((first, run.last), (at, to), chunks) {
                    None => continue,
                    Some(end) => {
                        out.until = end?;
                        return Ok((out, past));
                    }
                }
            }
            Err(e) => return Err(Unread::Failed(file_of(&e))),
        };
        latch.note_holes(&events);
        for e in events {
            match e {
                ReadEvent::Batch(b) => {
                    let above = b.first.generation > at.generation || starts_above(b.first, at);
                    if gone && !met && above {
                        return Err(Unread::Below);
                    }
                    met |= b.first.generation == at.generation;
                    let below = read.filter(|r| r.generation == b.first.generation);
                    let due = below.map_or(1, |r| next(r).sequence);
                    past.jumped |= b.first > at && b.first.sequence > due;
                    read = Some(b.last);
                    if b.last >= to {
                        out.after.get_or_insert(b.first.generation);
                    }
                    if b.first >= to {
                        return Ok((out, past));
                    }
                    if b.last < at {
                        continue;
                    }
                    out.commits.push((b.last, b.commit_time));
                    let mut sequence = b.first.sequence;
                    for item in b.content.items {
                        let p = LogPos {
                            generation: b.first.generation,
                            sequence,
                        };
                        sequence += item.sequences();
                        if let Item::Fact(row) = item
                            && p >= at
                            && p < to
                        {
                            out.facts.push(Stored {
                                position: p,
                                received_at: b.content.received_at,
                                row,
                            });
                        }
                    }
                }
                ReadEvent::Void { above, .. } => {
                    out.facts.retain(|s| s.position <= above);
                    out.commits.retain(|(p, _)| *p <= above);
                }
                ReadEvent::Hole { first, last, .. } => {
                    if let Some(end) = hole_ends((first, last), (at, to), chunks) {
                        out.until = end?;
                        return Ok((out, past));
                    }
                }
                ReadEvent::Corruption {
                    file_id, region: r, ..
                } => region(file_id, r.start, r.end),
            }
        }
        if !more {
            if gone && !met {
                return Err(Unread::Below);
            }
            let from = read.map_or(at, next).max(at);
            past.short = Some(from).filter(|f| f.generation == to.generation && *f < to);
            return Ok((out, past));
        }
    }
}

#[cfg(test)]
mod placed_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn a_log_starts_above_a_position_only_in_its_generation_and_strictly_above_it() {
        let p = |generation, sequence| super::LogPos {
            generation,
            sequence,
        };
        assert!(super::starts_above(p(1, 5), p(1, 4)));
        assert!(!super::starts_above(p(1, 5), p(1, 5)));
        assert!(!super::starts_above(p(2, 5), p(1, 4)));
        assert!(!super::starts_above(p(1, 1), p(1, 0)));
        assert!(super::starts_above(p(1, 2), p(1, 0)));
    }

    use kvik_log::content::BatchContent;
    use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
    use kvik_log::reader::{ReadBatch, VoidCause};

    use super::*;

    impl Parts for VecDeque<Vec<ReadEvent>> {
        fn part(&mut self, _: usize) -> Result<(Vec<ReadEvent>, bool), ReaderError> {
            let events = self.pop_front().unwrap();
            Ok((events, !self.is_empty()))
        }

        fn pass(&mut self, _: u64, _: (&Chunks, &Latch), _: Option<LogPos>) -> Option<GoneRun> {
            None
        }
    }

    #[test]
    fn a_void_met_while_reading_takes_out_the_facts_and_the_commit_times_above_it() {
        let pos = |sequence| LogPos {
            generation: 0,
            sequence,
        };
        let batch = |first: u64, commit_time: i64| {
            let items = (first..first + 2)
                .map(|p| Item::Fact(rec(1, p as i64, p).stored.row.clone()))
                .collect();
            ReadEvent::Batch(ReadBatch {
                file_id: 1,
                offset: 64 * first,
                first: pos(first),
                last: pos(first + 1),
                commit_time,
                content: BatchContent {
                    first_sequence: first,
                    received_at: commit_time,
                    items,
                },
            })
        };
        let void = ReadEvent::Void {
            above: pos(2),
            cause: VoidCause::Rewritten,
        };
        let mut parts = VecDeque::from([
            vec![batch(1, 10), batch(3, 20), batch(5, 30)],
            vec![void, batch(3, 40)],
        ]);
        let chunks = Chunks::of_ranges(&[], &[], &[]);
        let (read, _) = read_positions(
            &mut parts,
            (pos(1), pos(9)),
            false,
            (&chunks, &Latch::default()),
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!(read.commits, [(pos(2), 10), (pos(4), 40)]);
        let facts: Vec<_> = read
            .facts
            .iter()
            .map(|s| (s.position.sequence, s.received_at))
            .collect();
        assert_eq!(facts, [(1, 10), (2, 10), (3, 40), (4, 40)]);
    }

    const S: i64 = 1_000_000_000;
    const SPAN: i64 = 10 * S;

    fn rec(series: u32, t: i64, sequence: u64) -> Arc<FactRec> {
        Arc::new(FactRec {
            stored: Stored {
                position: LogPos {
                    generation: 0,
                    sequence,
                },
                received_at: 0,
                row: FactRow {
                    series_id: series,
                    t,
                    quality: Quality::Good,
                    flags: FactFlags::default(),
                    value: Value::F64(0),
                    changed_at: None,
                },
            },
            outranked: false,
            unchecked: false,
        })
    }

    /// Notes one fact a second for series 1, `t` from 0 to `n - 1`, at `now`.
    fn filled(r: &mut Recent, n: i64, now: i64) {
        for k in 0..n {
            r.note(&rec(1, k * S, k as u64 + 1), || SPAN, now);
        }
    }

    #[test]
    fn the_window_holds_every_fact_from_its_floor_and_none_below() {
        let mut r = Recent::with_limits(1_000, usize::MAX);
        filled(&mut r, 100, 1_000 * S);
        let floor = 99 * S - SPAN;
        assert_eq!(r.floor(1), floor);
        assert_eq!(r.key((1, floor)).map(|v| v.len()), Some(1));
        assert!(r.key((1, floor - S)).is_none());
        assert_eq!(r.held(), 11);
    }

    #[test]
    fn the_window_follows_now_when_it_is_behind_the_data() {
        let mut r = Recent::with_limits(1_000, usize::MAX);
        filled(&mut r, 100, 50 * S);
        assert_eq!(r.floor(1), 50 * S - SPAN);
        assert_eq!(r.held(), 60);
    }

    #[test]
    fn the_cap_holds_whatever_now_is_and_raises_the_floor_past_the_key_that_left() {
        let mut r = Recent::with_limits(4, usize::MAX);
        filled(&mut r, 8, 0);
        assert_eq!(r.held(), 4);
        assert_eq!(r.floor(1), 3 * S + 1);
        assert!(r.key((1, 3 * S)).is_none());
        assert_eq!(r.key((1, 4 * S)).map(|v| v.len()), Some(1));
    }

    #[test]
    fn a_window_at_its_cap_allocates_one_slot_more_not_twice_as_many() {
        let mut r = Recent::with_limits(64, usize::MAX);
        for k in 0..200 {
            r.note(&rec(1, k * S, k as u64 + 1), || i64::MAX, i64::MAX);
        }
        assert_eq!(r.held(), 64);
        assert!(r.capacity() <= 65, "{}", r.capacity());
    }

    #[test]
    fn a_late_fact_takes_its_place_in_the_window_and_one_in_order_goes_at_the_end() {
        let mut r = Recent::with_limits(1_000, usize::MAX);
        for (k, t) in [0, 1, 3, 2, 4].into_iter().enumerate() {
            r.note(&rec(1, t * S, k as u64 + 1), || i64::MAX, i64::MAX);
        }
        for t in 0..5 {
            assert_eq!(r.key((1, t * S)).map(|v| v.len()), Some(1), "t = {t}");
        }
        let order: Vec<i64> = r.newest_first(1, i64::MAX).map(|s| s.row.t / S).collect();
        assert_eq!(order, [4, 3, 2, 1, 0]);
    }

    #[test]
    fn the_windows_stay_within_their_byte_budget() {
        let one = fact_bytes(&rec(1, 0, 1));
        let mut r = Recent::with_limits(1_000, 50 * one);
        // A span longer than the data: only the budget takes facts out.
        for k in 0..400u64 {
            r.note(
                &rec((k % 20) as u32, (k / 20) as i64 * S, k + 1),
                || i64::MAX,
                i64::MAX,
            );
            assert!(r.bytes() <= 50 * one);
        }
        assert_eq!(r.held(), 50);
        // Each series keeps its newest facts, all of them from its floor up; what left is below the floor.
        for s in 0..20 {
            let floor = r.floor(s);
            assert!(floor > 0 && floor <= 19 * S, "{floor}");
            assert!(r.key((s, floor - 1)).is_none());
            assert!(r.key((s, 0)).is_none());
            for t in (0..20).map(|k| k * S).filter(|t| *t >= floor) {
                assert_eq!(r.key((s, t)).map(|v| v.len()), Some(1));
            }
        }
    }
}
