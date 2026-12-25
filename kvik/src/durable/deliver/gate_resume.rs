//! Durable gates (spec §6 Gates, Resume; cond2 design §4.3, §4.4): the gate cursor and the checkpoint a cursor write
//! carries, the replay from them at a consumer's first take in a run, and the reseed where replay is not possible.

use std::collections::{BTreeMap, BTreeSet};

use kvik_log::cursor::{Checkpoint, GateCursor};
use kvik_log::entries::{Entry, RouteOp};
use kvik_log::writer::Position as LogPos;
use kvik_model::gate::{ConditionId, Gate, Selector, Transition as MTransition, TransitionId};
use kvik_model::types::{Nanos, Position, SeriesId};

use super::gate_history::{Matching, core_pos, log_pos, note_matching};
use super::gates::{GatePoint, GateRun, after, covers};
use super::recent::Unread;
use super::{Ctx, Deliverer, Pend, Rec, SECOND, next};
use crate::durable::gates::core_gate;
use crate::gates::{Body, Core, CoreError, Frontier, History, Item, Snapshot, id_in, id_out};

/// `conditions.replay_max` and `conditions.checkpoint_interval` (Q-1395).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GateConfig {
    /// Most commit-clock nanoseconds from the checkpoint to the resume.
    pub span: i64,
    /// Most facts after the checkpoint.
    pub facts: u64,
    /// Nanoseconds between timed checkpoints.
    pub interval: i64,
}

impl Default for GateConfig {
    fn default() -> Self {
        GateConfig {
            span: 24 * 3_600 * SECOND,
            facts: 1_000_000,
            interval: 60 * SECOND,
        }
    }
}

/// The gate cursor as the cursor file holds it.
pub(super) fn cursor_out(g: Option<GatePoint>) -> GateCursor {
    match g {
        None => GateCursor::Nothing,
        Some(GatePoint::Transition(id)) => GateCursor::Transition(id_out(&id)),
        Some(GatePoint::Frontier(f)) => GateCursor::Frontier {
            at: log_pos(f.at),
            now: f.now,
        },
    }
}

fn cursor_in(g: GateCursor) -> Option<GatePoint> {
    match g {
        GateCursor::Nothing => None,
        GateCursor::Transition(id) => Some(GatePoint::Transition(id_in(&id))),
        GateCursor::Frontier { at, now } => Some(GatePoint::Frontier(Frontier {
            at: core_pos(at),
            now,
        })),
    }
}

fn frontier_of(c: &Checkpoint) -> Frontier {
    Frontier {
        at: core_pos(c.through),
        now: c.now,
    }
}

/// Why a take reseeds rather than replays.
enum NoReplay {
    /// Beyond `conditions.replay_max`, or from a checkpoint in a released segment (Q-13407):
    /// `transitions_not_replayed`.
    Bound,
    /// Another number of losses is recorded at or below the checkpoint than its state leaves out (Q-13653).
    Lost,
    /// No usable checkpoint: none, another generation, past the head, damage, a commit time not known, or a read that
    /// failed.
    Unusable,
}

/// What a consumer's first take in a run judges its gates on, taken under the deliverer's lock.
#[derive(Debug)]
pub(super) struct Attach {
    confirmed: Option<GatePoint>,
    /// The head at the take, and the instant a reseed there starts at.
    pub(super) at: Position,
    commit: Nanos,
    /// The gates in force there.
    gates: Vec<(ConditionId, Gate)>,
    /// None where no replay is possible.
    replay: Option<Replaying>,
    pub(super) matching: Matching,
}

#[derive(Debug)]
struct Replaying {
    snap: Snapshot,
    /// The gates in force at the checkpoint that it holds, and those it lacks, reseeded there.
    defs: BTreeMap<ConditionId, Gate>,
    missing: Vec<(ConditionId, Gate)>,
    /// Every item after it up to the head, with its batch's commit time.
    items: Vec<(Nanos, Item)>,
    /// The commit floor, when every batch below it was taken.
    until: Option<Nanos>,
    resets: Vec<LogPos>,
    /// The instances the checkpoint flags as reseeded.
    reseeded: SetBy,
    names: BTreeMap<u32, String>,
    matching: Matching,
}

type SetBy = BTreeMap<(ConditionId, SeriesId), TransitionId>;

/// What a replay gives.
#[derive(Debug)]
pub(super) struct Replayed {
    core: Core,
    /// The start ids of the gates the checkpoint lacked.
    missing_set_by: SetBy,
    out: Vec<MTransition>,
}

/// What judging an [`Attach`] gives.
#[derive(Debug)]
pub(super) enum AttachJudged {
    Replayed(Replayed),
    Reseeded(Core),
    /// A replay failed, or nothing was judged: a reseed follows (Q-1881).
    Failed,
}

impl Attach {
    /// Judges it over `history`: the replay, else the reseed. A failed reseed is the error.
    pub(super) fn judge(&self, history: &dyn History) -> Result<AttachJudged, CoreError> {
        match &self.replay {
            Some(r) => r.judge(history).map(AttachJudged::Replayed),
            None => self.reseed(history).map(AttachJudged::Reseeded),
        }
    }

    fn reseed(&self, history: &dyn History) -> Result<Core, CoreError> {
        let mut core = Core::new();
        core.reseed(&self.gates, self.at, self.commit, history)?;
        Ok(core)
    }

    /// Whether it judges nothing, and so reads nothing.
    pub(super) fn idle(&self) -> bool {
        match &self.replay {
            Some(r) => r.defs.is_empty() && r.missing.is_empty() && r.watches().next().is_none(),
            None => self.gates.is_empty(),
        }
    }

    /// Every series its judging may read.
    pub(super) fn series(&self) -> BTreeSet<SeriesId> {
        let named = |g: &Gate| match g.selector {
            Selector::Series(s) => Some(s),
            Selector::Each(_) => None,
        };
        let mut out: BTreeSet<SeriesId> = self.matching.values().flatten().copied().collect();
        out.extend(self.gates.iter().filter_map(|(_, g)| named(g)));
        if let Some(r) = &self.replay {
            out.extend(r.snap.series_held());
            out.extend(r.defs.values().filter_map(named));
            out.extend(r.missing.iter().filter_map(|(_, g)| named(g)));
            out.extend(r.watches().filter_map(named));
            out.extend(r.items.iter().filter_map(|(_, i)| match i.body {
                Body::Define { series, .. } => Some(series),
                _ => None,
            }));
        }
        out
    }
}

impl Replaying {
    fn watches(&self) -> impl Iterator<Item = &Gate> {
        self.items.iter().filter_map(|(_, i)| match &i.body {
            Body::Watch { gate, .. } => Some(gate),
            _ => None,
        })
    }

    fn judge(&self, history: &dyn History) -> Result<Replayed, CoreError> {
        let k = self.snap.frontier();
        let mut core = Core::restore(self.snap.clone(), self.defs.clone(), history)?;
        core.reseed(&self.missing, k.at, k.now, history)?;
        let missing_set_by = core
            .states()
            .into_iter()
            .filter(|((g, _), _)| self.missing.iter().any(|(m, _)| m == g))
            .map(|(key, (_, set_by))| (key, set_by))
            .collect();
        let mut out = Vec::new();
        for (commit, item) in &self.items {
            out.extend(core.apply_batch(*commit, std::slice::from_ref(item), history)?);
        }
        if let Some(f) = self.until {
            out.extend(core.advance(f, history)?);
        }
        Ok(Replayed {
            core,
            missing_set_by,
            out,
        })
    }
}

impl Deliverer {
    /// Sets `conditions.*`.
    pub(crate) fn set_gate_config(&mut self, c: GateConfig) {
        self.gate_config = c;
    }

    /// The instant the commit clock must reach before any batch commits at a start (G10, Q-1394): every
    /// checkpoint's `now` and every gate cursor's instant.
    pub(crate) fn gate_start_floor(&self) -> Option<i64> {
        self.consumers
            .values()
            .flat_map(|rt| {
                let ck = rt.checkpoint.as_ref().map(|c| c.now);
                let g = rt.gate_saved.and_then(|g| g.instant());
                ck.into_iter().chain(g)
            })
            .max()
    }

    /// What a consumer's first take in this run judges its gates on: a replay from its checkpoint, the transitions after
    /// its gate cursor deferred as `replayed`, or, where replay is not possible, a reseed (design §4.4 steps 2 and 3).
    pub(super) fn attach(&mut self, name: &str, ctx: &Ctx<'_>) -> Attach {
        let saved = self.consumers.get(name).and_then(|rt| rt.gate_saved);
        let replay = match self.replaying(name, saved, ctx) {
            Ok(replay) => Some(replay),
            Err(why) => {
                if matches!(why, NoReplay::Bound) {
                    self.stats.transitions_not_replayed += 1;
                }
                if matches!(why, NoReplay::Lost) {
                    self.owe_gate_loss(name);
                }
                None
            }
        };
        let gates = self.gates_in_force(name);
        let at = core_pos(self.head);
        let mut matching = replay
            .as_ref()
            .map(|r| r.matching.clone())
            .unwrap_or_default();
        note_matching(&self.view, gates.iter().map(|(_, g)| g), at, &mut matching);
        Attach {
            confirmed: saved.and_then(cursor_in),
            at,
            commit: self.take_commit(ctx),
            gates,
            replay,
            matching,
        }
    }

    /// The run of `a`, judged here under the deliverer's lock.
    pub(super) fn attach_here(&mut self, name: &str, a: &Attach) -> GateRun {
        let judged = match a.replay {
            Some(_) => a.judge(&self.history()).unwrap_or(AttachJudged::Failed),
            None => AttachJudged::Failed,
        };
        self.attached_run(name, a, judged)
    }

    /// The run of a judged [`Attach`]; one not judged is reseeded here.
    pub(super) fn attached_run(&mut self, name: &str, a: &Attach, judged: AttachJudged) -> GateRun {
        let mut run = match (judged, &a.replay) {
            (AttachJudged::Replayed(j), Some(r)) => self.replayed_run(name, a, r, j),
            (judged, _) => {
                let core = match judged {
                    AttachJudged::Reseeded(core) => Ok(core),
                    _ => a.reseed(&self.history()),
                };
                self.reseeded_run(name, core, !a.gates.is_empty())
            }
        };
        run.confirmed = a.confirmed;
        run
    }

    /// The checkpoint a resume starts from: the file's, or with no gate cursor in the file, the empty core just before
    /// the first watch after the cursor, as the run that took that watch started (Q-13409).
    fn resume_point(&self, name: &str, saved: Option<GateCursor>) -> Result<Snapshot, NoReplay> {
        let rt = &self.consumers[name];
        if !rt.has_cursor || rt.dormant {
            return Err(NoReplay::Unusable);
        }
        match (&rt.checkpoint, saved) {
            (Some(c), _) => Ok(Snapshot::from_checkpoint(c)),
            (None, None) => {
                let watch = self.entries.range(next(rt.cursor)..).find(|(_, e)| {
                    matches!(e, Entry::Routing(r)
                        if r.consumer == name && r.op == RouteOp::Watch)
                });
                let (p, now) = watch
                    .and_then(|(p, _)| Some((*p, self.index.entry_time(*p)?)))
                    .ok_or(NoReplay::Unusable)?;
                Ok(Snapshot::empty(Frontier {
                    at: core_pos(super::before(p)),
                    now,
                }))
            }
            (None, Some(_)) => Err(NoReplay::Unusable),
        }
    }

    /// Whether the file's checkpoint leaves out another number of losses than are recorded at or below it, compared for
    /// equality as a tree root's is (Q-13653).
    fn checkpoint_stale(&self, name: &str) -> bool {
        self.consumers[name]
            .checkpoint
            .as_ref()
            .is_some_and(|c| c.lost != self.gate_losses.at(c.through))
    }

    /// Notes the reset point owed to a consumer whose gates in force may have stood on a loss its cursor is past; one
    /// after its cursor the catch-up delivers.
    fn owe_gate_loss(&mut self, name: &str) {
        let in_force = !self.gates_in_force(name).is_empty();
        let rt = self.consumers.get_mut(name).expect("looked up by the take");
        rt.gate_lost = rt
            .checkpoint
            .as_ref()
            .filter(|_| in_force)
            .and_then(|c| self.gate_losses.forget_above(c.through, next(rt.cursor)));
    }

    /// Queues the reset point owed for a loss the cursor is past, before anything the catch-up gives: at every take
    /// until it is confirmed (spec §4 Resync).
    pub(super) fn queue_gate_loss(&mut self, name: &str) {
        let head = self.head;
        let Some(rt) = self.consumers.get_mut(name) else {
            return;
        };
        if let Some(fa) = rt.gate_lost {
            // The head is below the cursor when the loss is at the end of the log.
            let at = rt.cursor.min(head);
            rt.queue.push_back(Pend::reset_point(fa, at));
            rt.reset_open = true;
        }
    }

    fn replaying(
        &mut self,
        name: &str,
        saved: Option<GateCursor>,
        ctx: &Ctx<'_>,
    ) -> Result<Replaying, NoReplay> {
        let mut snap = self.resume_point(name, saved)?;
        let k = snap.frontier();
        let through = log_pos(k.at);
        let head = self.head;
        if through.generation != head.generation {
            return Err(NoReplay::Unusable);
        }
        // Before the head: a loss at the end of the log leaves the head below the checkpoint.
        if self.checkpoint_stale(name) {
            return Err(NoReplay::Lost);
        }
        if through > head {
            return Err(NoReplay::Unusable);
        }
        let from = next(through);
        // Positions after the checkpoint less those of entries: the facts, counted without reading them.
        let entries: u64 = self
            .entries
            .range(from..)
            .take_while(|(p, _)| **p <= head)
            .map(|(_, e)| e.sequences())
            .sum();
        let facts = (head.sequence - through.sequence).saturating_sub(entries);
        let floor = self.floor(ctx);
        let until = floor.map_or(self.last_commit_time, |(f, _)| f);
        if facts > self.gate_config.facts || until.saturating_sub(k.now) > self.gate_config.span {
            return Err(NoReplay::Bound);
        }
        self.restore_items(from, ctx).map_err(|e| match e {
            Unread::Below => NoReplay::Bound,
            Unread::Failed => NoReplay::Unusable,
        })?;
        // The commit times below are asked only from `from` on, where the index holds every batch.
        debug_assert!(self.items_from <= from);
        let mut view = self.view_before(from);
        let defs: BTreeMap<ConditionId, Gate> = view
            .consumers
            .get(name)
            .map(|r| {
                r.gates
                    .iter()
                    .map(|(id, g)| (ConditionId(*id), core_gate(&g.spec, &view.registry)))
                    .collect()
            })
            .unwrap_or_default();
        // A transition queued before an unwatch keeps its gate's name.
        let mut names: BTreeMap<u32, String> = view
            .consumers
            .get(name)
            .map(|r| {
                r.gates
                    .iter()
                    .map(|(id, g)| (*id, g.spec.name.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let (dropped, missing) = snap.retain_in_force(&defs);
        self.stats.checkpoint_mismatch += (dropped + missing.len()) as u64;
        let mut restore_defs = defs.clone();
        let reseed: Vec<(ConditionId, Gate)> = missing
            .iter()
            .filter_map(|g| restore_defs.remove_entry(g))
            .collect();
        let reseeded: BTreeMap<_, _> = self.consumers[name]
            .checkpoint
            .as_ref()
            .map(|c| Snapshot::reseeded_in(c))
            .unwrap_or_default();
        let mut matching = Matching::new();
        note_matching(&view, defs.values(), k.at, &mut matching);
        let mut items: Vec<(LogPos, Item)> = self
            .items
            .range(from..)
            .take_while(|(p, _)| **p <= head)
            .map(|(p, rec)| {
                let body = match rec {
                    Rec::Fact(f) => Body::Fact {
                        fact: super::gate_history::fact_item(&f.stored.row, self),
                        outranked: f.outranked,
                    },
                    Rec::Entry(e) => {
                        if let Entry::Routing(r) = e
                            && r.consumer == name
                            && let Some(g) = &r.gate
                            && let Some(spec) = &g.spec
                        {
                            names.insert(g.id, spec.name.clone());
                        }
                        let body = gate_body(name, e, &view);
                        if let Body::Watch { gate, .. } = &body {
                            note_matching(&view, [gate], core_pos(*p), &mut matching);
                        }
                        view.apply(*p, e);
                        match (
                            super::gate_history::defined(e),
                            super::gate_history::params_changed(e),
                        ) {
                            (Some(id), _) => Body::Define {
                                series: kvik_model::types::SeriesId(id),
                                names: super::gate_history::names_of(id, &view),
                            },
                            (None, Some(id)) => Body::Params {
                                series: kvik_model::types::SeriesId(id),
                            },
                            (None, None) => body,
                        }
                    }
                };
                let item = Item {
                    position: core_pos(*p),
                    body,
                };
                (*p, item)
            })
            .collect();
        // A batch ending in a label change holds no item there, and still moves the frontier (Q-1582, Q-13408).
        let ends: Vec<LogPos> = self
            .index
            .batch_ends(from, head)
            .filter(|p| !self.items.contains_key(p))
            .collect();
        items.extend(ends.into_iter().map(|p| {
            let item = Item {
                position: core_pos(p),
                body: Body::Other,
            };
            (p, item)
        }));
        items.sort_by_key(|(p, _)| *p);
        // A reset point after the checkpoint reseeds every instance where it lies (design §4.4 step 5, Q-2170): at its
        // recovery entry, or for a lost range at its last position, before the next entry and at the commit time
        // before it, as the model's history places it.
        let resets: Vec<LogPos> = self
            .resets
            .range(from..)
            .take_while(|(p, _)| **p <= head)
            .map(|(p, _)| *p)
            .collect();
        let mut items: Vec<(LogPos, Item)> = items
            .into_iter()
            .map(|(p, i)| match resets.binary_search(&p) {
                Ok(_) => (
                    p,
                    Item {
                        position: i.position,
                        body: Body::Reset,
                    },
                ),
                Err(_) => (p, i),
            })
            .collect();
        for r in &resets {
            if let Err(at) = items.binary_search_by_key(r, |(p, _)| *p) {
                let item = Item {
                    position: core_pos(*r),
                    body: Body::Reset,
                };
                items.insert(at, (*r, item));
            }
        }
        let mut last_commit = k.now;
        let mut timed = Vec::with_capacity(items.len());
        for (p, item) in items {
            let commit = match item.body {
                Body::Reset if !self.items.contains_key(&p) => last_commit,
                _ => self.index.commit_time_of(p).ok_or(NoReplay::Unusable)?,
            };
            last_commit = last_commit.max(commit);
            timed.push((commit, item));
        }
        Ok(Replaying {
            snap,
            defs: restore_defs,
            missing: reseed,
            items: timed,
            until: floor.filter(|(_, p)| head >= *p).map(|(f, _)| f),
            resets,
            reseeded,
            names,
            matching,
        })
    }

    /// The run a replay leaves: its transitions after the gate cursor deferred as `replayed`, the checkpoint held
    /// before them.
    fn replayed_run(
        &mut self,
        name: &str,
        a: &Attach,
        replay: &Replaying,
        judged: Replayed,
    ) -> GateRun {
        let Replayed {
            core,
            missing_set_by,
            out,
        } = judged;
        let states = core.states();
        if !replay.resets.is_empty() && !states.is_empty() {
            self.stats.gates_reseeded += 1;
        }
        let mut reseeded = replay.reseeded.clone();
        reseeded.extend(missing_set_by);
        // An instance a reset point reseeded and nothing has moved since carries `set_by` none (Q-1392).
        reseeded.extend(states.into_iter().filter_map(|(key, (_, set_by))| {
            (set_by.due.is_none() && replay.resets.binary_search(&log_pos(set_by.at)).is_ok())
                .then_some((key, set_by))
        }));
        let restart = Frontier {
            at: a.at,
            now: core.frontier().now,
        };
        let mut run = GateRun::new(core);
        run.pre = Some(replay.snap.clone());
        run.reseeded = reseeded;
        run.restart = Some(restart);
        run.names = self.gate_names_of(name);
        run.names
            .extend(replay.names.iter().map(|(id, n)| (*id, n.clone())));
        run.deferred = out
            .into_iter()
            .filter(|t| a.confirmed.is_none_or(|g| !covers(&g, &t.id)))
            .map(|t| (t, true))
            .collect();
        if run.deferred.is_empty() {
            run.pre = Some(run.core.snapshot());
        } else {
            run.hold();
        }
        run
    }

    /// Whether a cursor write for `name` should carry a fresh checkpoint (design §4.3): the content's frontier is not
    /// the one last written, and a transition was confirmed since, none was written yet, this is the last write
    /// before a clean shutdown, or `conditions.checkpoint_interval` has passed. One the next start would refuse for its
    /// count of losses is replaced at once, unless the consumer has yet to confirm the reset point of such a loss.
    pub(super) fn checkpoint_wanted(&self, name: &str, last: bool, mono: i64) -> bool {
        let Some(rt) = self.consumers.get(name) else {
            return false;
        };
        let Some(run) = rt.gates.as_ref() else {
            return false;
        };
        // A new count in the file would leave the next start nothing to tell of.
        if rt.gate_lost.is_some() {
            return false;
        }
        let at = run
            .held
            .as_ref()
            .map_or(run.core.frontier(), Snapshot::frontier);
        let written = rt.checkpoint.as_deref().map(frontier_of);
        self.checkpoint_stale(name)
            || written != Some(at)
                && (rt.gate_dirty
                    || written.is_none()
                    || last
                    || rt
                        .checkpoint_at
                        .is_none_or(|t| mono.saturating_sub(t) >= self.gate_config.interval))
    }

    /// The checkpoint a cursor write carries: the held snapshot, or the core now when nothing is unconfirmed. Never
    /// after an unconfirmed transition (G5).
    pub(super) fn checkpoint_content(&mut self, name: &str) -> Option<Checkpoint> {
        let run = self.consumers.get_mut(name)?.gates.as_mut()?;
        let snap = match &run.held {
            Some(h) => h.clone(),
            None => {
                let s = run.core.snapshot();
                run.pre = Some(s.clone());
                s
            }
        };
        debug_assert!(
            run.outstanding
                .iter()
                .chain(run.deferred.iter().map(|(t, _)| t))
                .all(|t| after(&t.id, snap.frontier())),
            "G5: the checkpoint is after an unconfirmed transition"
        );
        let lost = self.gate_losses.at(log_pos(snap.frontier().at));
        Some(snap.to_checkpoint(&run.reseeded, lost))
    }
}

/// What a log entry is to `name`'s core.
fn gate_body(name: &str, e: &Entry, view: &crate::durable::routing::View) -> Body {
    match e {
        Entry::Routing(r) if r.consumer == name => match (r.op, &r.gate) {
            (RouteOp::Watch, Some(g)) => match &g.spec {
                Some(spec) => Body::Watch {
                    id: ConditionId(g.id),
                    gate: core_gate(spec, &view.registry),
                },
                None => Body::Other,
            },
            (RouteOp::Unwatch, Some(g)) => Body::Unwatch {
                id: ConditionId(g.id),
            },
            _ => Body::Other,
        },
        _ => Body::Other,
    }
}
