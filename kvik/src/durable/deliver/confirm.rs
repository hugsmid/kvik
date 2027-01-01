//! Confirmations and cursor files (`spec.md` §4 Consumer state, At-least-once; `format.md` A.15): a confirmation
//! moves the cursor and the latches; the cursor file holds them with the last reset point confirmed.
//!
//! A cursor file is written when a confirmation changes a latch's state or confirms a resync carrying
//! `forget_above` (at once, before anything further is delivered), otherwise at most once a second (at a
//! confirmation, and by the `kvik-deliver` thread), and at clean shutdown. It never names a position above the last
//! synced mark: a write that would forces a mark sync first, and is skipped if the mark could not be synced past it.
//! One failed write or sync is never retried: the store is read-only from then on (`spec.md` §3). The files are
//! written in [`super::cursors`], with no lock held.

use std::collections::BTreeMap;

use kvik_log::cursor::{Latch, LatchState};
use kvik_log::writer::Position as LogPos;
use kvik_model::condition::ConditionState as MState;

use super::cursors::Due;
use super::{Deliverer, Out, before};
use crate::backend::Error;
use crate::consume::{ConditionState, DeliveryId};

pub(super) fn state_in(l: LatchState) -> MState {
    match l {
        LatchState::Active(b) => MState::Active(b),
        LatchState::Value(v) => MState::Value(v),
    }
}

fn state_log(s: &MState) -> LatchState {
    match s {
        MState::Active(b) => LatchState::Active(*b),
        MState::Value(v) => LatchState::Value(*v),
    }
}

pub(super) fn state_out(s: &MState) -> ConditionState {
    match s {
        MState::Active(true) => ConditionState::True,
        MState::Active(false) => ConditionState::False,
        MState::Value(v) => ConditionState::Value(*v),
    }
}

impl Deliverer {
    /// Confirms a delivery and every delivery handed out before it (`docs/api.md` `Consumer::confirm`): the cursor
    /// moves to the highest position among them and each condition state they carry becomes its funnel's latch. A
    /// resync is confirmed by its last part. Returns when the cursor file is due to be written.
    pub(super) fn confirm(&mut self, name: &str, id: DeliveryId) -> Result<Option<Due>, Error> {
        self.bound(name)?;
        self.writable()?;
        let rt = self.consumers.get_mut(name).expect("bound above");
        if let DeliveryId::Resync { part } = id {
            if rt.gate != Some(part) {
                // Confirmed again while the file naming it is written.
                return Ok(rt.closing.map(|_| Due::Now));
            }
            rt.gate = None;
        }
        let n = rt
            .unconfirmed
            .iter()
            .rposition(|o| o.id == id)
            .ok_or(Error::BadConfirm)?
            + 1;
        let done: Vec<Out> = rt.unconfirmed.drain(..n).collect();
        let gate = done.iter().filter_map(|o| o.gate).next_back();
        // The condition funnels in force, only when a confirmed delivery carries a condition state.
        let funnels: BTreeMap<u32, LogPos> = if done.iter().any(|o| !o.latches.is_empty()) {
            self.view
                .funnels(name)
                .filter(|(_, f)| f.condition.is_some())
                .map(|(id, f)| (id, f.incarnation))
                .collect()
        } else {
            BTreeMap::new()
        };
        let mut forced = false;
        let mut latch_changed = false;
        for o in &done {
            for (f, inc, st) in &o.latches {
                if funnels.get(f) == Some(inc) {
                    let state = state_log(st);
                    latch_changed |= rt
                        .latches
                        .get(f)
                        .is_none_or(|l| l.incarnation != *inc || l.state != state);
                    rt.latches.insert(
                        *f,
                        Latch {
                            funnel: *f,
                            incarnation: *inc,
                            emitted: o.position,
                            state,
                        },
                    );
                }
            }
            if o.reset {
                rt.reset = Some(o.position);
            }
            forced |= o.forced;
            if o.forced {
                rt.forget = None;
                rt.gate_lost = None;
            }
            let to = match rt.passes_from.filter(|f| *f <= o.position) {
                Some(_) if matches!(o.id, DeliveryId::Resync { .. }) => {
                    rt.passes_from = None;
                    o.position
                }
                Some(from) => before(from),
                None => o.position,
            };
            rt.cursor = rt.cursor.max(to);
        }
        rt.touch();
        if forced {
            // Nothing further is delivered until the cursor file naming the resync's id is synced
            // ([`Deliverer::cursor_done`]).
            rt.closing = Some(rt.changes);
        }
        rt.gate_dirty |= gate.is_some();
        let gated = gate.is_some();
        if let Some(g) = gate {
            self.gate_confirm(name, g);
        }
        // Only this consumer's own poll can wait on what a confirm frees: room in its queue or the end of a pause.
        self.changed(name);
        // A latch whose state changed, or a gate confirmation (a transition, or a resync's frontier over replayed
        // ones), is written at once (Q-132, spec §6 Gates, Q-2220), anything else at most once a second.
        Ok(Some(if forced || latch_changed || gated {
            Due::Now
        } else {
            Due::Timed
        }))
    }
}
