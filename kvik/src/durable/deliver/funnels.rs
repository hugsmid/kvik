//! Condition funnels (`spec.md` §6 Conditions, Cadence, Restart and resume): runners of the reference model's
//! conditions fed with the live state of roadmap 5.4, evaluated on each taken batch whose series they watch and on
//! their timers, and the condition deliveries they emit.

use std::collections::{BTreeMap, BTreeSet};

use kvik_log::entries::RouteCondition;
use kvik_log::facts::Value as LogValue;
use kvik_log::writer::Position as LogPos;
use kvik_model::condition::{ConditionState as MState, ResumeHistory, Runner};

use super::doubt::Doubt;
use super::folds::WindowValue;
use super::{Ctx, Deliverer, Pend, next};
use crate::consume::TriggerCause;
use crate::durable::index::Stored;
use crate::durable::routing::{FunnelRec, model_condition, numeric};
use crate::durable::windows::{live_with, may_be_live, params};
use crate::read::Live;
use crate::series::Timing;
use crate::types::SeriesId;

fn number(s: &Stored) -> Option<f64> {
    match s.row.value {
        LogValue::F64(bits) => Some(f64::from_bits(bits)),
        _ => None,
    }
}

impl Deliverer {
    /// Creates a runner for each condition funnel in force that has none and drops those of funnels no longer in
    /// force. A consumer resuming gets its runners with its resync.
    pub(super) fn sync_runners(&mut self, name: &str, mono: i64) {
        let Some(rt) = self.consumers.get_mut(name) else {
            return;
        };
        if rt.resume.is_some() || rt.dormant {
            return;
        }
        let funnels: BTreeMap<u32, &FunnelRec> = self.view.funnels(name).collect();
        rt.runners.retain(|f, _| funnels.contains_key(f));
        rt.emitted.retain(|f, _| funnels.contains_key(f));
        rt.evaluated.retain(|f, _| funnels.contains_key(f));
        let gone: Vec<u32> = rt.skipped.keys().copied().collect();
        for f in gone.into_iter().filter(|f| !funnels.contains_key(f)) {
            self.stats.transitions_not_delivered += rt.settle_skipped(f, None);
        }
        for (id, f) in funnels {
            if let (Some(c), Some(s)) = (&f.condition, f.condition_series())
                && !rt.runners.contains_key(&id)
            {
                let r = Runner::new(model_condition(c, &self.view.registry, s), mono);
                rt.emitted.insert(id, r.state());
                rt.runners.insert(id, r);
            }
        }
        self.sync_folds();
    }

    /// Gives the running stale-for conditions over series `s` the staleness limit in force, which a parameter change
    /// moved (spec §2.1, §6 Conditions).
    pub(super) fn refresh_staleness(&mut self, s: u32) {
        for (name, rt) in &mut self.consumers {
            for (id, f) in self.view.funnels(name) {
                if f.condition_series() == Some(s)
                    && let Some(c) = &f.condition
                    && let Some(r) = rt.runners.get_mut(&id)
                {
                    r.cond = model_condition(c, &self.view.registry, s);
                }
            }
        }
    }

    /// Drops the folds no runner of an attached consumer reads (D3).
    pub(super) fn sync_folds(&self) {
        let mut used = BTreeSet::new();
        for (name, rt) in &self.consumers {
            if !rt.attached || rt.dormant || rt.resume.is_some() {
                continue;
            }
            for (id, f) in self.view.funnels(name) {
                if let (Some(op), Some(s), true) = (
                    f.operator,
                    f.condition_series(),
                    rt.runners.contains_key(&id),
                ) {
                    used.insert((s, op.width));
                }
            }
        }
        self.folds.borrow_mut().retain(&used);
        self.lasting.borrow_mut().retain(&used);
    }

    /// The live-state fact of a series at `now` (`spec.md` §2.3): the current fact with the greatest `t ≤ now` that
    /// is not bad quality (for an observed interval series, `t + d ≤ now`); a forecast series has none.
    pub(super) fn live_fact(&self, s: u32, now: i64) -> Option<Stored> {
        let series = self.view.registry.get(s)?;
        let p = params(&series.def);
        if series.spec.timing == Timing::Forecast {
            return None;
        }
        let mut found = None;
        self.back(s, now, &mut |f| {
            if may_be_live(series, &p, f, now) {
                found = Some(f.clone());
                false
            } else {
                true
            }
        });
        found
    }

    /// The value a condition sees now: its operator's window ending at `now`, or without one the live-state value of
    /// its series (`spec.md` §2.3, §6), for a numeric series.
    pub(super) fn value_of(
        &self,
        f: &FunnelRec,
        s: u32,
        now: i64,
    ) -> (Option<f64>, Option<WindowValue>) {
        if let Some(op) = &f.operator {
            let w = self.window_value(s, op, now);
            return (w.value, Some(w));
        }
        if !numeric(&self.view.registry, s) {
            return (None, None);
        }
        (self.live_fact(s, now).as_ref().and_then(number), None)
    }

    /// For a stale-for condition over a scheduled series, `now − t` of its live-state fact (`None` without one).
    pub(super) fn scheduled_since(
        &self,
        c: &RouteCondition,
        s: u32,
        now: i64,
    ) -> Option<Option<i64>> {
        let scheduled = self
            .view
            .registry
            .get(s)
            .is_some_and(|x| x.spec.timing == Timing::Scheduled);
        (scheduled && matches!(c, RouteCondition::StaleFor { .. }))
            .then(|| self.live_fact(s, now).map(|x| now.saturating_sub(x.row.t)))
    }

    /// Whether a funnel's live-state value may have changed since `since` without a new fact: a fact of its series
    /// that was not yet in force then (a future fact, a scheduled value, an observed interval not yet ended).
    fn may_mature(&self, s: u32, since: i64) -> bool {
        let Some(series) = self.view.registry.get(s) else {
            return false;
        };
        let length = match (&series.spec.timing, &series.def.interval) {
            (Timing::Observed, Some(kvik_log::entries::IntervalLength::Fixed { length, .. })) => {
                *length
            }
            _ => 0,
        };
        let mut latest = None;
        self.back(s, i64::MAX, &mut |f| {
            latest = Some(f.row.t);
            false
        });
        latest.is_some_and(|t| t.saturating_add(length) > since)
    }

    /// What a resume rebuilds of a condition's past (`spec.md` §6 Restart and resume), as the reference model does.
    pub(super) fn resume_history(
        &self,
        c: &RouteCondition,
        s: u32,
        ctx: &Ctx<'_>,
    ) -> ResumeHistory {
        let mut h = ResumeHistory::default();
        match c {
            RouteCondition::HeldFor { above, .. } => {
                let mut start = None;
                self.back(s, ctx.now, &mut |f| {
                    if f.row.quality == kvik_log::facts::Quality::Bad || f.no_value() {
                        return true;
                    }
                    if number(f).is_some_and(|v| v > *above) {
                        start = Some(f.row.t);
                        true
                    } else {
                        false
                    }
                });
                h.above_for = start.map_or(0, |t| ctx.now.saturating_sub(t));
            }
            RouteCondition::StaleFor { .. } => {
                h.since_arrival = self.last_arrival_of(s, ctx).map(|r| (ctx.wall - r).max(0));
            }
            RouteCondition::Threshold { .. } | RouteCondition::OnChange { .. } => {}
        }
        h
    }

    /// Live state (`spec.md` §2.3, §5.4) of a series for a resync.
    pub(super) fn live_of(&self, s: u32, ctx: &Ctx<'_>) -> Live {
        let Some(series) = self.view.registry.get(s) else {
            return Live::None;
        };
        match self.live_fact(s, ctx.now) {
            Some(f) => live_with(&params(&series.def), ctx.clocks, SeriesId(s), &f, ctx.now),
            None => Live::None,
        }
    }

    /// Evaluates a consumer's condition funnels: on a taken batch, those whose series has a fact fed in it; on the
    /// timer, those whose timer is due (held for, stale for, or a value that may have come into force since the
    /// funnel was last evaluated), which is every evaluation that can change a state. Replayed facts never reach a
    /// condition (`spec.md` §4 Replay).
    ///
    /// The runners are those of the condition funnels in force: every change of the funnels (a routing entry taken, a
    /// take, a resync, and a void before the next evaluation) syncs them, so a consumer without one has nothing to
    /// evaluate.
    pub(super) fn evaluate(&mut self, name: &str, batch: Option<&[u32]>, ctx: &Ctx<'_>) {
        if let Some(rt) = self.consumers.get_mut(name)
            && std::mem::take(&mut rt.stale_runners)
        {
            self.sync_runners(name, ctx.mono);
        }
        let evaluated = match self.consumers.get(name) {
            Some(rt) if rt.resume.is_none() && !rt.dormant && !rt.runners.is_empty() => {
                &rt.evaluated
            }
            _ => return,
        };
        let mut work = Vec::new();
        for (id, f) in self.view.funnels(name) {
            let (Some(c), Some(s)) = (&f.condition, f.condition_series()) else {
                continue;
            };
            let arrived = batch.map(|b| b.contains(&s));
            match arrived {
                Some(false) => continue,
                None => {
                    // A window moves with `now`: every tick (§6 Cadence).
                    let timed = f.operator.is_some()
                        || matches!(
                            c,
                            RouteCondition::HeldFor { .. } | RouteCondition::StaleFor { .. }
                        );
                    let since = evaluated.get(&id).copied().unwrap_or(i64::MIN);
                    if !timed && !self.may_mature(s, since) {
                        continue;
                    }
                }
                Some(true) => {}
            }
            self.take_doubt();
            let (value, window) = self.value_of(f, s, ctx.now);
            let scheduled = self.scheduled_since(c, s, ctx.now);
            work.push((id, arrived, value, window, scheduled, self.take_doubt()));
        }
        let cause = if batch.is_some() {
            TriggerCause::Fact
        } else {
            TriggerCause::Timer
        };
        for (id, arrived, value, window, scheduled, doubt) in work {
            // Counted whether or not it emits: one that would have fired with the missing facts emits nothing.
            self.doubted.evaluation(doubt);
            let Some(rt) = self.consumers.get_mut(name) else {
                continue;
            };
            rt.evaluated.insert(id, ctx.now);
            let Some(runner) = rt.runners.get_mut(&id) else {
                continue;
            };
            let mut events = Vec::new();
            if let Some(since) = scheduled {
                events.extend(runner.on_scheduled(since));
            } else {
                if arrived == Some(true) {
                    events.extend(runner.on_arrival(ctx.mono));
                }
                events.extend(runner.on_value(ctx.mono, value));
                if batch.is_none() {
                    events.extend(runner.on_tick(ctx.mono));
                }
            }
            for e in events {
                self.emit_trigger(name, id, e.state(), cause, doubt, window);
            }
        }
    }

    /// Queues a condition delivery with the funnel's next sequence and the last position taken. A consumer that
    /// is behind is not sent it; a full queue switches it to catch-up (`spec.md` §4 Overflow). Either is counted
    /// ([`super::skipped`]).
    pub(super) fn emit_trigger(
        &mut self,
        name: &str,
        funnel: u32,
        state: MState,
        cause: TriggerCause,
        doubt: Doubt,
        window: Option<WindowValue>,
    ) {
        let head = self.head;
        let incarnation = self
            .view
            .funnels(name)
            .find(|(id, _)| *id == funnel)
            .map_or(LogPos::default(), |(_, f)| f.incarnation);
        let Some(rt) = self.consumers.get_mut(name) else {
            return;
        };
        if rt.behind.is_some() {
            self.stats.transitions_not_delivered += rt.skip(funnel, state, cause);
            return;
        }
        if rt.queue.len() >= self.capacity {
            rt.behind = Some(next(head));
            self.stats.transitions_not_delivered += rt.skip(funnel, state, cause);
            return;
        }
        self.stats.transitions_not_delivered += rt.settle_skipped(funnel, Some(&state));
        let seq = self
            .sequences
            .entry((name.to_string(), funnel))
            .or_insert(0);
        *seq += 1;
        rt.queue.push_back(Pend::Trigger {
            funnel,
            incarnation,
            sequence: *seq,
            state: state.clone(),
            cause,
            position: head,
            unchecked: doubt.any(),
            window,
        });
        self.doubted.delivery(doubt);
        rt.emitted.insert(funnel, state);
        self.changed(name);
    }

    /// Runs the timers of every condition funnel that is due (`spec.md` §4 Timers, §6 Cadence).
    pub(crate) fn tick(&mut self, ctx: &Ctx<'_>) {
        self.ticked = true;
        self.ticked_at = self.ticked_at.max(ctx.stamp());
        // Every poll ticks: only consumers with something to evaluate are visited.
        let names: Vec<String> = self
            .consumers
            .iter()
            .filter(|(_, rt)| rt.stale_runners || !rt.runners.is_empty())
            .map(|(n, _)| n.clone())
            .collect();
        for n in names {
            self.evaluate(&n, None, ctx);
        }
    }
}

#[cfg(test)]
mod tests;
