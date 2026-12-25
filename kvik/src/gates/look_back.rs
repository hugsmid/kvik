//! The history a hold's seed reads through (Q-13449): the caller's as of the look-back's start, under the facts
//! committed inside the look-back, which the seed holds already. Every read below asks the caller as of that one
//! position, an hour at a time, so the facts replayed cost no read of their own.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use kvik_model::types::{HOUR, Nanos, Position, SeriesId};

use super::{FactItem, History, HistoryError, SeriesParams, SeriesState};
use crate::fold::{self, Reading};
use crate::wfold::Sourced;

/// Facts committed inside a look-back, as [`History::facts_since`] gives them.
pub(super) type Inside = [(Nanos, Position, FactItem, bool)];

/// Hours held at once: the head of a window moves through a day of them at most, and late facts reach others.
const HOURS: usize = 48;

pub(super) struct LookBack<'a> {
    history: &'a dyn History,
    series: SeriesId,
    /// The position before the look-back's first fact.
    floor: Position,
    params: SeriesParams,
    inside: &'a Inside,
    over: RefCell<Over>,
    /// The caller's readings as of `floor`, by the hour.
    hours: RefCell<BTreeMap<Nanos, Sourced>>,
    /// Off while the window is seeded, whose ranges are each read once.
    keep: Cell<bool>,
}

/// The readings `inside` gives as of a position.
#[derive(Default)]
struct Over {
    applied: usize,
    /// The reading current at each `t` the facts applied changed, none where no usable one is.
    current: BTreeMap<Nanos, Option<Reading>>,
}

impl<'a> LookBack<'a> {
    /// None when a reading's form changed inside the look-back, up to `at`: the caller's history answers as of each
    /// position then.
    pub fn new(
        history: &'a dyn History,
        series: SeriesId,
        floor: Position,
        at: Position,
        inside: &'a Inside,
    ) -> Result<Option<Self>, HistoryError> {
        let params = history.params(series, floor)?;
        let end = history.params(series, at)?;
        if (params.params.kind, &params.states) != (end.params.kind, &end.states) {
            return Ok(None);
        }
        Ok(Some(LookBack {
            history,
            series,
            floor,
            params,
            inside,
            over: RefCell::default(),
            hours: RefCell::default(),
            keep: Cell::new(false),
        }))
    }

    /// The window is seeded.
    pub fn seeded(&self) {
        self.keep.set(true);
    }

    fn apply(&self, through: Position) {
        let over = &mut *self.over.borrow_mut();
        let upto = self.inside.partition_point(|f| f.1 <= through);
        debug_assert!(over.applied <= upto, "a seed reads as of rising positions");
        for (_, _, f, outranked) in self.inside.get(over.applied..upto).unwrap_or_default() {
            if !outranked {
                over.current.insert(f.t, self.params.reading(f));
            }
        }
        over.applied = upto;
    }

    /// The caller's answer for `[from, to)` as of `floor`.
    fn below(&self, from: Nanos, to: Nanos) -> Result<Sourced, HistoryError> {
        let hour = from.div_euclid(HOUR).saturating_mul(HOUR);
        let end = hour.saturating_add(HOUR);
        if !self.keep.get() || to > end || hour > from {
            return self.history.readings(self.series, from, to, self.floor);
        }
        let mut hours = self.hours.borrow_mut();
        if !hours.contains_key(&hour) {
            let s = self.history.readings(self.series, hour, end, self.floor)?;
            if hours.len() >= HOURS {
                hours.pop_first();
            }
            hours.insert(hour, s);
        }
        let s = &hours[&hour];
        Ok(Sourced {
            before: fold::before(&s.within, from).or(s.before.as_ref()).cloned(),
            within: fold::within(&s.within, from, to).to_vec(),
            complete: s.complete,
        })
    }
}

impl History for LookBack<'_> {
    fn readings(
        &self,
        series: SeriesId,
        from: Nanos,
        to: Nanos,
        through: Position,
    ) -> Result<Sourced, HistoryError> {
        debug_assert_eq!(series, self.series, "a seed judges one series");
        self.apply(through);
        let mut s = self.below(from, to)?;
        let current = &self.over.borrow().current;
        if current.is_empty() {
            return Ok(s);
        }
        let to = to.max(from);
        if current.range(from..to).next().is_some() {
            let mut all: BTreeMap<Nanos, Option<Reading>> =
                s.within.into_iter().map(|r| (r.0, Some(r))).collect();
            all.extend(current.range(from..to).map(|(t, r)| (*t, r.clone())));
            s.within = all.into_values().flatten().collect();
        }
        // The caller's last reading before `from` that no fact inside replaced or withdrew.
        while let Some(t) = s.before.as_ref().map(|b| b.0)
            && current.contains_key(&t)
        {
            s.before = self.below(t, t)?.before;
        }
        let inside = current.range(..from).rev().find_map(|(_, r)| r.as_ref());
        if let Some(r) = inside
            && s.before.as_ref().is_none_or(|b| b.0 < r.0)
        {
            s.before = Some(r.clone());
        }
        Ok(s)
    }

    fn params(&self, series: SeriesId, through: Position) -> Result<SeriesParams, HistoryError> {
        if through == self.floor {
            return Ok(self.params.clone());
        }
        self.history.params(series, through)
    }

    fn series(
        &self,
        series: SeriesId,
        now: Nanos,
        through: Position,
    ) -> Result<SeriesState, HistoryError> {
        self.history.series(series, now, through)
    }

    fn at_look_back(
        &self,
        series: SeriesId,
        from: Nanos,
        through: Position,
    ) -> Result<SeriesState, HistoryError> {
        self.history.at_look_back(series, from, through)
    }

    fn matching(&self, pattern: &str, through: Position) -> Result<Vec<SeriesId>, HistoryError> {
        self.history.matching(pattern, through)
    }

    fn facts_since(
        &self,
        series: SeriesId,
        from: Nanos,
        through: Position,
    ) -> Result<Vec<(Nanos, Position, FactItem, bool)>, HistoryError> {
        self.history.facts_since(series, from, through)
    }
}
