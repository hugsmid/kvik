//! `Store::settle` (Q-3450): the caller's thread runs the job's pending work without the
//! rest or the cap until the root's checkpoint reaches the durable cut read when the call began (S-1). It runs the
//! units the paced steps run, one task in hand at a time, so its writes and crash points are theirs (S-2); the paced
//! steps stand aside meanwhile and resume, under the cap, when it ends (S-3).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use kvik_log::writer::Position as LogPos;

use super::maintain::backfill_next;
use super::work::{Budget, InHand, Task};
use super::{Job, RETRY, STEP_WORK, State};
use crate::durable::lock;

/// The wait a paced step asks for while a settle runs.
pub(crate) const PACED_WAIT: Duration = Duration::from_secs(1);

/// Why a settle ended without reaching its cut.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Unsettled {
    /// The store is shutting down or dropped.
    Closed,
    /// A start or checkpoint failed; the paced job retries it as after any failure.
    Failed(String),
}

/// The settle in progress, if any, and the outcome of the last, for the calls that joined it.
#[derive(Default)]
pub(super) struct Settle {
    running: AtomicBool,
    rounds: Mutex<Rounds>,
    ended: Condvar,
}

#[derive(Default)]
struct Rounds {
    round: u64,
    driving: bool,
    last: Option<(u64, Result<(), Unsettled>)>,
}

impl Settle {
    pub(super) fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

/// Ends a round on every exit, a panic included: paced steps resume and the joiners are told (Q-3550).
struct Ending<'a> {
    settle: &'a Settle,
    round: u64,
    out: Option<Result<(), Unsettled>>,
}

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        self.settle.running.store(false, Ordering::SeqCst);
        let out = self
            .out
            .take()
            .unwrap_or_else(|| Err(Unsettled::Failed("settle panicked".into())));
        let mut g = lock(&self.settle.rounds);
        g.driving = false;
        g.last = Some((self.round, out));
        drop(g);
        self.settle.ended.notify_all();
    }
}

/// What one batch of a settle did.
enum Batch {
    Closed,
    More,
    Reached,
    Failed(String),
}

impl Job {
    /// Brings the root's checkpoint up to the durable cut read now, at full duty; a call while another runs waits for
    /// it, shares its failure, and otherwise goes on to its own cut. `closed` tells it the store is closing.
    pub(crate) fn settle(&self, closed: &dyn Fn() -> bool) -> Result<(), Unsettled> {
        let mut g = lock(&self.settle.rounds);
        while g.driving {
            let round = g.round;
            g = self
                .settle
                .ended
                .wait_while(g, |r| r.driving && r.round == round)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((r, Err(e))) = &g.last
                && *r == round
            {
                return Err(e.clone());
            }
        }
        g.driving = true;
        g.round += 1;
        let mut end = Ending {
            settle: &self.settle,
            round: g.round,
            out: None,
        };
        self.settle.running.store(true, Ordering::SeqCst);
        drop(g);
        // A caller that waited reads its cut now, later than its call began: S-1 holds a fortiori.
        let out = self
            .settle_target(closed)
            .and_then(|target| self.drive(target, closed));
        end.out = Some(out.clone());
        out
    }

    /// The durable cut of a view read after the call began.
    fn settle_target(&self, closed: &dyn Fn() -> bool) -> Result<LogPos, Unsettled> {
        if closed() {
            return Err(Unsettled::Closed);
        }
        let readers = self
            .readers
            .get()
            .ok_or_else(|| Unsettled::Failed("tree reader: none".into()))?;
        let r = readers(true)
            .map_err(|e| Unsettled::Failed(format!("tree reader: {e}")))?
            .ok_or(Unsettled::Closed)?;
        let v = r
            .snapshot()
            .map_err(|e| Unsettled::Failed(format!("tree cut: {e}")))?;
        let target = v.cut().durable;
        let _ = r.end(v);
        Ok(target)
    }

    fn drive(&self, target: LogPos, closed: &dyn Fn() -> bool) -> Result<(), Unsettled> {
        let mono = || Duration::from_nanos(self.env.clock.monotonic().0);
        let (base, began) = (lock(&self.state).last_step, mono());
        loop {
            if closed() {
                return Err(Unsettled::Closed);
            }
            let now = base + mono().saturating_sub(began);
            let mut st = lock(&self.state);
            let batch = self.settle_batch(&mut st, target, now, closed);
            self.publish(&st);
            drop(st);
            match batch {
                Batch::Closed => return Err(Unsettled::Closed),
                Batch::More => std::thread::yield_now(),
                Batch::Reached => return Ok(()),
                Batch::Failed(e) => return Err(Unsettled::Failed(e)),
            }
        }
    }

    /// Units for one [`STEP_WORK`], with no rest and no cap, until the root reaches `target` and serves what it covers
    /// whole: no backfill left and no floor rebuilding (S-1). Below `target` a maintenance pass is dropped (at no loss,
    /// as for a due checkpoint) for a checkpoint at a new cut; at it, the pass runs on to its backfill's end.
    fn settle_batch(
        &self,
        st: &mut State,
        target: LogPos,
        now: Duration,
        closed: &dyn Fn() -> bool,
    ) -> Batch {
        // Under the lock the stopping step also takes, so no batch runs after it.
        if closed() {
            return Batch::Closed;
        }
        #[cfg(test)]
        crate::durable::pause::at(&self.dir, crate::durable::pause::Point::SettleBatch);
        let synced = self
            .marks
            .get()
            .map(|w| w.mark_synced())
            .unwrap_or_default();
        if let Err(e) = self.started_in(st, synced, now) {
            return Batch::Failed(e);
        }
        let wall = self.env.clock.wall().0;
        let budget = Budget::new(self.work_now(), STEP_WORK);
        loop {
            let root = st.files.as_ref().expect("started").root();
            let at_cut = root.checkpoint >= target;
            if at_cut
                && st.fill.is_none()
                && backfill_next(root, wall).is_none()
                && !root.floors.iter().any(|f| f.rebuilding)
                && !self.dirty.rebuild_marked()
                && !self.dirty.relisted()
            {
                return Batch::Reached;
            }
            let maintaining = st
                .task
                .as_ref()
                .map(|h| matches!(h.task, Task::Maintain(_)));
            match maintaining {
                Some(false) => {
                    if !self.run_unit(st, now) {
                        return Batch::Failed(st.failed.clone().unwrap_or_default());
                    }
                }
                Some(true) if at_cut => {
                    if !self.run_unit(st, now) {
                        return Batch::Failed(st.failed.clone().unwrap_or_default());
                    }
                }
                _ => {
                    st.task = None;
                    match self.begin_checkpoint(st, synced, now, false) {
                        Ok(ck) => {
                            let ck = ck.expect("a reader is opened when not stopping");
                            st.task = Some(InHand::new(Task::Checkpoint(Box::new(ck)), now, false));
                            self.unit_done();
                        }
                        Err(e) => {
                            st.failed = Some(e.clone());
                            st.due = Some(now + RETRY);
                            return Batch::Failed(e);
                        }
                    }
                }
            }
            if !budget.admits(self.work_now(), Duration::ZERO, false) {
                return Batch::More;
            }
        }
    }
}
