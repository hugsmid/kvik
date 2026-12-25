//! What a fault means to the consumers (`spec.md` §3 Write or sync failure, §4 Timers; Q-13321, Q-13322): each is
//! given what is ready, then what its timers still owe, and then its end. No batch commits after a fault, so what the
//! timers owe is bounded from the instant the fault was first seen.

use kvik_log::writer::{Fault as LogFault, Watch};
use kvik_model::condition::{Condition, Runner};
use kvik_model::gate::{Gate, Input, Kind};

use super::hub::{Hub, lock};
use super::{Ctx, Deliverer};
use crate::durable::routing::{FunnelRec, model_condition};
use crate::durable::windows::params;
use crate::error::Fault;
use crate::series::Timing;

/// Whether a fault ends the consumers: all but the read-only state that ends by itself (`spec.md` §7 Manifest).
pub(crate) fn ends_consumers(f: &Fault) -> bool {
    match f {
        Fault::ManifestCorrupt { .. } => false,
        Fault::Io { .. }
        | Fault::SyncFailed { .. }
        | Fault::NoSpace { .. }
        | Fault::Drill
        | Fault::Superseded { .. } => true,
    }
}

/// A staleness limit at or above this stands for a series without one: it never passes.
const NEVER: i64 = i64::MAX / 4;

impl Hub {
    /// The store's fault: its own, that of a cursor file or the log's.
    pub(crate) fn fault(&self) -> Option<LogFault> {
        self.own_fault
            .get()
            .and_then(|f| lock(f).clone())
            .or_else(|| lock(&self.fault).clone())
            .or_else(|| self.watch()?.fault())
    }

    /// Whether anything may still come to a consumer that has nothing ready, on a store with a fault, once the timers
    /// due have run: at its own confirmation, at the end of a write of its cursor file, or from a timer.
    pub(crate) fn owes(&self, d: &Deliverer, name: &str, ctx: &Ctx<'_>) -> bool {
        d.owes(name, self.writes().pending(name), ctx)
    }

    /// Wakes every consumer waiting: for a fault, set before the call.
    pub(crate) fn wake_all(&self) {
        self.run(|d, _| d.wake_all = true);
    }

    /// A pass of the `kvik-deliver` thread over a store with a fault: every consumer waiting is woken when it is first
    /// `seen`, and later each one nothing is owed any more.
    pub(super) fn watch_fault(&self, d: &mut Deliverer, seen: &mut bool, ctx: &Ctx<'_>) {
        let faulted = self.fault().is_some();
        d.note_fault(faulted, ctx);
        d.wake_all |= faulted && !*seen;
        *seen = faulted;
        if faulted {
            let over: Vec<String> = d
                .wakers
                .keys()
                .filter(|n| !self.owes(d, n, ctx))
                .cloned()
                .collect();
            for name in over {
                d.changed(&name);
            }
        }
    }
}

impl Deliverer {
    /// Has the next turn that wakes anyone wake every consumer waiting.
    pub(crate) fn wake_all_next(&mut self) {
        self.wake_all = true;
    }

    /// Keeps the instant a fault was first seen.
    pub(crate) fn note_fault(&mut self, faulted: bool, ctx: &Ctx<'_>) {
        if faulted {
            self.faulted.get_or_insert(ctx.stamp());
        } else {
            self.faulted = None;
        }
    }

    /// A cursor file write failed: nothing further is delivered (Q-13322).
    pub(crate) fn cursor_failed(&self) -> bool {
        self.failed
    }

    /// [`Hub::owes`]; `writing`: a write of its cursor file runs or is waited for.
    fn owes(&self, name: &str, writing: bool, ctx: &Ctx<'_>) -> bool {
        let Some(rt) = self.consumers.get(name).filter(|_| !self.failed) else {
            return false;
        };
        if rt.closing.is_some() {
            return writing && !rt.refused;
        }
        let full = rt.gate.is_some() || rt.unconfirmed.len() >= self.capacity;
        if full && (!rt.queue.is_empty() || rt.behind.is_some()) {
            return true;
        }
        let Some(since) = self.faulted else {
            return true;
        };
        // No thread runs the timers any more.
        if ctx.watch.is_some_and(Watch::stopped) {
            return false;
        }
        let gone = (ctx.mono - since.mono).min(ctx.now - since.now);
        gone < self
            .funnels_end(name, since.now, gone)
            .max(self.gates_end(name, since.now))
    }

    /// How long after `since` the last fact of a series ahead of it takes effect, 0 with none ahead.
    fn ahead(&self, series: u32, since: i64) -> i64 {
        let Some(latest) = self.recent.latest(series) else {
            return 0;
        };
        let length = self
            .view
            .registry
            .get(series)
            .and_then(|s| params(&s.def).interval)
            .map_or(0, |i| i.length);
        latest.saturating_add(length).saturating_sub(since).max(0)
    }

    /// How long a series' last reading may still count in a window after it took effect, beyond the window's width.
    fn credit(&self, series: u32) -> i64 {
        let s = self.view.registry.get(series);
        s.and_then(|s| s.def.staleness).unwrap_or(0)
    }

    /// How long after `since` a condition funnel of the consumer may last fire, `gone` having passed.
    fn funnels_end(&self, name: &str, since: i64, gone: i64) -> i64 {
        let runners = self.consumers.get(name).map(|rt| &rt.runners);
        self.view
            .funnels(name)
            .map(|(id, f)| {
                let fired = runners.and_then(|r| r.get(&id)).is_some_and(Runner::active);
                self.funnel_end(f, fired, since, gone).unwrap_or(0)
            })
            .max()
            .unwrap_or(0)
    }

    fn funnel_end(&self, f: &FunnelRec, fired: bool, since: i64, gone: i64) -> Option<i64> {
        let s = f.condition_series()?;
        let timing = self.view.registry.get(s)?.spec.timing;
        let ahead = self.ahead(s, since);
        // One that fired stays so until a fact it reads takes effect.
        let settled = fired && ahead <= gone;
        let cond = model_condition(f.condition.as_ref()?, &self.view.registry, s);
        if let Condition::StaleFor { staleness, n } = cond {
            let limit = staleness.saturating_add(n);
            return match timing {
                _ if settled || staleness >= NEVER => None,
                Timing::Scheduled => Some(ahead.saturating_add(limit)),
                _ => Some(limit),
            };
        }
        let held = match cond {
            Condition::HeldFor { n, .. } => n,
            _ => 0,
        };
        match &f.operator {
            Some(op) => {
                let window = op.width.saturating_add(self.credit(s)).saturating_add(1);
                Some(ahead.saturating_add(window).saturating_add(held))
            }
            None if settled || timing == Timing::Forecast => None,
            None => Some(ahead.saturating_add(held)),
        }
    }

    /// How long after `since` a gate of the consumer may last move. A window gate has a timer due at every cadence for
    /// ever, so a timer due is no measure of it.
    fn gates_end(&self, name: &str, since: i64) -> i64 {
        let run = self.consumers.get(name).and_then(|rt| rt.gates.as_ref());
        let Some(run) = run.filter(|r| r.core.next_due().is_some()) else {
            return 0;
        };
        let states = run.core.states();
        self.gates_in_force(name)
            .iter()
            .map(|(id, gate)| {
                let series = states.keys().filter(|k| k.0 == *id).map(|k| k.1.0);
                let (mut ahead, mut credit) = (0, 0);
                for s in series {
                    ahead = ahead.max(self.ahead(s, since));
                    credit = credit.max(self.credit(s));
                }
                ahead.saturating_add(gate_end(gate, credit))
            })
            .max()
            .unwrap_or(0)
    }
}

/// How long after the last fact of its series took effect a gate may last move.
fn gate_end(gate: &Gate, credit: i64) -> i64 {
    let hold = match &gate.kind {
        Kind::Levels(ls) => {
            let holds = ls.iter().map(|l| l.hold_up.max(l.hold_down));
            holds.max().unwrap_or(0)
        }
        Kind::Set {
            hold_on, hold_off, ..
        } => *hold_on.max(hold_off),
        Kind::Change { .. } => 0,
    };
    let window = match &gate.input {
        Input::Value => 0,
        // Judged at the whole multiples of its cadence.
        Input::Window(w) => w.width.saturating_add(w.cadence).saturating_add(credit),
    };
    hold.saturating_add(window)
        .max(gate.stale_after.unwrap_or(0))
}

#[cfg(test)]
mod tests;
