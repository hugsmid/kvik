//! The losses the process found, met by the job (Q-1429, Q-2182, Q-13287): a discard answers those found before the
//! facts of its next nodes are read, a checkpoint those above the K it starts from.

use std::time::Duration;

use kvik_log::writer::Position as LogPos;

use super::{Job, State};
use crate::durable::read::view::View;

impl Job {
    /// Whether a loss this run found, that no lost range of the manifest held at the start and no discard has
    /// answered for nodes of floor `floor`, begins at or below `k`.
    pub(super) fn lost_below(&self, k: LogPos, floor: u64) -> bool {
        self.latch
            .unanswered_below(&self.latch.recorded(), k, floor)
    }

    /// Discards the tree if its nodes may hold facts of a loss at or below its K, as recorded at the cut of `v` or as
    /// found; `found` are the latch's ranges from before that cut was taken. True when nothing read before this call
    /// may enter the next root.
    pub(super) fn meet_losses(
        &self,
        st: &mut State,
        v: &View,
        found: Vec<(LogPos, LogPos)>,
        now: Duration,
    ) -> Result<bool, String> {
        let files = st.files.as_mut().expect("started");
        let root = files.root();
        let k = root.checkpoint;
        // An empty tree is not discarded, and needs no discard: only a walk in hand may have read the lost facts.
        let empty = root.parts.is_empty() && root.covered.is_empty();
        let unrecorded = self.lost_below(k, root.floor);
        let wall = self.env.clock.wall().0;
        let discarded = files
            .meet_losses(v.lost_ranges(), unrecorded, wall, now)
            .map_err(|e| e.to_string())?;
        let anew = discarded || (empty && unrecorded);
        if anew {
            self.latch.answer(found, files.root().floor);
        } else {
            self.latch.answer_above(found, k);
        }
        Ok(anew)
    }

    /// Discards the started tree because the log above K was released (A2.3 (e)).
    pub(super) fn discard_released(&self, st: &mut State, now: Duration) -> Result<(), String> {
        let found = self.latch.found_ranges();
        let files = st.files.as_mut().expect("started");
        files
            .discard(self.env.clock.wall().0, now)
            .map_err(|e| format!("tree start: {e}"))?;
        self.latch.answer(found, files.root().floor);
        self.arm_wake(files.root().checkpoint);
        Ok(())
    }
}
