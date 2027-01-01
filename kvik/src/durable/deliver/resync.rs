//! Resyncs and reading behind (`spec.md` §4 Resync, Overflow, §6 Restart and resume): the resync that ends a resume
//! or marks a reset point, catch-up from the log with the routes in force at each position, and handing deliveries
//! out.

use std::collections::BTreeMap;
use std::time::Instant;

use kvik_log::writer::Position as LogPos;
use kvik_model::condition::{ConditionState as MState, Runner};

use super::catch_read::{Job, ReadBack, just_failed};
use super::confirm::{state_in, state_out};
use super::doubt::Doubt;
use super::gate_history::log_pos;
use super::gates::{GatePoint, transition_delivery};
use super::intake::Catch;
use super::recent::Unread;
use super::{Ctx, Deliverer, FState, Out, Pend, Rec, next};
use crate::backend::Error;
use crate::consume::{
    Delivery, DeliveryFlags, DeliveryId, DeliveryKind, FunnelId, FunnelState, RESYNC_PART_FUNNELS,
    ResyncCause, ResyncPart, Trigger, TriggerCause,
};
use crate::durable::index::{fact_out, pos};
use crate::durable::routing::{View, model_condition};
use crate::time::Timestamp;

impl Pend {
    /// A reset point's resync; its gate states are taken as it is handed out.
    pub(super) fn reset_point(forget_above: LogPos, position: LogPos) -> Pend {
        Pend::Resync {
            cause: ResyncCause::ResetPoint,
            forget_above: Some(forget_above),
            position,
            funnels: Vec::new(),
            gates: Vec::new(),
            gate_frontier: None,
            reset: true,
            unchecked: false,
        }
    }
}

/// What a poll comes to.
#[derive(Debug)]
pub(crate) enum Polled {
    Ready(Delivery),
    Nothing,
    /// The log is to be read first ([`Hub::read_back`](super::Hub::read_back)).
    Read(Job),
}

impl Deliverer {
    /// Queues a resync at `position` with the state now of every funnel in force (`spec.md` §4 Resync, §6 Restart
    /// and resume): conditions are rebuilt as of now from the latch; a state that differs from it, or with no
    /// latch, is a transition. `reset`: it carries a reset point's `forget_above`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn issue_resync(
        &mut self,
        name: &str,
        cause: ResyncCause,
        forget_above: Option<LogPos>,
        position: LogPos,
        reset: bool,
        ctx: &Ctx<'_>,
    ) {
        let mut states = Vec::new();
        let mut runners = BTreeMap::new();
        let mut emitted = BTreeMap::new();
        let mut doubt = Doubt::default();
        self.take_doubt();
        let latches = self
            .consumers
            .get(name)
            .map(|rt| rt.latches.clone())
            .unwrap_or_default();
        for (id, f) in self.view.funnels(name) {
            let live = self
                .view
                .selected(name, id, f)
                .into_iter()
                .map(|s| (s, self.live_of(s, ctx)))
                .collect();
            let condition = match (&f.condition, f.condition_series()) {
                (Some(c), Some(s)) => {
                    let cond = model_condition(c, &self.view.registry, s);
                    let latch = latches
                        .get(&id)
                        .filter(|l| l.incarnation == f.incarnation)
                        .map(|l| state_in(l.state));
                    let history = self.resume_history(c, s, ctx);
                    let mut value = self.value_of(f, s, ctx.now).0;
                    if self.deferred.replace(false) {
                        doubt.deferred = true;
                        // Not known, which is not "no value": on change goes on from its latch, as a threshold does
                        // without a value (Q-12929).
                        if let Some(MState::Value(latched)) = &latch {
                            value = *latched;
                        }
                    }
                    let mut runner =
                        Runner::resume(cond.clone(), ctx.mono, value, latch.as_ref(), history);
                    if let Some(since) = self.scheduled_since(c, s, ctx.now) {
                        runner.on_scheduled(since);
                    }
                    let state = runner.state();
                    let transition = cond.is_transition(&state, latch.as_ref());
                    runners.insert(id, runner);
                    emitted.insert(id, state.clone());
                    Some((state, transition))
                }
                _ => None,
            };
            states.push(FState {
                funnel: id,
                incarnation: f.incarnation,
                live,
                condition,
            });
        }
        doubt.incomplete = self.take_doubt().incomplete;
        let Some(rt) = self.consumers.get_mut(name) else {
            return;
        };
        rt.queue.push_back(Pend::Resync {
            cause,
            forget_above,
            position,
            funnels: states,
            gates: Vec::new(),
            gate_frontier: None,
            reset,
            unchecked: doubt.any(),
        });
        self.doubted.delivery(doubt);
        self.gate_resynced(name);
        let rt = self.consumers.get_mut(name).expect("looked up above");
        rt.evaluated = runners.keys().map(|id| (*id, ctx.now)).collect();
        self.stats.transitions_not_delivered += rt.settle_resync(&emitted);
        rt.runners = runners;
        rt.emitted = emitted;
        rt.resume = None;
        self.changed(name);
    }

    /// The routes and registry as of the position before `at`, built from the entries before it.
    pub(super) fn view_before(&self, at: LogPos) -> View {
        let mut v = View::default();
        for (p, e) in self.entries.range(..at) {
            v.apply(*p, e);
        }
        v
    }

    /// Reads the log for a consumer that is behind into its queue, as far as its queue allows: replayed facts with
    /// the routes in force at each position, a resync at each reset point (consecutive ones with nothing routed
    /// between them as one), the resync that ends a resume, and back to live at the last position taken. Returns the
    /// read of the log it needs to go on, made with the deliverer free and given to the next call as `read`; none for
    /// one that `waits` while its last read has just failed.
    pub(super) fn catch_up(
        &mut self,
        name: &str,
        mut read: Option<ReadBack>,
        waits: bool,
        ctx: &Ctx<'_>,
    ) -> Option<Job> {
        loop {
            let rt = self.consumers.get(name)?;
            let mut at = rt.behind?;
            if rt.paused || rt.dormant || rt.owed.is_some_and(|t| ctx.mono < t) {
                return None;
            }
            let limit = rt.resume.map_or(self.head, |stop| stop.min(self.head));
            let queued = rt.queue.len();
            let failed = rt.read_failed;
            let side = match self.records_from(name, at, queued, read.take()) {
                Ok(Catch::Held) => None,
                Ok(Catch::Side(s)) => Some(s),
                Ok(Catch::Wait) => return None,
                Ok(Catch::Read(_)) if waits && just_failed(failed) => return None,
                Ok(Catch::Read(job)) => return Some(job),
                Err(Unread::Failed(_)) => {
                    let rt = self.consumers.get_mut(name).expect("looked up above");
                    rt.read_failed = Some(Instant::now());
                    return None;
                }
                Err(Unread::Below) => {
                    self.behind_log(name, ctx);
                    return None;
                }
                Err(Unread::Owed { last, found_at }) => {
                    if self.wait_over(last, found_at, ctx) {
                        self.behind_log(name, ctx);
                    } else {
                        self.wait_at_hole(name, ctx);
                    }
                    return None;
                }
            };
            let rt = self.consumers.get_mut(name).expect("looked up above");
            (rt.read_failed, rt.owed) = (None, None);
            let mut view = match rt.view.take() {
                Some((p, v)) if p == at => v,
                _ => self.view_before(at),
            };
            let reach = side.as_ref().map_or(limit, |(_, last)| (*last).min(limit));
            let mut paused = false;
            while at <= reach {
                let held = side.as_ref().map_or(&self.items, |(m, _)| m);
                let a = held
                    .range(at..=reach)
                    .find(|(_, r)| !matches!(r, Rec::End(_)))
                    .map(|(p, _)| *p);
                let b = self.resets.range(at..=reach).next().map(|(p, _)| *p);
                let Some(p) = a.into_iter().chain(b).min() else {
                    break;
                };
                self.gate_flush(name, Some(p), true);
                let rt = self.consumers.get_mut(name).expect("looked up above");
                if rt.queue.len() >= self.capacity {
                    paused = true;
                    break;
                }
                if let Some(fa) = self.resets.get(&p).copied() {
                    match rt.queue.back_mut() {
                        Some(Pend::Resync {
                            cause: ResyncCause::ResetPoint,
                            forget_above: Some(f),
                            position,
                            ..
                        }) if rt.reset_open => {
                            *f = (*f).min(fa);
                            *position = (*position).max(p);
                        }
                        _ => {
                            rt.queue.push_back(Pend::reset_point(fa, p));
                            rt.reset_open = true;
                        }
                    }
                }
                // A fact here is the last of the lost range the reset point ends, held in memory or in a file that is
                // back: passed over, for a wait here would queue the reset point again (Q-13991).
                let ends_lost = self.resets.contains_key(&p);
                match side.as_ref().map_or(&self.items, |(m, _)| m).get(&p) {
                    Some(Rec::Entry(e)) => view.apply(p, e),
                    Some(Rec::Fact(f))
                        if view.routed(name, f.stored.row.series_id) && !ends_lost =>
                    {
                        if rt.reset_open {
                            // Nothing further until the reset point's resync is confirmed.
                            rt.paused = true;
                            paused = true;
                            break;
                        }
                        rt.queue.push_back(Pend::Fact {
                            rec: f.clone(),
                            replayed: true,
                        });
                    }
                    _ => {}
                }
                self.gate_flush(name, Some(p), false);
                at = next(p);
            }
            self.keep_side(name, at, side);
            let rt = self.consumers.get_mut(name).expect("looked up above");
            if paused {
                rt.behind = Some(at);
                rt.view = Some((at, view));
                return None;
            }
            if reach < limit {
                at = at.max(next(reach));
                rt.behind = Some(at);
                rt.view = Some((at, view));
                continue;
            }
            at = at.max(next(limit));
            rt.behind = Some(at);
            rt.view = Some((at, view));
            // What lies between is neither held nor known lost (Q-13249).
            if rt.resume.is_some_and(|stop| self.head < stop) {
                return None;
            }
            // A lost range that the resume would end inside of is told before its resync, not after (Q-13993).
            if let Some(stop) = rt.resume
                && let Some((&end, above)) = self.resets.range(next(stop)..).next()
                && *above < stop
                && end <= self.head
            {
                rt.resume = Some(end);
                continue;
            }
            if let Some(stop) = rt.resume {
                // A reset point at the last position is the same delivery as the resync that ends the resume, whose
                // confirmation then records the reset point in the cursor file.
                let mut forget = None;
                if rt.reset_open {
                    match rt.queue.back() {
                        Some(Pend::Resync {
                            cause: ResyncCause::ResetPoint,
                            forget_above,
                            position,
                            ..
                        }) if *position == stop => {
                            forget = *forget_above;
                            rt.queue.pop_back();
                            rt.reset_open = false;
                        }
                        _ => {
                            rt.paused = true;
                            return None;
                        }
                    }
                }
                self.gate_flush(name, Some(stop), false);
                // Made up once the queue has room for it, with the state then (Q-13325). A reset point's had its own.
                let rt = self.consumers.get_mut(name).expect("looked up above");
                if forget.is_none() && rt.queue.len() >= self.capacity {
                    return None;
                }
                self.issue_resync(
                    name,
                    ResyncCause::Resume,
                    forget,
                    stop,
                    forget.is_some(),
                    ctx,
                );
                continue;
            }
            if rt.reset_open {
                rt.paused = true;
                return None;
            }
            rt.behind = None;
            rt.view = None;
            if self.gate_reattach(name) {
                let at = self.head;
                self.issue_resync(name, ResyncCause::Resume, None, at, false, ctx);
            }
            self.reattach(name, ctx);
            return None;
        }
    }

    /// A consumer whose position only the compacted files hold, or that waited long enough at a hole (Q-13016,
    /// Q-13017): a resync at the head with the state now, never a replay from a later position (X-7).
    fn behind_log(&mut self, name: &str, ctx: &Ctx<'_>) {
        let Some(rt) = self.consumers.get_mut(name) else {
            return;
        };
        // A reset point the consumer has not passed still withdraws what it holds above K (spec §4 Resync, Q-10448).
        let forget = rt
            .behind
            .and_then(|b| self.resets.range(b..).map(|(_, f)| *f).min());
        rt.passes_from = rt.behind.take();
        rt.owed = None;
        rt.view = None;
        rt.reset_open = false;
        let at = self.head;
        self.gate_flush(name, Some(at), false);
        self.issue_resync(
            name,
            ResyncCause::CursorBehindLog,
            forget,
            at,
            forget.is_some(),
            ctx,
        );
    }

    /// On re-attaching to live after catch-up, a condition whose state differs from the last state emitted is sent.
    /// A windowed funnel's trigger carries the node's value and coverage at this instant (A1.5 S7, Q-9631).
    fn reattach(&mut self, name: &str, ctx: &Ctx<'_>) {
        let Some(rt) = self.consumers.get_mut(name) else {
            return;
        };
        for (id, r) in &rt.runners {
            if rt.emitted.get(id) == Some(&r.state()) && rt.skipped.remove(id).is_some() {
                self.stats.transitions_not_delivered += 1;
            }
        }
        let changed: Vec<(u32, MState)> = rt
            .runners
            .iter()
            .filter(|(id, r)| rt.emitted.get(id) != Some(&r.state()))
            .map(|(id, r)| (*id, r.state()))
            .collect();
        for (id, state) in changed {
            self.take_doubt();
            let window = self
                .view
                .funnels(name)
                .find(|(i, _)| *i == id)
                .and_then(|(_, f)| self.value_of(f, f.condition_series()?, ctx.now).1);
            let doubt = self.take_doubt();
            self.emit_trigger(name, id, state, TriggerCause::Reattach, doubt, window);
        }
    }

    /// The next delivery for a bound consumer, if one is ready: the next part of a resync being handed out, else,
    /// unless a resync awaits confirmation, the next from its queue after running timers and catch-up. `read` is the
    /// read the last call asked for; `waits`, whether the caller waits to be woken rather than asking again itself.
    pub(crate) fn poll(
        &mut self,
        name: &str,
        read: Option<ReadBack>,
        waits: bool,
        ctx: &Ctx<'_>,
    ) -> Result<Polled, Error> {
        self.bound(name)?;
        if let Some(d) = self.hand_out(name) {
            return Ok(Polled::Ready(d));
        }
        // Nothing further while a resync awaits confirmation or its cursor file, nor while as many deliveries as the
        // queue holds are handed out and not confirmed.
        let rt = &self.consumers[name];
        if rt.gate.is_some() || rt.closing.is_some() || rt.unconfirmed.len() >= self.capacity {
            return Ok(Polled::Nothing);
        }
        if read.is_none() {
            self.tick(ctx);
        }
        if self.gate_attaching(name) {
            return Ok(Polled::Nothing);
        }
        if let Some(job) = self.catch_up(name, read, waits, ctx) {
            return Ok(Polled::Read(job));
        }
        if self.gate_withholds(name) {
            return Ok(Polled::Nothing);
        }
        let Some(mut p) = self
            .consumers
            .get_mut(name)
            .and_then(|rt| rt.queue.pop_front())
        else {
            return Ok(Polled::Nothing);
        };
        // Gate states are those now, as the resync is handed out (spec §6 Gates, Resume).
        if let Pend::Resync {
            gates,
            gate_frontier,
            position,
            ..
        } = &mut p
        {
            (*gates, *gate_frontier) = self.gate_resync(name, *position);
        }
        let parts = self.deliveries(name, p, ctx);
        let rt = self.consumers.get_mut(name).expect("bound above");
        rt.parts.extend(parts);
        Ok(self.hand_out(name).map_or(Polled::Nothing, Polled::Ready))
    }

    pub(super) fn hand_out(&mut self, name: &str) -> Option<Delivery> {
        let rt = self.consumers.get_mut(name)?;
        let (d, out) = rt.parts.pop_front()?;
        if let DeliveryKind::Resync(p) = &d.kind
            && p.last
        {
            rt.gate = Some(p.part);
        }
        rt.unconfirmed.push(out);
        Some(d)
    }

    pub(super) fn deliveries(&self, name: &str, p: Pend, ctx: &Ctx<'_>) -> Vec<(Delivery, Out)> {
        let delivered_at = Timestamp(ctx.now);
        match p {
            Pend::Transition { t, replayed } => {
                let tr = transition_delivery(self, name, &t);
                let id = DeliveryId::Transition(tr.id);
                vec![(
                    Delivery {
                        id,
                        position: tr.id.at,
                        kind: DeliveryKind::Transition(tr),
                        flags: DeliveryFlags {
                            replayed,
                            ..DeliveryFlags::default()
                        },
                        delivered_at,
                    },
                    Out {
                        id,
                        position: log_pos(t.id.at),
                        latches: Vec::new(),
                        forced: false,
                        reset: false,
                        gate: Some(GatePoint::Transition(t.id)),
                    },
                )]
            }
            Pend::Fact { rec, replayed } => {
                let unchecked = rec.unchecked;
                let position = rec.stored.position;
                let id = DeliveryId::Fact(pos(position));
                vec![(
                    Delivery {
                        id,
                        position: pos(position),
                        kind: DeliveryKind::Fact(fact_out(&rec.stored)),
                        flags: DeliveryFlags {
                            replayed,
                            future: rec.stored.row.flags.future,
                            outranked: rec.outranked,
                            unchecked,
                            ..DeliveryFlags::default()
                        },
                        delivered_at,
                    },
                    Out {
                        id,
                        position,
                        latches: Vec::new(),
                        forced: false,
                        reset: false,
                        gate: None,
                    },
                )]
            }
            Pend::Trigger {
                funnel,
                incarnation,
                sequence,
                state,
                cause,
                position,
                unchecked,
                window,
            } => {
                let id = DeliveryId::Condition {
                    funnel: FunnelId(funnel),
                    sequence,
                };
                vec![(
                    Delivery {
                        id,
                        position: pos(position),
                        kind: DeliveryKind::Trigger(Trigger {
                            funnel: FunnelId(funnel),
                            state: state_out(&state),
                            value: window.and_then(|w| w.value),
                            coverage: window
                                .map(|w| crate::backend::convert::dur(i128::from(w.coverage))),
                            cause,
                        }),
                        flags: DeliveryFlags {
                            unchecked,
                            ..DeliveryFlags::default()
                        },
                        delivered_at,
                    },
                    Out {
                        id,
                        position,
                        latches: vec![(funnel, incarnation, state)],
                        forced: false,
                        reset: false,
                        gate: None,
                    },
                )]
            }
            Pend::Resync {
                cause,
                forget_above,
                position,
                funnels,
                gates,
                gate_frontier,
                reset,
                unchecked,
            } => {
                let latches: Vec<(u32, LogPos, MState)> = funnels
                    .iter()
                    .filter_map(|f| {
                        f.condition
                            .as_ref()
                            .map(|(s, _)| (f.funnel, f.incarnation, s.clone()))
                    })
                    .collect();
                let states: Vec<FunnelState> = funnels
                    .into_iter()
                    .flat_map(|f| {
                        let condition = f.condition.as_ref().map(|(s, _)| state_out(s));
                        let transition = f.condition.as_ref().is_some_and(|(_, t)| *t);
                        let funnel = FunnelId(f.funnel);
                        f.live.into_iter().map(move |(s, live)| FunnelState {
                            funnel,
                            series: crate::types::SeriesId(s),
                            live,
                            condition: condition.clone(),
                            transition,
                        })
                    })
                    .collect();
                let mut funnel_parts = states.chunks(RESYNC_PART_FUNNELS);
                let mut gate_parts = gates.chunks(RESYNC_PART_FUNNELS);
                let n = funnel_parts.len().max(gate_parts.len()).max(1);
                let changed = match (cause, self.restored) {
                    (ResyncCause::GenerationChanged, Some((from, to))) => {
                        Some(generation_changed(from, to, position, delivered_at))
                    }
                    _ => None,
                };
                changed
                    .into_iter()
                    .chain((0..n).map(|k| {
                        let funnels = funnel_parts.next().map_or_else(Vec::new, <[_]>::to_vec);
                        let gates = gate_parts.next().map_or_else(Vec::new, <[_]>::to_vec);
                        let part = u32::try_from(k + 1).unwrap_or(u32::MAX);
                        let last = k + 1 == n;
                        let id = DeliveryId::Resync { part };
                        (
                            Delivery {
                                id,
                                position: pos(position),
                                kind: DeliveryKind::Resync(ResyncPart {
                                    cause,
                                    forget_above: forget_above.map(pos),
                                    part,
                                    last,
                                    funnels,
                                    gates,
                                }),
                                flags: DeliveryFlags {
                                    unchecked,
                                    ..DeliveryFlags::default()
                                },
                                delivered_at,
                            },
                            Out {
                                id,
                                position,
                                latches: if last { latches.clone() } else { Vec::new() },
                                forced: last && forget_above.is_some(),
                                reset: last && reset,
                                gate: if last {
                                    gate_frontier.map(GatePoint::Frontier)
                                } else {
                                    None
                                },
                            },
                        )
                    }))
                    .collect()
            }
        }
    }
}

/// The `generation_changed` delivery before a restored generation's first resync (spec §8 Restore step 2).
fn generation_changed(
    from: u32,
    to: u32,
    position: LogPos,
    delivered_at: Timestamp,
) -> (Delivery, Out) {
    let id = DeliveryId::GenerationChanged;
    (
        Delivery {
            id,
            position: pos(position),
            kind: DeliveryKind::GenerationChanged { from, to },
            flags: DeliveryFlags::default(),
            delivered_at,
        },
        Out {
            id,
            position,
            latches: Vec::new(),
            forced: false,
            reset: false,
            gate: None,
        },
    )
}

#[cfg(test)]
mod tests;
