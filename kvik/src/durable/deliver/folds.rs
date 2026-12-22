//! Window folds of condition funnels (live-54 §3.3, A1.3, A1.4): one per (series, width) that a funnel of a consumer
//! with live runners reads, fed by intake, dropped by a void and dropped on any registry entry of its series. The
//! source is the deliverer's own: `Recent`, then the log through `back`.

use std::collections::{BTreeMap, BTreeSet};

use kvik_log::entries::RouteOperator;

use super::Deliverer;
use super::gate_history::fact_item;
use crate::durable::index::Stored;
use crate::durable::wfold_tree::TreeSource;
use crate::durable::windows::params;
use crate::fold::{self, Reading};
use crate::gates::SeriesParams;
use crate::health::DeliveryStats;
use crate::wfold::{Evaluated, Fold, Source, Sourced};

#[derive(Debug)]
struct Held {
    fold: Fold,
    sp: SeriesParams,
}

/// The funnels' folds by (series, width).
#[derive(Debug, Default)]
pub(super) struct Folds {
    held: BTreeMap<(u32, i64), Held>,
    /// Shed to stay within the window memory (live-54 §3.5): read from the source at each evaluation until the
    /// references of the pair change.
    shed: BTreeSet<(u32, i64)>,
    /// [`TreeSeat::losses`](crate::durable::wfold_tree::TreeSeat::losses) when the folds held were last known good.
    losses: u64,
    /// Source calls made by evaluations (`window_reopens`).
    pub(super) reopens: u64,
}

/// A windowed funnel's evaluation: the aggregate (none when empty) and the node's coverage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WindowValue {
    pub value: Option<f64>,
    pub coverage: i64,
}

impl Folds {
    /// Feeds the fact now current at `t` of `series`, read with each fold's own parameters.
    fn touched(&mut self, series: u32, t: i64, read: impl Fn(&SeriesParams) -> Option<Reading>) {
        for h in self
            .held
            .range_mut((series, i64::MIN)..=(series, i64::MAX))
            .map(|(_, h)| h)
        {
            let r = read(&h.sp);
            h.fold.touched(t, r.as_ref());
        }
    }

    /// Drops the folds held if the losses of the process have changed since the last call: a fold keeps the nodes it
    /// was given, and they may hold facts of a loss found since (Q-13287). Those shed keep none.
    fn losses_at(&mut self, losses: u64) {
        if std::mem::replace(&mut self.losses, losses) != losses {
            self.held.clear();
        }
    }

    /// A void: the folds are dropped, since their parameters may predate it; the next evaluation seeds them.
    pub(super) fn clear(&mut self) {
        self.held.clear();
        self.shed.clear();
    }

    /// A registry entry of `series`: its folds are dropped and the next evaluation seeds them afresh (A1.4).
    pub(super) fn registry_changed(&mut self, series: u32) {
        self.held.retain(|(s, _), _| *s != series);
        self.shed.retain(|(s, _)| *s != series);
    }

    /// Keeps only the folds some funnel still reads.
    pub(super) fn retain(&mut self, used: &BTreeSet<(u32, i64)>) {
        self.held.retain(|k, _| used.contains(k));
        self.shed.retain(|k| used.contains(k));
    }

    /// About the bytes the folds hold.
    pub(super) fn bytes(&self) -> usize {
        self.held.values().map(|h| h.fold.bytes()).sum()
    }

    /// The fold holding the most bytes, with its bytes.
    pub(super) fn largest(&self) -> Option<((u32, i64), usize)> {
        self.held
            .iter()
            .map(|(k, h)| (*k, h.fold.bytes()))
            .max_by_key(|(_, b)| *b)
    }

    /// Drops the fold of `key` and reads its window from the source at each evaluation from now on.
    pub(super) fn shed(&mut self, key: (u32, i64)) {
        self.held.remove(&key);
        self.shed.insert(key);
    }

    /// `stats` with the window statistics of these folds and of the gate runs' `(folds, units, bytes)` (Q-9771).
    pub(super) fn stats(
        &self,
        mut stats: DeliveryStats,
        gates: (usize, usize, usize),
    ) -> DeliveryStats {
        let n = |x: usize| u64::try_from(x).unwrap_or(u64::MAX);
        let units: usize = self.held.values().map(|h| h.fold.units_held()).sum();
        stats.window_folds = n(self.held.len().saturating_add(gates.0));
        stats.window_units = n(units.saturating_add(gates.1));
        stats.window_bytes = n(self.bytes().saturating_add(gates.2));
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
        self.folds
            .borrow_mut()
            .touched(f.row.series_id, f.row.t, |sp| self.reading(f, sp));
    }

    /// The funnel window `[now − width, now)` of `series` (spec §6 Windows). An incomplete source answer sets
    /// `incomplete` (in `Src`), a deferred evaluation `deferred` (Q-12926) and, where no tree can end it, `incomplete`
    /// too (Q-12928).
    pub(crate) fn window_value(&self, series: u32, op: &RouteOperator, now: i64) -> WindowValue {
        let (ev, states) = self.window_node(series, op.width, now);
        if ev.deferred {
            // Not from the empty node: a count of it is 0.
            return WindowValue {
                value: None,
                coverage: 0,
            };
        }
        let node = fold::model_node(ev.node, &states);
        let spec = self.view.registry.get(series).map(|s| &s.spec);
        let agg = crate::durable::gates::model_aggregate(op.aggregate, op.state, spec);
        let value = node.aggregate(&agg).and_then(|a| a.to_f64());
        let coverage = i64::try_from(node.coverage).unwrap_or(i64::MAX);
        WindowValue { value, coverage }
    }

    /// Evaluates the held fold of `(series, width)` at `now`, made and seeded by the first evaluation that needs it;
    /// with the names of its states.
    pub(crate) fn window_node(
        &self,
        series: u32,
        width: i64,
        now: i64,
    ) -> (Evaluated, Vec<String>) {
        let key = (series, width);
        if let Some(seat) = &self.tree {
            self.folds.borrow_mut().losses_at(seat.losses());
        }
        let shed = self.folds.borrow().shed.contains(&key);
        let found = self.folds.borrow_mut().held.remove(&key);
        let mut held = match found {
            Some(h) => h,
            None => {
                let sp = self.series_params(series);
                Held {
                    fold: Fold::new(series, sp.params, width).bounded(),
                    sp,
                }
            }
        };
        let facts = Src {
            d: self,
            sp: &held.sp,
        };
        let mut src = TreeSource::new(
            facts,
            self.tree.as_ref(),
            (series, &held.sp.params),
            (now.saturating_sub(width), now),
            self.head,
        );
        let ev = held.fold.node(now, &mut src);
        self.lasting.borrow_mut().evaluated(key, ev.deferred);
        if ev.deferred {
            self.deferred.set(true);
            if !src.has_tree() {
                self.incomplete.set(true);
            }
        }
        let states = held.sp.states.clone();
        let mut folds = self.folds.borrow_mut();
        folds.reopens += u64::from(ev.reopened);
        if !shed {
            folds.held.insert(key, held);
        }
        (ev, states)
    }

    /// The same window folded from one read of its facts; `None` when they could not all be read.
    #[cfg(test)]
    pub(crate) fn window_from_facts(
        &self,
        series: u32,
        width: i64,
        now: i64,
    ) -> Option<kvik_tree::Node> {
        let sp = self.series_params(series);
        let p = &sp.params;
        let start = now.saturating_sub(width);
        let from = p.interval.map_or(start, |_| fold::reach(p, start));
        let s = Src { d: self, sp: &sp }.readings(series, from, i64::MAX);
        s.complete
            .then(|| fold::window(p, s.before.as_ref(), &s.within, start, now, now))
    }

    /// [`Deliverer::window_value`] and whether it left the evaluation unchecked.
    #[cfg(test)]
    pub(crate) fn marked_window_value(
        &self,
        series: u32,
        op: &RouteOperator,
        now: i64,
    ) -> (WindowValue, bool) {
        self.take_doubt();
        let v = self.window_value(series, op, now);
        (v, self.take_doubt().any())
    }

    #[cfg(test)]
    pub(crate) fn tree_seat(&self) -> Option<&crate::durable::wfold_tree::TreeSeat> {
        self.tree.as_ref()
    }

    /// Drops the folds held, as a void does.
    #[cfg(test)]
    pub(crate) fn drop_folds(&mut self) {
        self.folds.get_mut().clear();
    }
}

impl Deliverer {
    /// The gate runs' window folds, units and bytes.
    pub(crate) fn gate_fold_counts(&self) -> (usize, usize, usize) {
        self.consumers
            .values()
            .filter_map(|rt| rt.gates.as_ref())
            .fold((0, 0, 0), |(f, u, b), run| {
                let (rf, ru) = run.core.window_counts();
                (f + rf, u + ru, b + run.core.window_bytes())
            })
    }

    /// Bytes held by every window fold: the funnels' and each gate run's.
    pub(super) fn fold_bytes(&self) -> usize {
        let gates: usize = self
            .consumers
            .values()
            .filter_map(|rt| rt.gates.as_ref())
            .map(|run| run.core.window_bytes())
            .sum();
        self.folds.borrow().bytes() + gates
    }

    /// Keeps `Recent` and the folds within the deliverer's half of `limits.window_memory` (live-54 §3.5, Q-8116):
    /// `Recent` yields first, down to half of it; then the fold with the most bytes, of either set, is shed.
    pub(crate) fn keep_window_budget(&mut self) {
        let total = self.window_budget;
        let floor = total / 2;
        loop {
            let folds = self.fold_bytes();
            self.recent
                .set_budget(floor.max(total.saturating_sub(folds)));
            if self.recent.bytes().saturating_add(folds) <= total || !self.shed_largest() {
                return;
            }
        }
    }

    /// Sheds the largest fold held, of the funnels or of any gate run; false when none holds a byte.
    pub(crate) fn shed_largest(&mut self) -> bool {
        let funnel = self.folds.borrow().largest();
        let gate = self
            .consumers
            .iter()
            .filter_map(|(n, rt)| Some((n, rt.gates.as_ref()?.core.largest_window()?)))
            .max_by_key(|(_, (_, b))| *b)
            .map(|(n, (k, b))| (n.clone(), k, b));
        match (funnel, gate) {
            (Some((k, fb)), g) if g.as_ref().is_none_or(|(_, _, gb)| fb >= *gb) && fb > 0 => {
                self.folds.get_mut().shed(k);
            }
            (_, Some((n, k, gb))) if gb > 0 => {
                if let Some(run) = self.consumers.get_mut(&n).and_then(|rt| rt.gates.as_mut()) {
                    run.core.shed_window(k);
                }
            }
            _ => return false,
        }
        self.window_shed += 1;
        true
    }
}
