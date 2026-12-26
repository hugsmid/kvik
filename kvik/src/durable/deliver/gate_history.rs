//! The gates core's history reads on the durable backend (Q-1880, Q-2001): the series' facts at or before a position,
//! read from the log above C(g) and from the compacted files at or below it (Q-13612), judged by the same rules as the
//! tests' double ([`Replay`]).

mod blocks;
mod owned;

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use kvik_log::entries::Entry;
use kvik_log::facts::FactRow;
use kvik_log::reader::FoundFact;
use kvik_log::writer::Position as LogPos;
use kvik_model::types::{Nanos, Position, SeriesId};

use super::{Deliverer, next};
use crate::durable::gates::core_value;
use crate::durable::index::quality_out;
use crate::durable::keys::OnLog;
use crate::durable::keys::chunks::{ChunkFacts, union};
use crate::durable::read::chunks::Chunks;
use crate::gates::{FactItem, History, HistoryError, Replay, SeriesParams, SeriesState};
use crate::wfold::Sourced;
use blocks::{Blocks, Of};
pub(super) use owned::{Known, Matching, Owned, Reads, note_matching};

pub(super) fn log_pos(p: Position) -> LogPos {
    LogPos {
        generation: p.generation,
        sequence: p.sequence,
    }
}

pub(super) fn core_pos(p: LogPos) -> Position {
    Position::new(p.generation, p.sequence)
}

/// The series a definition, alias or retirement entry changes: a definition entry to the gates core (for `Each`).
pub(super) fn defined(e: &Entry) -> Option<u32> {
    match e {
        Entry::Definition(d) => Some(d.id),
        Entry::Alias { id, .. } | Entry::Retirement { id, .. } => Some(*id),
        _ => None,
    }
}

/// The series a parameter-change entry changes: dropping its gate window folds.
pub(super) fn params_changed(e: &Entry) -> Option<u32> {
    match e {
        Entry::ParameterChange(p) => Some(p.id),
        _ => None,
    }
}

/// The series' names in `view` (after its entry is applied), none once retired.
pub(super) fn names_of(id: u32, view: &crate::durable::routing::View) -> Vec<String> {
    view.registry
        .get(id)
        .filter(|s| !s.retired())
        .map(|s| s.names.clone())
        .unwrap_or_default()
}

/// A fact as the gates core is fed it.
pub(super) fn fact_item(row: &FactRow, d: &Deliverer) -> FactItem {
    item_of(row, d.view.registry.get(row.series_id).map(|s| &s.spec))
}

fn item_of(row: &FactRow, spec: Option<&crate::series::SeriesSpec>) -> FactItem {
    FactItem {
        series: SeriesId(row.series_id),
        t: row.t,
        value: core_value(&row.value, spec),
        quality: crate::backend::convert::mquality(quality_out(row.quality)),
        changed_at: row.changed_at,
    }
}

/// What a [`LogHistory`] stands on: the deliverer under its lock, or what a gate's start took of it ([`Owned`]).
pub(super) trait Kept {
    /// Runs `f` on the log, or fails when there is none to read.
    fn on_log<R>(&self, f: impl FnOnce(&mut OnLog<'_>) -> R) -> Result<R, HistoryError>;
    /// Runs `f` on the compacted files.
    fn on_files<R>(&self, f: impl FnOnce(&ChunkFacts) -> R) -> R;
    /// Counts a read asked for.
    fn asked(&self);
    /// Counts the facts a read found.
    #[cfg(test)]
    fn found(&self, facts: u64);
    fn item(&self, row: &FactRow) -> FactItem;
    /// As [`History::params`].
    fn params(&self, series: SeriesId, through: Position) -> Result<SeriesParams, HistoryError>;
    /// As [`History::matching`].
    fn matching(&self, pattern: &str, through: Position) -> Result<Vec<SeriesId>, HistoryError>;
}

/// [`History`] over the log and the compacted files of `d`: a series' facts read through their indexes, once
/// per series, position and window for the core call it serves, so a reseed reads each series once for all its gates
/// (Q-2001). A read takes the facts from a window before the time asked about and answers from them only where
/// the facts before it cannot change the answer; otherwise it widens the window, at last to the whole series. A
/// window's readings are read in [`Blocks`].
pub(super) struct LogHistory<'a, K = Deliverer> {
    d: &'a K,
    /// The compacted files at the first read; `None` where the manifest cannot be read.
    chunks: OnceCell<Option<Chunks>>,
    read: RefCell<HashMap<WindowKey, Option<Rc<Window>>>>,
    blocks: RefCell<Blocks>,
    params: RefCell<HashMap<(SeriesId, Position), SeriesParams>>,
}

fn unreadable() -> HistoryError {
    HistoryError("the log or a compacted file could not be read".into())
}

impl Kept for Deliverer {
    fn on_log<R>(&self, f: impl FnOnce(&mut OnLog<'_>) -> R) -> Result<R, HistoryError> {
        let mut reader = self.local().ok_or_else(unreadable)?;
        Ok(f(&mut OnLog {
            reader: &mut reader,
            lost: &self.damaged,
            latch: &self.latch,
        }))
    }

    fn on_files<R>(&self, f: impl FnOnce(&ChunkFacts) -> R) -> R {
        f(&self.chunks.borrow())
    }

    fn asked(&self) {
        self.slow.set(self.slow.get() + 1);
    }

    #[cfg(test)]
    fn found(&self, facts: u64) {
        self.gate_reads.set(self.gate_reads.get() + 1);
        self.gate_facts_read.set(self.gate_facts_read.get() + facts);
    }

    fn item(&self, row: &FactRow) -> FactItem {
        fact_item(row, self)
    }

    // The view as of `through` (Q-8217): parameters change only at an entry's position on this backend, so the
    // view is exact for every evaluation at or after it.
    fn params(&self, series: SeriesId, through: Position) -> Result<SeriesParams, HistoryError> {
        // The view at the head serves where no later entry is about the series.
        let mut later = self.entries.range(next(log_pos(through))..);
        let changed = later.any(|(_, e)| {
            defined(e) == Some(series.0)
                || params_changed(e) == Some(series.0)
                || matches!(e, Entry::ScaleRaise { id, .. } if *id == series.0)
        });
        let view = changed.then(|| self.view_before(next(log_pos(through))));
        let v = view.as_ref().unwrap_or(&self.view);
        Ok(v.series_params(series.0))
    }

    fn matching(&self, pattern: &str, through: Position) -> Result<Vec<SeriesId>, HistoryError> {
        let view = if log_pos(through) >= self.head {
            None
        } else {
            Some(self.view_before(next(log_pos(through))))
        };
        let v = view.as_ref().unwrap_or(&self.view);
        Ok(v.matching(pattern).into_iter().map(SeriesId).collect())
    }
}

/// A window: its series, the position read through and its `lo`.
type WindowKey = (SeriesId, Position, Nanos);

const DAY: Nanos = 86_400_000_000_000;

/// The windows tried, in days before the time asked about, before the whole series (Q-2295). The first covers the
/// longest look-back (24 h).
const WINDOWS: [i64; 3] = [1, 16, 256];

/// The series' facts with `t` at or after `lo`, the commit time of the first of them, and whether they are all it has.
struct Window {
    replay: Replay,
    first_commit: Nanos,
    whole: bool,
}

impl<'a, K: Kept> LogHistory<'a, K> {
    pub(super) fn new(d: &'a K) -> Self {
        LogHistory {
            d,
            chunks: OnceCell::new(),
            read: RefCell::default(),
            blocks: RefCell::default(),
            params: RefCell::default(),
        }
    }

    fn chunks(&self) -> Result<&Chunks, HistoryError> {
        self.chunks
            .get_or_init(|| self.d.on_files(ChunkFacts::chunks))
            .as_ref()
            .ok_or_else(unreadable)
    }

    /// One read of the log and the files: the facts with `t` in `lo..=hi`, in position order.
    fn facts(
        &self,
        series: SeriesId,
        lo: Nanos,
        hi: Nanos,
        through: Position,
    ) -> Result<Vec<FoundFact>, HistoryError> {
        self.d.asked();
        let chunks = self.chunks()?;
        let (span, at) = ((lo, hi), (None, log_pos(through)));
        let log = self
            .d
            .on_log(|on| on.within(series.0, span, at, chunks))?
            .ok_or_else(unreadable)?;
        let files = self.d.on_files(|f| f.within(chunks, series.0, span, at));
        // Below C(g) the files, above it the log.
        let facts = union(log, files.ok_or_else(unreadable)?);
        #[cfg(test)]
        self.d.found(facts.len() as u64);
        Ok(facts)
    }

    /// The facts with `t` at or after `lo`, none when the window is empty but the series is not, or a fact before
    /// it may have been committed after its first (a backfill the window cannot see).
    fn window(
        &self,
        series: SeriesId,
        through: Position,
        lo: Nanos,
    ) -> Result<Option<Rc<Window>>, HistoryError> {
        // One reaching further back answers as well.
        let read = self.read.borrow();
        let wider = |(k, w): &(&WindowKey, &Option<Rc<Window>>)| {
            (k.0, k.1) == (series, through) && k.2 <= lo && (k.2 == lo || w.is_some())
        };
        if let Some((_, w)) = read.iter().filter(wider).max_by_key(|(k, _)| k.2) {
            return Ok(w.clone());
        }
        drop(read);
        let facts = self.facts(series, lo, i64::MAX, through)?;
        let upto = log_pos(through);
        // Whether a fact before the window may be committed after its first (a backfill it cannot see), and whether
        // any fact is before it at all.
        let chunks = self.chunks()?;
        let before = |on: &mut OnLog, above| {
            let (span, at) = ((i64::MIN, lo - 1), (above, upto));
            on.any(series.0, span, at, chunks)
                || self.d.on_files(|f| f.any(chunks, series.0, span, at))
        };
        let (backfilled, whole) = self.d.on_log(|on| match facts.first() {
            _ if lo == i64::MIN => (false, true),
            None => (false, !before(on, None)),
            Some(f) => match before(on, Some(f.position)) {
                true => (true, false),
                false => (false, !before(on, None)),
            },
        })?;
        let backfilled = backfilled || (facts.is_empty() && !whole);
        let w = (!backfilled).then(|| {
            let mut replay = Replay::default();
            for f in &facts {
                replay.push(f.received_at, core_pos(f.position), self.d.item(&f.row));
            }
            Rc::new(Window {
                replay,
                first_commit: facts.first().map_or(i64::MIN, |f| f.received_at),
                whole,
            })
        });
        // Q-8823: reads at an earlier position are not asked again once `through` has moved on.
        let mut read = self.read.borrow_mut();
        read.retain(|k, _| k.1 == through);
        read.insert((series, through, lo), w.clone());
        Ok(w)
    }

    /// The first window before `x` whose facts answer exactly (`exact`), else the whole series.
    fn pick<T>(
        &self,
        series: SeriesId,
        through: Position,
        x: Nanos,
        answer: impl Fn(&Replay) -> Result<T, HistoryError>,
        exact: impl Fn(&T, &Window) -> bool,
    ) -> Result<T, HistoryError> {
        for days in WINDOWS {
            // Whole days, so the calls of one core call share their reads.
            let lo = x
                .saturating_sub(days * DAY)
                .div_euclid(DAY)
                .saturating_mul(DAY);
            if let Some(w) = self.window(series, through, lo)? {
                let a = answer(&w.replay)?;
                if w.whole || exact(&a, &w) {
                    return Ok(a);
                }
            }
        }
        match self.window(series, through, i64::MIN)? {
            Some(w) => answer(&w.replay),
            None => Err(unreadable()),
        }
    }
}

impl Deliverer {
    /// The bounded history's answers at the head against the whole series' (Q-2001): the first that differs.
    #[cfg(test)]
    pub(crate) fn gate_history_differs(
        &self,
        series: SeriesId,
        now: Nanos,
        from: Nanos,
    ) -> Option<String> {
        let through = core_pos(self.head);
        let h = LogHistory::new(self);
        // Apart, or the bounded reads would answer from it.
        let whole = LogHistory::new(self);
        let whole = whole.window(series, through, i64::MIN).ok()??;
        let w = &whole.replay;
        let mut pairs = vec![
            (
                format!("{:?}", h.series(series, now, through)),
                format!("{:?}", w.series(series, now, through)),
            ),
            (
                format!("{:?}", h.at_look_back(series, from, through)),
                format!("{:?}", w.at_look_back(series, from, through)),
            ),
            (
                format!("{:?}", h.facts_since(series, from, through)),
                format!("{:?}", w.facts_since(series, from, through)),
            ),
        ];
        // An hour at a time as a seed walks its window, then wider, then as of a position halfway.
        let hour = DAY / 24;
        let walk = (0..30).map(|k| (from + k * hour, from + (k + 1) * hour));
        let ranges: Vec<(Nanos, Nanos)> = walk
            .chain([
                (from, now),
                (now, Nanos::MAX),
                (from - 40 * DAY, now + DAY),
                (from, from),
                (from - 300 * DAY, from - 299 * DAY),
                (Nanos::MIN, Nanos::MAX),
            ])
            .collect();
        let half = Position::new(through.generation, through.sequence / 2);
        for at in [through, half] {
            let sp = h.params(series, at).ok()?;
            for &(a, b) in &ranges {
                pairs.push((
                    format!("{:?}", h.readings(series, a, b, at)),
                    format!(
                        "{:?}",
                        Ok::<_, HistoryError>(w.readings_by(series, a, b, at, &sp))
                    ),
                ));
            }
        }
        pairs
            .into_iter()
            .find(|(a, b)| a != b)
            .map(|(a, b)| format!("bounded {a}\nwhole {b}"))
    }
}

// What a window omits is facts with `t` before `lo`, each committed at or before its first fact (else no window).
// They change no answer about a time at or after `lo` once the window holds a usable fact in effect then; nor the
// last arrival once the window has one; nor the facts committed from a
// time after its first commit (the seed asks for those after the look-back's start, which needs one anyway).
impl<K: Kept> History for LogHistory<'_, K> {
    fn series(
        &self,
        series: SeriesId,
        now: Nanos,
        through: Position,
    ) -> Result<SeriesState, HistoryError> {
        self.pick(
            series,
            through,
            now,
            |r| r.series(series, now, through),
            // Every arrival in the window is at or after its `lo` and its first commit, so above any it omits.
            |st, _| st.live.is_some() && st.last_arrival.is_some(),
        )
    }

    fn at_look_back(
        &self,
        series: SeriesId,
        from: Nanos,
        through: Position,
    ) -> Result<SeriesState, HistoryError> {
        self.pick(
            series,
            through,
            from,
            |r| r.at_look_back(series, from, through),
            |st, _| st.live.is_some(),
        )
    }

    fn facts_since(
        &self,
        series: SeriesId,
        from: Nanos,
        through: Position,
    ) -> Result<Vec<(Nanos, Position, FactItem, bool)>, HistoryError> {
        self.pick(
            series,
            through,
            from,
            |r| r.facts_since(series, from, through),
            |_, w| w.first_commit < from,
        )
    }

    fn readings(
        &self,
        series: SeriesId,
        from: Nanos,
        to: Nanos,
        through: Position,
    ) -> Result<Sourced, HistoryError> {
        let sp = self.params(series, through)?;
        let of = Of { series, through };
        self.blocks
            .borrow_mut()
            .readings(of, from, to, &sp, self.d, &|lo, hi| {
                self.facts(series, lo, hi, through)
            })
    }

    fn params(&self, series: SeriesId, through: Position) -> Result<SeriesParams, HistoryError> {
        if let Some(sp) = self.params.borrow().get(&(series, through)) {
            return Ok(sp.clone());
        }
        let sp = self.d.params(series, through)?;
        self.params
            .borrow_mut()
            .insert((series, through), sp.clone());
        Ok(sp)
    }

    fn matching(&self, pattern: &str, through: Position) -> Result<Vec<SeriesId>, HistoryError> {
        self.d.matching(pattern, through)
    }
}
