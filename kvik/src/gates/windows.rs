//! A gate's window input: one fold per (series, width) in each core, fed by the core's facts and
//! evaluated only at the core's instants, reading what it does not hold through the core's [`History`] as of the
//! evaluation's position. A fold is a function of the log at the frontier (F1), so it is not state: it is left out
//! of equality and of snapshots, and a restored core rebuilds it.

use std::collections::{BTreeMap, BTreeSet, btree_map};
use std::fmt;

use kvik_model::gate::Window as Input;
use kvik_model::summary::{AggValue, Params};
use kvik_model::types::{Kind, Nanos, Position, SeriesId, Value};

use super::{FactItem, History, HistoryError};
use crate::fold::{self, Reading};
use crate::wfold::{Fold, Source, Sourced};

/// What a series' window depends on: its summary parameters and its declared state names.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SeriesParams {
    /// Summary parameters.
    pub params: Params,
    /// Declared state names, by index.
    pub states: Vec<String>,
}

impl Default for SeriesParams {
    fn default() -> Self {
        SeriesParams {
            params: Params::new(Kind::Gauge, None),
            states: Vec::new(),
        }
    }
}

impl SeriesParams {
    /// A fact as a summarised reading: none for one without a usable value or a state the series does not name.
    pub fn reading(&self, f: &FactItem) -> Option<Reading> {
        if !f.usable() {
            return None;
        }
        let v = match &f.value {
            Value::Num(x) => kvik_tree::Value::F64(*x),
            Value::Bool(b) => kvik_tree::Value::Bool(*b),
            Value::Str(s) if self.params.kind == Kind::State => {
                let i = self.states.iter().position(|n| n == s)?;
                kvik_tree::Value::State(u16::try_from(i).ok()?)
            }
            Value::Str(s) => kvik_tree::Value::Text(s.clone()),
            Value::Absent => return None,
        };
        Some((f.t, v))
    }
}

#[derive(Clone)]
struct Held {
    fold: Fold,
    sp: SeriesParams,
}

/// A fold taken out of a core, for another at the same frontier.
pub(super) struct Window((SeriesId, Nanos), Held);

/// A core's window folds by (series, width).
#[derive(Clone, Default)]
pub(crate) struct Windows {
    folds: BTreeMap<(SeriesId, Nanos), Held>,
    /// Shed to stay within the window memory (live-54 §3.5): read from the source at each evaluation until the
    /// references of the pair change.
    shed: BTreeSet<(SeriesId, Nanos)>,
}

// Not state: two cores at one frontier are equal whatever folds they hold.
impl PartialEq for Windows {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl fmt::Debug for Windows {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.folds.keys()).finish()
    }
}

/// The core's history as a fold's source, as of one position; the first failed read is kept for the core to fail on.
struct Src<'a> {
    history: &'a dyn History,
    through: Position,
    failed: Option<HistoryError>,
}

impl Source for Src<'_> {
    fn readings(&mut self, series: u32, from: Nanos, to: Nanos) -> Sourced {
        if self.failed.is_some() {
            return Sourced::default();
        }
        match self
            .history
            .readings(SeriesId(series), from, to, self.through)
        {
            Ok(s) => s,
            Err(e) => {
                self.failed = Some(e);
                Sourced::default()
            }
        }
    }
}

impl Windows {
    /// Feeds a fact the core applied and no fact outranks (G3).
    pub fn touched(&mut self, f: &FactItem) {
        for (_, h) in self
            .folds
            .range_mut((f.series, Nanos::MIN)..=(f.series, Nanos::MAX))
        {
            h.fold.touched(f.t, h.sp.reading(f).as_ref());
        }
    }

    /// Drops every fold of `series` (a definition or parameter change, Q-8610).
    pub fn drop_series(&mut self, series: SeriesId) {
        self.folds.retain(|(s, _), _| *s != series);
        self.shed.retain(|(s, _)| *s != series);
    }

    /// Drops every fold (a reset).
    pub fn clear(&mut self) {
        self.folds.clear();
        self.shed.clear();
    }

    /// Keeps only the folds whose (series, width) some instance still reads.
    pub fn retain(&mut self, used: impl Fn(SeriesId, Nanos) -> bool) {
        self.folds.retain(|(s, w), _| used(*s, *w));
        self.shed.retain(|(s, w)| used(*s, *w));
    }

    /// About the bytes the folds hold.
    pub fn bytes(&self) -> usize {
        self.folds.values().map(|h| h.fold.bytes()).sum()
    }

    /// The folds held and the units they hold.
    pub fn counts(&self) -> (usize, usize) {
        (
            self.folds.len(),
            self.folds.values().map(|h| h.fold.units_held()).sum(),
        )
    }

    /// The fold holding the most bytes, with its bytes.
    pub fn largest(&self) -> Option<((SeriesId, Nanos), usize)> {
        self.folds
            .iter()
            .map(|(k, h)| (*k, h.fold.bytes()))
            .max_by_key(|(_, b)| *b)
    }

    /// Drops the fold of `key` and reads its window from the source at each evaluation from now on.
    pub fn shed(&mut self, key: (SeriesId, Nanos)) {
        self.folds.remove(&key);
        self.shed.insert(key);
    }

    /// Sheds each fold held that `was` shed.
    pub(super) fn shed_as(&mut self, was: &Windows) {
        for key in &was.shed {
            if self.folds.contains_key(key) {
                self.shed(*key);
            }
        }
    }

    /// Whether `key` has no fold and may have one.
    pub(super) fn lacks(&self, key: (SeriesId, Nanos)) -> bool {
        !self.folds.contains_key(&key) && !self.shed.contains(&key)
    }

    /// The fold of `key`, where it folds by the parameters `sp`.
    pub(super) fn take(&mut self, key: (SeriesId, Nanos), sp: &SeriesParams) -> Option<Window> {
        let h = self.folds.remove(&key)?;
        (h.sp == *sp).then_some(Window(key, h))
    }

    /// Goes on with a fold another core seeded and fed every fact up to this core's frontier.
    pub(super) fn adopt(&mut self, w: Window) {
        if self.lacks(w.0) {
            self.folds.insert(w.0, w.1);
        }
    }

    /// The pairs held, in order.
    #[cfg(test)]
    pub fn keys(&self) -> Vec<(SeriesId, Nanos)> {
        self.folds.keys().copied().collect()
    }

    /// The window input of `series` at `now`, reading as of `through`: none below `min_coverage` (Q-1141) or when
    /// the aggregate has no value. A fold is created and seeded by the first evaluation that needs it.
    pub fn value(
        &mut self,
        series: SeriesId,
        w: &Input,
        now: Nanos,
        through: Position,
        history: &dyn History,
    ) -> Result<Option<Value>, HistoryError> {
        let key = (series, w.width);
        let mut once;
        let h = if self.shed.contains(&key) {
            let sp = history.params(series, through)?;
            once = Held {
                fold: Fold::new(series.0, sp.params, w.width),
                sp,
            };
            &mut once
        } else {
            match self.folds.entry(key) {
                btree_map::Entry::Occupied(o) => o.into_mut(),
                btree_map::Entry::Vacant(v) => {
                    let sp = history.params(series, through)?;
                    let fold = Fold::new(series.0, sp.params, w.width);
                    v.insert(Held { fold, sp })
                }
            }
        };
        let mut src = Src {
            history,
            through,
            failed: None,
        };
        let ev = h.fold.node(now, &mut src);
        if let Some(e) = src.failed {
            self.folds.remove(&key);
            return Err(e);
        }
        let node = fold::model_node(ev.node, &h.sp.states);
        if node.coverage * 1_000 < i128::from(w.min_coverage) * i128::from(w.width) {
            return Ok(None);
        }
        Ok(node.aggregate(&w.aggregate).and_then(|a| match a {
            AggValue::Exact(_) => a.to_f64().map(Value::Num),
            AggValue::Value(v) => Some(v),
        }))
    }
}
