//! Gates in the deliverer (spec §6 Gates; cond2 design §4): one [`GateRun`] per consumer taken in this run, fed every
//! item of every batch taken, with timers fired under the writer's commit floor. The cursor file holds the gate cursor
//! and a checkpoint; the first take in a run replays from them ([`super::gate_resume`]).

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use kvik_log::entries::{RouteOp, Routing};
use kvik_log::writer::Position as LogPos;
use kvik_model::gate::{ConditionId, Transition as MTransition, TransitionId};
use kvik_model::types::{Nanos, SeriesId};

use super::gate_history::{LogHistory, core_pos, log_pos};
use super::{Ctx, Deliverer, Pend, next};
use crate::backend::gates::{id_out, state_out, transition_out};
use crate::durable::gates::core_gate;
use crate::gate::{GateId, GateInstanceState};
use crate::gates::{Body, Core, Frontier, Item, Snapshot};

type Key = (ConditionId, SeriesId);

/// A gate item with its position and its batch's commit time.
pub(super) type Row = (LogPos, Nanos, Item);

/// Where a transition goes among what is queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Placed {
    /// It was judged as the head reached it: nothing queued is above it.
    Last,
    /// It was judged after the head passed it (Q-13449).
    ById,
}

/// The gate cursor (spec §6 Gates, Resume): a transition's id, or the frontier of a resync.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum GatePoint {
    Transition(TransitionId),
    Frontier(Frontier),
}

/// One consumer's gates as this process judges them (cond2 design §3.1).
#[derive(Debug)]
pub(super) struct GateRun {
    pub(super) core: Core,
    /// Queued or handed out and not confirmed, in id order.
    pub(super) outstanding: VecDeque<MTransition>,
    /// The core at or before the judgement of the oldest transition judged and not confirmed, queued, deferred or
    /// dropped (G5): the checkpoint while there is one.
    pub(super) held: Option<Snapshot>,
    /// Taken while nothing is unconfirmed, before a judgement; becomes `held` at the next transition judged.
    pub(super) pre: Option<Snapshot>,
    /// The gate cursor.
    pub(super) confirmed: Option<GatePoint>,
    /// Judged while the consumer is behind; queued as its catch-up passes their positions, `true` if replayed.
    pub(super) deferred: VecDeque<(MTransition, bool)>,
    /// `deferred` was full: judging, queuing nothing, until a resync carries the states (design §4.3 Overflow;
    /// Q-2002).
    pub(super) quiet: bool,
    /// The highest transition dropped while quiet and not yet covered by the gate cursor: the checkpoint stays before
    /// it until the resync ending the catch-up is confirmed (Q-1396, Q-2270).
    pub(super) dropped: Option<TransitionId>,
    /// The id each reseeded instance was set by: while its `set_by` is still that id it reports none (Q-1392), and
    /// a checkpoint flags it (Q-2160). Never pruned: a reseed id names the frontier it started at, so no later
    /// transition has it, and the held snapshot may be older than the core.
    pub(super) reseeded: BTreeMap<Key, TransitionId>,
    /// Every gate watched in this run, by id: a transition queued before an unwatch keeps its name.
    pub(super) names: BTreeMap<u32, String>,
    /// A core call failed: the core was rebuilt by a reseed (Q-1881).
    pub(super) failed: bool,
    /// That reseed failed too, last tried at this instant of the commit clock: the core is empty, judges nothing and
    /// gives no checkpoint until one passes (Q-13992).
    pub(super) unseeded: Option<Nanos>,
}

impl GateRun {
    pub(super) fn new(core: Core) -> Self {
        GateRun {
            pre: Some(core.snapshot()),
            core,
            outstanding: VecDeque::new(),
            held: None,
            confirmed: None,
            deferred: VecDeque::new(),
            quiet: false,
            dropped: None,
            reseeded: BTreeMap::new(),
            names: BTreeMap::new(),
            failed: false,
            unseeded: None,
        }
    }

    /// Between batches: the snapshot `held` takes is as of now.
    pub(super) fn renew(&mut self) {
        if self.held.is_none() {
            self.pre = Some(self.core.snapshot());
        }
    }

    /// Before a judgement that may emit: the snapshot `held` takes at the next transition judged.
    pub(super) fn ready(&mut self) {
        if self.held.is_none() && self.pre.is_none() {
            self.pre = Some(self.core.snapshot());
        }
    }

    /// A transition was judged: the checkpoint stays at or before it until it is confirmed.
    pub(super) fn hold(&mut self) {
        if self.held.is_none() {
            self.held = self.pre.take();
        }
    }

    /// Nothing judged is unconfirmed.
    pub(super) fn settled(&self) -> bool {
        self.outstanding.is_empty()
            && self.deferred.is_empty()
            && !self.quiet
            && self.dropped.is_none()
    }

    /// Each instance's state now as a resync carries it.
    fn states(&self, d: &Deliverer) -> Vec<GateInstanceState> {
        self.core
            .states()
            .into_iter()
            .map(|((g, s), (state, set_by))| GateInstanceState {
                condition: GateId(g.0),
                series: crate::types::SeriesId(s.0),
                state: state_out(&state, d.view.registry.get(s.0).map(|x| &x.spec)),
                set_by: (self.reseeded.get(&(g, s)) != Some(&set_by)).then(|| id_out(&set_by)),
            })
            .collect()
    }
}

/// A transition as the interface shows it, under its gate's name.
pub(super) fn transition_delivery(
    d: &Deliverer,
    name: &str,
    t: &MTransition,
) -> crate::gate::Transition {
    let gate_name = d
        .consumers
        .get(name)
        .and_then(|rt| rt.gates.as_ref()?.names.get(&t.id.condition.0))
        .cloned()
        .unwrap_or_default();
    transition_out(
        t,
        gate_name,
        d.view.registry.get(t.id.series.0).map(|s| &s.spec),
    )
}

/// Whether `t` goes before the queued delivery `p`: before a fact at a later position, after the fact at its own,
/// at or before the position of any other delivery (spec §4 Order, §6 Identity; as the model backend orders them).
pub(super) fn before(t: &MTransition, p: &Pend) -> bool {
    let at = log_pos(t.id.at);
    match p {
        Pend::Fact { rec, .. } => at < rec.stored.position,
        Pend::Trigger { position, .. } | Pend::Resync { position, .. } => at <= *position,
        Pend::Transition { t: q, .. } => t.id < q.id,
    }
}

/// The position of a queued delivery.
fn position(p: &Pend) -> LogPos {
    match p {
        Pend::Fact { rec, .. } => rec.stored.position,
        Pend::Trigger { position, .. } | Pend::Resync { position, .. } => *position,
        Pend::Transition { t, .. } => log_pos(t.id.at),
    }
}

/// What a log item gives the gates cores: a fact with whether it is outranked, a gate routing entry, or a position.
pub(super) enum Feed<'a> {
    Fact(crate::gates::FactItem, bool),
    Routing(&'a Routing),
    /// A definition, alias or retirement: the series and its names after it.
    Define(SeriesId, Vec<String>),
    /// A parameter change of the series.
    Params(SeriesId),
    Other,
}

impl Deliverer {
    /// The floor live gate timers fire under (Q-1393, provisional: the commit clock; spec §6 Gates, Clock): an
    /// instant no later batch commits below, with the position every batch committing below it is at or below.
    /// The monotonic alternative replaces this function and clamps `commit` in [`Deliverer::gate_item`] to the
    /// floor given, since no batch may commit below a core's `now` (G3).
    pub(super) fn floor(&self, ctx: &Ctx<'_>) -> Option<(Nanos, LogPos)> {
        #[cfg(test)]
        if let Some(f) = self.floor_hold {
            return Some(f);
        }
        ctx.watch.map(|w| w.commit_clock().floor(ctx.wall))
    }

    /// Sets the floor in place of the commit clock's, as when a batch is in flight; `None` restores it.
    #[cfg(test)]
    pub(crate) fn hold_floor(&mut self, f: Option<(i64, LogPos)>) {
        self.floor_hold = f;
    }

    /// Makes the gate call for the item at `p` fail, as a failed history read does (Q-1881).
    #[cfg(test)]
    pub(crate) fn fail_gate_at(&mut self, p: Option<LogPos>) {
        self.gate_fail_at = p;
    }

    /// Gate history reads from the log so far.
    #[cfg(test)]
    pub(crate) fn gate_reads(&self) -> u64 {
        self.gate_reads.get()
    }

    #[cfg(test)]
    pub(crate) fn gate_facts_read(&self) -> u64 {
        self.gate_facts_read.get()
    }

    pub(super) fn history(&self) -> LogHistory<'_> {
        LogHistory::new(self)
    }

    /// The instant a reseed at a take starts at: the floor, not the head's commit time, so a hold that completed by
    /// now is in the state, not a transition (spec §6 Gates, Resume: beyond replay the resync alone is sent; Q-2087).
    /// G3 allows it once the head is at the floor's position.
    pub(super) fn take_commit(&self, ctx: &Ctx<'_>) -> Nanos {
        match self.floor(ctx) {
            Some((f, p)) if self.head >= p => f.max(self.last_commit_time),
            _ => self.last_commit_time,
        }
    }

    /// The gates in force for `name`, as the core judges them.
    pub(super) fn gates_in_force(&self, name: &str) -> Vec<(ConditionId, kvik_model::gate::Gate)> {
        self.view
            .consumers
            .get(name)
            .map(|r| {
                r.gates
                    .iter()
                    .map(|(id, g)| (ConditionId(*id), core_gate(&g.spec, &self.view.registry)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A core for `name` with its gates in force started at `at`, committed at `commit`, by the seed rule (cond2
    /// design §3.3, reseed).
    fn reseeded(&mut self, name: &str, at: LogPos, commit: Nanos) -> GateRun {
        let gates = self.gates_in_force(name);
        let mut core = Core::new();
        let r = core.reseed(&gates, core_pos(at), commit, &self.history());
        self.reseeded_run(name, r.map(|()| core), !gates.is_empty())
    }

    /// The run of a reseeded core, or of an empty one where the reseed failed; `gated`: a gate was in force.
    pub(super) fn reseeded_run(
        &mut self,
        name: &str,
        core: Result<Core, crate::gates::CoreError>,
        gated: bool,
    ) -> GateRun {
        let failed = core.is_err();
        self.stats.gate_errors += u64::from(failed);
        let mut run = GateRun::new(core.unwrap_or_default());
        run.failed = failed;
        run.unseeded = failed.then(|| self.gate_now());
        run.names = self.gate_names_of(name);
        run.reseeded = run
            .core
            .states()
            .into_iter()
            .map(|(k, (_, set_by))| (k, set_by))
            .collect();
        self.stats.gates_reseeded += u64::from(gated);
        run
    }

    /// The commit clock as far as the timers have seen it.
    fn gate_now(&self) -> Nanos {
        self.last_commit_time
            .max(self.gate_floor.unwrap_or(Nanos::MIN))
    }

    /// The names of the gates of `name` in force, by id.
    pub(super) fn gate_names_of(&self, name: &str) -> BTreeMap<u32, String> {
        self.view
            .consumers
            .get(name)
            .map(|r| {
                let gates = r.gates.iter();
                gates.map(|(id, g)| (*id, g.spec.name.clone())).collect()
            })
            .unwrap_or_default()
    }

    /// At a take (`docs/api.md` `Store::consumer`): the first in this run replays from the checkpoint or reseeds
    /// (design §4.4 steps 2 and 3); a later one queues its unconfirmed transitions again under their ids as the
    /// catch-up from its cursor passes them (design §4.4 step 4).
    pub(super) fn gate_take(&mut self, name: &str, again: bool, ctx: &Ctx<'_>) {
        let has = self
            .consumers
            .get(name)
            .is_some_and(|rt| rt.gates.is_some());
        let retaken = (again && self.gate_starting(name)).then(|| Frontier {
            at: core_pos(self.head),
            now: self.gate_floor.unwrap_or(i64::MIN),
        });
        if let Some(rt) = self.consumers.get_mut(name) {
            rt.gate_retaken = retaken;
        }
        if again && has {
            let rt = self.consumers.get_mut(name).expect("taken");
            let run = rt.gates.as_mut().expect("looked at above");
            // Judged before the take, so replayed whether or not it was handed out before (Q-12815).
            let judged: VecDeque<(MTransition, bool)> = run
                .outstanding
                .drain(..)
                .chain(run.deferred.drain(..).map(|(t, _)| t))
                .map(|t| (t, true))
                .collect();
            run.deferred = judged;
            return;
        }
        let in_force = self
            .view
            .consumers
            .get(name)
            .is_some_and(|r| !r.gates.is_empty());
        // Gates held at the stop, or watched and unwatched since the checkpoint, still replay.
        let saved = self
            .consumers
            .get(name)
            .is_some_and(|rt| rt.gate_saved.is_some() || rt.checkpoint.is_some());
        if (in_force || saved) && !has && !self.gate_starting(name) {
            let attach = self.attach(name, ctx);
            self.gate_attach(name, attach);
        }
    }

    /// One item of a batch committed at `commit`, at `p`, for every consumer judging gates (`names`, kept by the
    /// caller for the batch and renewed here at a routing entry); a consumer's first watch starts its run.
    pub(super) fn gate_item(
        &mut self,
        p: LogPos,
        commit: Nanos,
        feed: &Feed<'_>,
        names: &mut Vec<String>,
    ) {
        if let Feed::Routing(r) = feed
            && r.op == RouteOp::Watch
            && self
                .consumers
                .get(&r.consumer)
                .is_some_and(|rt| rt.attached && rt.gates.is_none() && rt.gate_start.is_none())
        {
            // An empty core just before the watch: the resume point until a checkpoint is written (design §4.4).
            let empty = Snapshot::empty(Frontier {
                at: core_pos(super::before(p)),
                now: commit,
            });
            let core = Core::restore(empty, BTreeMap::new(), &self.history()).unwrap_or_default();
            let rt = self
                .consumers
                .get_mut(&r.consumer)
                .expect("looked up above");
            rt.gates = Some(GateRun::new(core));
            // The first cursor write after the first watch carries the gate cursor and a checkpoint.
            rt.touch();
        }
        if let Feed::Routing(r) = feed
            && let (RouteOp::Watch, Some(g)) = (r.op, &r.gate)
            && let Some(spec) = &g.spec
            && let Some(rt) = self.consumers.get_mut(&r.consumer)
        {
            if let Some(run) = rt.gates.as_mut() {
                run.names.insert(g.id, spec.name.clone());
            } else if let Some(start) = rt.gate_start.as_mut() {
                start.names.insert(g.id, spec.name.clone());
            }
        }
        if let Feed::Routing(_) = feed {
            *names = self.gate_names();
        }
        for name in names.iter() {
            // One starting may come to read any series.
            let reads = |s| {
                self.consumers.get(name).is_some_and(|rt| {
                    rt.gate_start.is_some()
                        || rt.gates.as_ref().is_some_and(|run| run.core.reads(s))
                })
            };
            let body = match feed {
                Feed::Fact(f, outranked) if reads(f.series) => Body::Fact {
                    fact: f.clone(),
                    outranked: *outranked,
                },
                Feed::Define(series, names) => Body::Define {
                    series: *series,
                    names: names.clone(),
                },
                Feed::Params(series) => Body::Params { series: *series },
                Feed::Routing(r) if r.consumer == *name => match (r.op, &r.gate) {
                    (RouteOp::Watch, Some(g)) => match &g.spec {
                        Some(spec) => Body::Watch {
                            id: ConditionId(g.id),
                            gate: core_gate(spec, &self.view.registry),
                        },
                        None => Body::Other,
                    },
                    (RouteOp::Unwatch, Some(g)) => Body::Unwatch {
                        id: ConditionId(g.id),
                    },
                    _ => Body::Other,
                },
                _ => Body::Other,
            };
            let item = Item {
                position: core_pos(p),
                body,
            };
            self.gate_feed(name, (p, commit, item));
        }
    }

    /// Judges one item for `name`, here and now.
    pub(super) fn gate_judge(&mut self, name: &str, (p, commit, item): &Row, placed: Placed) {
        #[cfg(test)]
        let fail = self.gate_fail_at == Some(*p);
        self.gate_call(name, (*p, *commit), placed, |core, h| {
            #[cfg(test)]
            if fail {
                return Err(crate::gates::CoreError::Id(ConditionId(u32::MAX)));
            }
            core.apply_batch(*commit, std::slice::from_ref(item), h)
        });
    }

    /// Before a batch's items: each run with nothing unconfirmed takes `pre` afresh, so the snapshot held for its
    /// next transition is at most a batch behind its judgement (design §4.3; a replay from it stays short, step 5).
    pub(super) fn gate_batch(&mut self) {
        for rt in self.consumers.values_mut().filter(|rt| rt.attached) {
            if rt.gate_start.is_none()
                && let Some(run) = rt.gates.as_mut()
            {
                run.renew();
            }
        }
    }

    /// The commit floor: once every batch assigned below it has been taken, timers due by it fire.
    pub(super) fn gate_timers(&mut self, ctx: &Ctx<'_>) {
        // The floor raises the commit clock: on a store with no gate, commit times stay as without gates (§2).
        if !self.gating() {
            return;
        }
        let Some(floor) = self.gate_floor_now(ctx) else {
            return;
        };
        for name in self.gate_names() {
            self.gate_timers_of(&name, floor, Placed::Last);
        }
    }

    /// The instant gate timers fire under now; none while a batch below it is not taken.
    pub(super) fn gate_floor_now(&mut self, ctx: &Ctx<'_>) -> Option<Nanos> {
        let (f, p) = self.floor(ctx)?;
        if self.head < p {
            return None;
        }
        self.gate_floor = Some(f);
        Some(f)
    }

    /// Fires the timers of one consumer due by `floor`; none while its gates are being started.
    pub(super) fn gate_timers_of(&mut self, name: &str, floor: Nanos, placed: Placed) {
        if self.gate_starting(name) {
            return;
        }
        let at = (self.head, self.last_commit_time);
        self.gate_call(name, at, placed, |core, h| core.advance(floor, h));
    }

    /// How long the `kvik-deliver` thread may wait before a gate timer is due (design §4.2 Wake).
    pub(crate) fn gate_wait(&self) -> Option<Duration> {
        let floor = self.gate_floor?;
        let due = self
            .consumers
            .values()
            .filter(|rt| rt.gate_start.is_none())
            .filter_map(|rt| rt.gates.as_ref()?.core.next_due())
            .min()?;
        let ns = u64::try_from(due.saturating_sub(floor)).unwrap_or(0);
        Some(Duration::from_nanos(ns).clamp(Duration::from_millis(1), Duration::from_secs(1)))
    }

    /// Whether any consumer judges gates.
    pub(super) fn gating(&self) -> bool {
        self.consumers
            .values()
            .any(|rt| rt.attached && (rt.gates.is_some() || rt.gate_start.is_some()))
    }

    pub(super) fn gate_names(&self) -> Vec<String> {
        self.consumers
            .iter()
            .filter(|(_, rt)| rt.attached && (rt.gates.is_some() || rt.gate_start.is_some()))
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// Runs one core call for `name` on the item at `at.0` (committed at `at.1`), or the head for a timer, and
    /// queues what it emits. A failed call rebuilds the core by a reseed there (Q-1881): what it would have emitted
    /// is lost, counted; the item's deliveries are already queued, so the catch-up starts after it. Where the reseed
    /// failed, it is tried again in place of a call, a second after the last try at the earliest (Q-13992).
    fn gate_call(
        &mut self,
        name: &str,
        at: (LogPos, Nanos),
        placed: Placed,
        f: impl FnOnce(
            &mut Core,
            &dyn crate::gates::History,
        ) -> Result<Vec<MTransition>, crate::gates::CoreError>,
    ) {
        let Some(mut run) = self.consumers.get_mut(name).and_then(|rt| rt.gates.take()) else {
            return;
        };
        let tried = run.unseeded;
        if tried.is_some_and(|t| self.gate_now().saturating_sub(t) < super::SECOND) {
            if let Some(rt) = self.consumers.get_mut(name) {
                rt.gates = Some(run);
            }
            return;
        }
        run.ready();
        let r = match tried {
            None => Some(f(&mut run.core, &self.history())),
            Some(_) => None,
        };
        self.stats.instances_refused += run.core.take_refused();
        match r {
            Some(Ok(ts)) => {
                if let Some(rt) = self.consumers.get_mut(name) {
                    rt.gates = Some(run);
                }
                for t in ts {
                    self.gate_emit(name, t, placed);
                }
            }
            failed => {
                self.stats.gate_errors += u64::from(failed.is_some());
                let mut fresh = self.reseeded(name, at.0, at.1);
                if tried.is_some() && fresh.unseeded.is_some() {
                    run.unseeded = fresh.unseeded;
                    if let Some(rt) = self.consumers.get_mut(name) {
                        rt.gates = Some(run);
                    }
                    return;
                }
                fresh.names.extend(run.names);
                fresh.outstanding = run.outstanding;
                fresh.held = run.held;
                fresh.confirmed = run.confirmed;
                fresh.deferred = run.deferred;
                fresh.dropped = run.dropped;
                fresh.quiet = true;
                fresh.failed = true;
                // What is queued reaches the item, or the head for one judged after it.
                let queued = match placed {
                    Placed::Last => at.0,
                    Placed::ById => at.0.max(self.head),
                };
                if let Some(rt) = self.consumers.get_mut(name) {
                    rt.gates = Some(fresh);
                    rt.behind.get_or_insert(next(queued));
                }
            }
        }
    }

    /// A transition judged for `name`: queued live, deferred while it is behind, or counted while quiet.
    pub(super) fn gate_emit(&mut self, name: &str, t: MTransition, placed: Placed) {
        let capacity = self.capacity;
        if placed == Placed::ById && self.gate_emit_late(name, &t) {
            return;
        }
        let Some(rt) = self.consumers.get_mut(name) else {
            return;
        };
        let replayed = rt.judged_before_take(&t);
        let Some(run) = rt.gates.as_mut() else { return };
        run.hold();
        if run.quiet {
            run.dropped = run.dropped.max(Some(t.id));
            self.stats.transitions_not_delivered += 1;
            return;
        }
        if rt.behind.is_none() && rt.queue.len() >= capacity {
            // A transition whose place is before a queued delivery is queued there past the bound, up to twice the
            // bound (Q-13309). Otherwise the catch-up starts after everything queued (spec §4
            // Overflow).
            let fits = place(&rt.queue, &t) < rt.queue.len()
                && rt.queue.len() < capacity.saturating_mul(2);
            if !fits {
                let last = rt.queue.back().map(position);
                rt.behind = Some(next(last.max(Some(log_pos(t.id.at))).unwrap_or_default()));
            }
        }
        if rt.behind.is_some() || rt.dormant {
            if run.deferred.len() >= capacity {
                run.quiet = true;
                run.dropped = run.dropped.max(Some(t.id));
                self.stats.transitions_not_delivered += 1;
            } else {
                run.deferred.push_back((t, replayed));
            }
            return;
        }
        enqueue(rt, t, replayed);
        self.changed(name);
    }

    /// Queues the deferred transitions at or below `upto` (all with `None`) for a consumer catching up.
    pub(super) fn gate_flush(&mut self, name: &str, upto: Option<LogPos>, strictly: bool) {
        let Some(rt) = self.consumers.get_mut(name) else {
            return;
        };
        loop {
            let Some(run) = rt.gates.as_mut() else { return };
            let due = run.deferred.front().is_some_and(|(t, _)| {
                let at = log_pos(t.id.at);
                upto.is_none_or(|u| if strictly { at < u } else { at <= u })
            });
            if !due {
                return;
            }
            let (t, replayed) = run.deferred.pop_front().expect("looked at above");
            rt.queue.push_back(Pend::Transition {
                t: Box::new(t.clone()),
                replayed,
            });
            push_outstanding(rt.gates.as_mut().expect("looked at above"), t);
        }
    }

    /// At the end of a catch-up: the rest of what was deferred; whether it went quiet, so a resync must carry the
    /// gate states (design §4.3 Overflow; Q-2002).
    pub(super) fn gate_reattach(&mut self, name: &str) -> bool {
        self.gate_flush(name, None, false);
        self.consumers
            .get_mut(name)
            .and_then(|rt| rt.gates.as_mut())
            .is_some_and(|run| std::mem::take(&mut run.quiet))
    }

    /// A resync queued for `name`: it carries every gate state, so what a quiet run dropped is superseded.
    pub(super) fn gate_resynced(&mut self, name: &str) {
        if let Some(run) = self
            .consumers
            .get_mut(name)
            .and_then(|rt| rt.gates.as_mut())
        {
            run.quiet = false;
        }
    }

    /// Each instance's state now for a resync of `name` at `position`, with the gate cursor its confirmation sets:
    /// the resync's place in delivery order, since every transition at or below its position is queued before it
    /// and none above.
    pub(super) fn gate_resync(
        &self,
        name: &str,
        position: LogPos,
    ) -> (Vec<GateInstanceState>, Option<Frontier>) {
        let Some(run) = self.consumers.get(name).and_then(|rt| rt.gates.as_ref()) else {
            return (Vec::new(), None);
        };
        let states = run.states(self);
        let frontier = Frontier {
            at: core_pos(position),
            now: run.core.frontier().now,
        };
        (states, Some(frontier))
    }

    /// A confirmation through transition `id`, or of a resync built at `frontier` (cumulative): the gate cursor in
    /// memory.
    pub(super) fn gate_confirm(&mut self, name: &str, point: GatePoint) {
        let Some(run) = self
            .consumers
            .get_mut(name)
            .and_then(|rt| rt.gates.as_mut())
        else {
            return;
        };
        match point {
            GatePoint::Transition(id) => {
                while run.outstanding.front().is_some_and(|t| t.id <= id) {
                    run.outstanding.pop_front();
                }
            }
            GatePoint::Frontier(f) => {
                while run.outstanding.front().is_some_and(|t| !after(&t.id, f)) {
                    run.outstanding.pop_front();
                }
            }
        }
        if run.dropped.is_some_and(|d| covers(&point, &d)) {
            run.dropped = None;
        }
        run.confirmed = Some(point);
        if run.settled() {
            run.held = None;
            run.pre = None;
        }
    }

    /// The gate cursor in memory and the held snapshot's frontier, for the tests.
    #[cfg(test)]
    pub(crate) fn gate_cursor(
        &self,
        name: &str,
    ) -> Option<(Option<GatePoint>, Option<Frontier>, usize)> {
        let run = self.consumers.get(name)?.gates.as_ref()?;
        Some((
            run.confirmed,
            run.held.as_ref().map(Snapshot::frontier),
            run.outstanding.len(),
        ))
    }
}

/// Whether `id` is after the frontier `f`: after every transition at or below its position and due by its instant.
pub(super) fn after(id: &TransitionId, f: Frontier) -> bool {
    id.at > f.at || id.due.is_some_and(|d| d > f.now)
}

/// Whether the gate point `g` covers `id`: `id` is at or before it.
pub(super) fn covers(g: &GatePoint, id: &TransitionId) -> bool {
    match g {
        GatePoint::Transition(t) => id <= t,
        GatePoint::Frontier(f) => !after(id, *f),
    }
}

fn push_outstanding(run: &mut GateRun, t: MTransition) {
    run.hold();
    debug_assert!(
        run.held.as_ref().is_none_or(|h| after(&t.id, h.frontier())),
        "G5: the held snapshot is after an outstanding transition"
    );
    run.outstanding.push_back(t);
}

/// The place of a live transition by position among the deliveries not yet handed out.
fn place(queue: &VecDeque<Pend>, t: &MTransition) -> usize {
    queue
        .iter()
        .rposition(|p| !before(t, p))
        .map_or(0, |i| i + 1)
}

/// Queues a live transition at its place.
pub(super) fn enqueue(rt: &mut super::Rt, t: MTransition, replayed: bool) {
    let i = place(&rt.queue, &t);
    rt.queue.insert(
        i,
        Pend::Transition {
            t: Box::new(t.clone()),
            replayed,
        },
    );
    push_outstanding(rt.gates.as_mut().expect("a run"), t);
}
