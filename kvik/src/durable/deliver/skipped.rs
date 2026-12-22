//! Condition transitions a consumer behind, or with a full queue, is not sent (`spec.md` §4 Overflow), counted in
//! `transitions_not_delivered` (Q-13232). The last one skipped of a funnel is counted only once it is known that the
//! consumer is not sent its state as it re-attaches, so no transition is counted both delivered and skipped.

use super::*;

impl Rt {
    /// Notes a transition of `funnel` to `state` that was not queued; returns how many are now known not delivered.
    pub(super) fn skip(&mut self, funnel: u32, state: MState, cause: TriggerCause) -> u64 {
        // The state of a transition noted already, held back once more.
        if cause == TriggerCause::Reattach {
            return 0;
        }
        u64::from(self.skipped.insert(funnel, state).is_some())
    }

    /// Settles the last transition skipped of `funnel` as the consumer re-attaches and is sent `sent`, if anything.
    pub(super) fn settle_skipped(&mut self, funnel: u32, sent: Option<&MState>) -> u64 {
        self.skipped
            .remove(&funnel)
            .map_or(0, |s| u64::from(sent != Some(&s)))
    }

    /// Settles every funnel for a resync that sends the states of `sent`: a state the consumer was last sent or, taken
    /// again, last confirmed is no news of a transition.
    pub(super) fn settle_resync(&mut self, sent: &BTreeMap<u32, MState>) -> u64 {
        let funnels: Vec<u32> = self.skipped.keys().copied().collect();
        funnels
            .into_iter()
            .map(|id| {
                let held = self.emitted.get(&id).cloned().or_else(|| {
                    let latch = self.latches.get(&id)?;
                    Some(super::confirm::state_in(latch.state))
                });
                let news = sent.get(&id).filter(|s| held.as_ref() != Some(s));
                self.settle_skipped(id, news)
            })
            .sum()
    }
}
