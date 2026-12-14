//! Window folds of condition funnels (live-54 §3.3, A1.3, A1.4): one per (series, width) that a funnel of a consumer
//! with live runners reads, fed by intake, reset by a void and dropped on any registry entry of its series. The
//! source is the deliverer's own: `Recent`, then the log through `back`.

use std::collections::{BTreeMap, BTreeSet};

use kvik_log::entries::RouteOperator;

use super::Deliverer;
use super::gate_history::fact_item;
use crate::durable::index::Stored;
use crate::durable::windows::params;
use crate::fold::{self, Reading};
use crate::gates::SeriesParams;
use crate::health::DeliveryStats;
use crate::wfold::{Fold, Source, Sourced};

#[derive(Debug)]
struct Held {
    fold: Fold,
    sp: SeriesParams,
}

/// The funnels' folds by (series, width).
#[derive(Debug, Default)]
pub(super) struct Folds {
    held: BTreeMap<(u32, i64), Held>,
    /// Source calls made by evaluations (`window_reopens`).
    pub(super) reopens: u64,
}

/// A windowed funnel's evaluation: the aggregate (none when empty) and the node's coverage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct WindowValue {
    pub value: Option<f64>,
    pub coverage: i64,
}

impl Folds {
    /// Whether any fold reads `series`.
    pub(super) fn reads(&self, series: u32) -> bool {
        self.held
            .range((series, i64::MIN)..=(series, i64::MAX))
            .next()
            .is_some()
    }

    /// Feeds the fact now current at `t` of `series`; `None` when it has no usable reading.
    pub(super) fn touched(&mut self, series: u32, t: i64, r: Option<&Reading>) {
        for h in self
            .held
            .range_mut((series, i64::MIN)..=(series, i64::MAX))
            .map(|(_, h)| h)
        {
            h.fold.touched(t, r);
        }
    }

    /// A void: every fold forgets what it holds.
    pub(super) fn reset(&mut self) {
        for h in self.held.values_mut() {
            h.fold.reset();
        }
    }

    /// A registry entry of `series`: its folds are dropped and the next evaluation seeds them afresh (A1.4).
    pub(super) fn registry_changed(&mut self, series: u32) {
        self.held.retain(|(s, _), _| *s != series);
    }

    /// Keeps only the folds some funnel still reads.
    pub(super) fn retain(&mut self, used: &BTreeSet<(u32, i64)>) {
        self.held.retain(|k, _| used.contains(k));
    }

    /// `stats` with the window statistics of these folds.
    pub(super) fn stats(&self, mut stats: DeliveryStats) -> DeliveryStats {
        let n = |x: usize| u64::try_from(x).unwrap_or(u64::MAX);
        stats.window_folds = n(self.held.len());
        stats.window_units = n(self.held.values().map(|h| h.fold.units_held()).sum());
        stats.window_bytes = n(self.held.values().map(|h| h.fold.bytes()).sum());
        stats.window_reopens = self.reopens;
        stats
    }
}

/// The deliverer's data as a fold's source; a failed or damaged read leaves `incomplete` set.
struct Src<'a> {
    d: &'a Deliverer,
    sp: &'a SeriesParams,
}

impl Source for Src<'_> {
    fn readings(&mut self, series: u32, from: i64, to: i64) -> Sourced {
        let was = self.d.incomplete.replace(false);
        let mut out = Sourced::default();
        if to > i64::MIN {
            self.d.back(series, to - 1, &mut |f| {
                let Some(r) = self.d.reading(f, self.sp) else {
                    return true;
                };
                if r.0 >= from {
                    out.within.push(r);
                    true
                } else {
                    out.before = Some(r);
                    false
                }
            });
        }
        out.within.reverse();
        out.complete = !self.d.incomplete.get();
        self.d.incomplete.set(was || !out.complete);
        out
    }
}

impl Deliverer {
    /// A stored fact as a fold's reading: none when it is bad quality or holds no usable value.
    fn reading(&self, f: &Stored, sp: &SeriesParams) -> Option<Reading> {
        sp.reading(&fact_item(&f.row, self))
    }

    /// The series' summary parameters and state names as the view holds them now.
    fn series_params(&self, series: u32) -> SeriesParams {
        self.view
            .registry
            .get(series)
            .map(|s| SeriesParams {
                params: params(&s.def),
                states: s.def.state_names.clone(),
            })
            .unwrap_or_default()
    }

    /// Feeds the folds of a fact's series with the fact now current at its `t` (N1).
    pub(super) fn feed_folds(&self, f: &Stored) {
        if !self.folds.borrow().reads(f.row.series_id) {
            return;
        }
        let sp = self.series_params(f.row.series_id);
        let r = self.reading(f, &sp);
        self.folds
            .borrow_mut()
            .touched(f.row.series_id, f.row.t, r.as_ref());
    }

    /// The funnel window `[now − width, now)` of `series` (spec §6 Windows): created and seeded by the first
    /// evaluation that needs it. An incomplete source answer sets `incomplete`.
    pub(super) fn window_value(&self, series: u32, op: &RouteOperator, now: i64) -> WindowValue {
        let key = (series, op.width);
        let found = self.folds.borrow_mut().held.remove(&key);
        let mut held = match found {
            Some(h) => h,
            None => {
                let sp = self.series_params(series);
                Held {
                    fold: Fold::new(series, sp.params, op.width),
                    sp,
                }
            }
        };
        let ev = held.fold.node(
            now,
            &mut Src {
                d: self,
                sp: &held.sp,
            },
        );
        if !ev.complete {
            self.incomplete.set(true);
        }
        self.folds.borrow_mut().reopens += u64::from(ev.reopened);
        let node = fold::model_node(ev.node, &held.sp.states);
        let spec = self.view.registry.get(series).map(|s| &s.spec);
        let agg = crate::durable::gates::model_aggregate(op.aggregate, op.state, spec);
        let value = node.aggregate(&agg).and_then(|a| a.to_f64());
        let coverage = i64::try_from(node.coverage).unwrap_or(i64::MAX);
        self.folds.borrow_mut().held.insert(key, held);
        WindowValue { value, coverage }
    }
}
