//! The losses the process found, met by the job (Q-1429, Q-2182, Q-13287): a discard answers those found before the
//! facts of its next nodes are read, a checkpoint those above the K it starts from. A recorded loss counts while no
//! batch of it was read whole (Q-13773); what the job itself reads may show that.

use std::sync::Arc;
use std::time::Duration;

use kvik_log::manifest::LostRange;
use kvik_log::writer::Position as LogPos;

use super::{Job, State};
use crate::durable::index::Stored;
use crate::durable::read::source::{Plan, each_row};
use crate::durable::read::view::View;
use crate::durable::reader::DurableReader;

/// The recorded losses the next nodes leave out ([`crate::durable::loss::Latch::left_out`]), and the latch's
/// `held_cleared` before the cut their facts are read at.
pub(super) struct Met {
    left_out: Arc<[LostRange]>,
    cleared: u64,
}

/// Tells the latch of the `rows` read from the log inside a recorded range: the start's scan or a reader may not have
/// come to them yet. A compacted copy's rows say nothing of the log (Q-10445).
pub(super) fn report(r: &DurableReader, v: &View, rows: &[Stored]) {
    if v.lost_ranges().is_empty() {
        return;
    }
    let log = rows
        .iter()
        .map(|s| s.position)
        .filter(|&p| !v.chunks().compacted(p));
    r.latch().read_rows(v.lost_ranges(), log);
}

/// [`each_row`] for the nodes, which then leave out the facts of every loss that stands during the read (Q-13777).
pub(super) fn each_folded_row(
    r: &DurableReader,
    v: &View,
    plan: &Plan,
    from: i64,
    to: i64,
    take: impl FnMut(Stored),
) -> Result<(), String> {
    r.latch().folds();
    each_row(r, v, plan, from, to, take).map_err(|e| e.to_string())?;
    r.latch().folds();
    Ok(())
}

impl Job {
    /// Whether a loss this run found, that no lost range of the manifest holds and no discard has answered for nodes
    /// of floor `floor`, begins at or below `k`.
    pub(super) fn lost_below(&self, k: LogPos, floor: u64) -> bool {
        self.latch
            .unanswered_below(&self.latch.recorded(), k, floor)
    }

    /// Discards the tree if its nodes may hold facts of a loss at or below its K, as recorded at the cut of `v` or as
    /// found; `found` and `cleared` are the latch's from before that cut was taken. True when nothing read before this
    /// call may enter the next root.
    pub(super) fn meet_losses(
        &self,
        st: &mut State,
        v: &View,
        (found, cleared): (Vec<(LogPos, LogPos)>, u64),
        now: Duration,
    ) -> Result<bool, String> {
        let left_out = self.latch.left_out(v.lost_ranges());
        let files = st.files.as_mut().expect("started");
        let root = files.root();
        let k = root.checkpoint;
        // An empty tree is not discarded, and needs no discard: only a walk in hand may have read the lost facts.
        let empty = root.parts.is_empty() && root.covered.is_empty();
        let unrecorded = self.lost_below(k, root.floor);
        let wall = self.env.clock.wall().0;
        let discarded = files
            .meet_losses(&left_out, unrecorded, wall, now)
            .map_err(|e| e.to_string())?;
        let anew = discarded || (empty && unrecorded);
        if anew {
            self.latch.answer(found, files.root().floor);
        } else {
            self.latch.answer_above(found, k);
        }
        // Facts a walk in hand read before then may be of a region lost or read whole since.
        if self.moved(st.met.as_ref(), v) || st.met.as_ref().is_some_and(|m| m.cleared != cleared) {
            st.fill = None;
        }
        st.met = Some(Met { left_out, cleared });
        Ok(anew)
    }

    /// Whether what the nodes leave out is no longer what `met` says, at the cut of `v`: facts read since the losses
    /// were met may enter no root, whose count would not be theirs.
    pub(super) fn moved(&self, met: Option<&Met>, v: &View) -> bool {
        met.is_some_and(|m| {
            let now = self.latch.left_out(v.lost_ranges());
            m.cleared != self.latch.held_cleared()
                || !(Arc::ptr_eq(&now, &m.left_out) || now == m.left_out)
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable::reader::facts::plan;
    use crate::durable::tree::tests::{Store, a_find};
    use crate::read::View as ReadView;
    use crate::types::Intent;

    /// Q-13777: the read took facts on both sides of the find.
    #[test]
    fn a_loss_found_during_a_read_for_the_nodes_and_withdrawn_after_it_stands_until_the_next_discard()
     {
        let mut st = Store::new_hand("found-during-a-read");
        st.emit(Intent::Normal, &[(1_800, Some(1.0)), (900, Some(2.0))]);
        let r = st.w.reader().unwrap();
        let v = r.snapshot().unwrap();
        let plan = plan(&r, &v, &[st.id], ReadView::Current).unwrap();
        let k = v.cut().durable;
        let latch = r.latch();
        let stands_after = |found_during: bool| {
            let mut rows = 0;
            each_folded_row(&r, &v, &plan, i64::MIN, i64::MAX, |_| {
                if rows == 0 && found_during {
                    latch.note(&[a_find(0, 1, 1)]);
                }
                rows += 1;
            })
            .unwrap();
            assert_eq!(rows, 2);
            latch.withdraw(1);
            latch.unanswered_below(&[], k, 0)
        };
        assert!(!stands_after(false));
        assert!(stands_after(true));
        r.end(v).unwrap();
        st.w.shutdown().unwrap();
    }
}
