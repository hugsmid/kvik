//! The generated histories of [`histories`](super::histories) with a backup attached: copies swapped in, objects lost
//! and found, uploads, the check of the bucket, and a bucket that goes away.

use kvik_model::engine::{ManifestOp, ManifestRecord, QuarantineCause};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, TestRunner};

use super::base::{FILES, LOWER, UPPER};
use super::histories::{self, Cover, World};
use super::*;
use crate::durable::repair_copy::COPY_WAIT;

#[derive(Clone, Copy, Debug)]
pub(super) enum Op {
    /// One of the histories without a backup.
    Fault(histories::Op),
    /// Every step of the repair from a copy that is due.
    CopySteps,
    /// One of them.
    CopyStep,
    /// A copy is swapped in for a lost file and the closing record of its loss is left to the turn.
    SwapHeldOpen,
    Uploads,
    BucketCheck,
    LoseObject(usize),
    FindObject(usize),
    Away(bool),
    /// A damaged file is recorded lost after the copy wait; the bucket then answers again or not.
    GiveUp(usize, bool),
    /// An object is lost and looked up three times over ten minutes, by the check of the bucket or by the swap.
    JudgedLost(usize, bool),
}

fn arb_op() -> impl Strategy<Value = Op> {
    let file = || 0..FILES;
    prop_oneof![
        22 => histories::arb_op_on_files().prop_map(Op::Fault),
        4 => Just(Op::CopySteps),
        2 => Just(Op::CopyStep),
        4 => Just(Op::SwapHeldOpen),
        3 => Just(Op::Uploads),
        2 => Just(Op::BucketCheck),
        2 => file().prop_map(Op::LoseObject),
        3 => file().prop_map(Op::FindObject),
        1 => Just(Op::Away(true)),
        3 => Just(Op::Away(false)),
        6 => (file(), any::<bool>()).prop_map(|(f, b)| Op::GiveUp(f, b)),
        4 => (file(), any::<bool>()).prop_map(|(f, c)| Op::JudgedLost(f, c)),
    ]
}

/// How many of the store's losses are closed as restored.
pub(super) fn restored(p: &Pair) -> usize {
    let closed =
        |l: &&LossReport| matches!(l.state, Some(LossState::Closed(Closed::Restored { .. })));
    p.w.losses().iter().filter(closed).count()
}

impl World {
    /// The state of the loss `role`'s file was last recorded lost under, if it ever was.
    fn loss_of(&self, role: usize) -> Option<Option<ModelState>> {
        let m = &self.p.twin.model;
        let losses = m.losses();
        let under = |r: &ManifestRecord| match r.op {
            ManifestOp::FileLost { file, identity, .. } if file == self.p.file(role).twin => losses
                .iter()
                .find(|l| l.identities().any(|i| i == identity)),
            _ => None,
        };
        let l = m.disk.manifest.iter().rev().find_map(under)?;
        Some(l.state)
    }

    /// The other file of run 4, once it was recorded lost, and the state of its loss.
    fn sibling(&self, role: usize) -> Option<(usize, Option<ModelState>)> {
        let other = match role {
            LOWER => UPPER,
            UPPER => LOWER,
            _ => return None,
        };
        Some((other, self.loss_of(other)?))
    }

    /// The other file of run 4, if its loss is open.
    fn sibling_lost(&self, role: usize) -> Option<usize> {
        let open = |s: &Option<ModelState>| !matches!(s, Some(ModelState::Closed(_)));
        self.sibling(role).filter(|(_, s)| open(s)).map(|(r, _)| r)
    }

    /// Whether a lookup may find, or has found, the object of `role`'s file absent.
    fn copy_in_doubt(&self, role: usize) -> bool {
        let (twin, d) = (self.p.file(role).twin, &self.p.twin.model.disk);
        !self.p.held(role) || self.p.twin.judged.contains(&twin) || d.judged_lost.contains(&twin)
    }

    /// Whether recording `role`'s file lost would meet a fault pinned by a test of its own: its copy or that of a file
    /// recorded under the same loss is not there (Q-13133), its loss was closed while it was back (Q-13134), or its
    /// finding is already seen (Q-13135).
    pub(super) fn held_back_by_its_copy(&self, role: usize) -> bool {
        if self.p.copies.is_none() {
            return false;
        }
        let m = self.p.twin.shown();
        let f = self.p.file(role).twin;
        let of = |c: QuarantineCause| c == QuarantineCause::Damaged;
        let last = self.p.twin.findings(f, of).last();
        let id = Corruption::File(f, last);
        let seen =
            m.disk.quarantined.contains(&f) && m.corruptions().iter().any(|c| c.id == id && c.seen);
        // A restored loss is open again once another file is lost under it.
        let sibling = self.sibling(role).map(|(r, _)| r);
        let taken = role == UPPER && self.p.damaged.contains(&LOWER) && self.copy_in_doubt(UPPER);
        let again = match self.loss_of(role) {
            Some(Some(ModelState::Closed(o))) => !matches!(o, ModelOutcome::Restored(_)),
            _ => false,
        };
        seen || taken
            || again
            || sibling.is_some_and(|r| self.copy_in_doubt(r) || self.copy_in_doubt(role))
    }

    /// Whether `LOWER`, damaged now, would give the loss of `UPPER` its own stage: the model takes that of any file
    /// holding the loss's first position (Q-13106).
    pub(super) fn takes_the_stage(&self, role: usize) -> bool {
        let backed = role == LOWER && self.p.copies.is_some();
        backed
            && self
                .sibling_lost(LOWER)
                .is_some_and(|r| self.copy_in_doubt(r))
    }

    fn damage_found(&mut self, role: usize) {
        self.p.damage(role);
        self.p.check(role);
    }

    fn copy_step(&mut self, cover: &mut Cover) -> CopyStep {
        let step = self.p.copy_step();
        match &step {
            CopyStep::Swapped { file, .. } => {
                self.lost.remove(&seen::role(&self.p.twin, file.file_id));
                cover.swapped += 1;
            }
            CopyStep::NoCopy { .. } => cover.judged_lost += 1,
            _ => {}
        }
        step
    }

    fn copy_steps(&mut self, cover: &mut Cover) {
        for _ in 0..4 * FILES {
            if self.copy_step(cover) == CopyStep::Idle {
                return;
            }
        }
        panic!("the repair from copies never waits");
    }

    /// The turn of the maintenance thread after its longest back-off.
    fn turn(&mut self) {
        self.p.pass(HOUR);
        if self.passed_over() {
            self.p.tick();
        } else {
            self.p.repair_turn();
        }
    }

    fn swap_held_open(&mut self, cover: &mut Cover) {
        let fetched = |w: &Self| w.p.copies.as_ref().unwrap().fetched;
        if fetched(self).is_none() {
            self.copy_step(cover);
        }
        let Some(role) = fetched(self) else {
            return;
        };
        // A copy fetched before the check judged it lost is not swapped in.
        let judged = self.p.twin.judged.contains(&self.p.file(role).twin);
        if !self.lost.contains(&role) || judged {
            self.copy_step(cover);
            return;
        }
        let before = restored(&self.p);
        self.p.hold_open(role);
        self.lost.remove(&role);
        cover.swapped += 1;
        assert_eq!(restored(&self.p), before);
        self.turn();
        cover.closed_by_turn += restored(&self.p) - before;
    }

    /// Takes the object of `role`'s file out of the bucket. Of live files at most one lacks its object: a damaged one
    /// holds up every upload queued behind it (Q-13131).
    fn lose_object(&mut self, role: usize) -> bool {
        let p = &self.p;
        let lacks = |r: usize| {
            let judged = p.twin.judged.contains(&p.file(r).twin);
            p.live(r) && (!p.held(r) || judged)
        };
        // Judged lost, `LOWER` would get a finding later than the one `UPPER` waits to be lost by (Q-13106).
        let late = role == LOWER && p.damaged.contains(&UPPER);
        let taken = role == UPPER && self.lost.contains(&UPPER) && p.damaged.contains(&LOWER);
        if !p.held(role)
            || late
            || taken
            || self.sibling_lost(role).is_some()
            || (0..FILES).any(lacks)
        {
            return false;
        }
        self.p.lose_object(role);
        true
    }

    fn give_up(&mut self, role: usize, back: bool, cover: &mut Cover) {
        let held_back = self.out_of_order(role) || self.held_back_by_its_copy(role);
        if self.lost.contains(&role) || held_back {
            return;
        }
        if self.intact(role) {
            self.damage_found(role);
        }
        self.p.away(true);
        self.copy_steps(cover);
        self.p.advance(COPY_WAIT);
        self.file_lost(role, cover);
        if back {
            self.p.away(false);
        }
    }

    fn judged_lost(&mut self, role: usize, by_check: bool, cover: &mut Cover) {
        if !self.lose_object(role) {
            return;
        }
        self.p.away(false);
        for _ in 0..3 {
            self.p.advance(MIN * 5);
            if by_check || self.intact(role) {
                cover.judged_lost += self.p.bucket_check().len();
            } else {
                self.copy_steps(cover);
            }
        }
    }

    pub(super) fn step(&mut self, op: Op, cover: &mut Cover) {
        match op {
            Op::Fault(histories::Op::Turn) => self.turn(),
            Op::Fault(op) => return self.apply(op, cover),
            Op::CopySteps => self.copy_steps(cover),
            Op::CopyStep => drop(self.copy_step(cover)),
            Op::SwapHeldOpen => self.swap_held_open(cover),
            Op::Uploads => cover.reuploaded += self.p.uploads().len(),
            Op::BucketCheck => cover.judged_lost += self.p.bucket_check().len(),
            Op::LoseObject(role) => drop(self.lose_object(role)),
            Op::FindObject(role) if !self.p.held(role) => self.p.find_object(role),
            Op::FindObject(_) => {}
            Op::Away(on) => self.p.away(on),
            Op::GiveUp(role, back) => self.give_up(role, back, cover),
            Op::JudgedLost(role, by_check) => self.judged_lost(role, by_check, cover),
        }
        self.watch(cover);
    }
}

pub(super) fn run(ops: &[Op], cover: &mut Cover) {
    let mut w = World::new(Base::Copied);
    for op in ops {
        w.step(*op, cover);
    }
    let repair = w.p.config.repair;
    w.p.restart_after(repair, |_| ());
}

/// As [`histories`] compares, with what the backup says of each file's copy.
#[test]
fn the_durable_store_equals_the_model_over_generated_faults_with_a_bucket() {
    // At most 2,500 cases: one takes about 0.1 s, and the deep job has 30 minutes.
    let config = Config::default();
    let mut runner = TestRunner::new(Config {
        cases: config.cases.min(2_500),
        failure_persistence: None,
        ..config
    });
    let ops = proptest::collection::vec(arb_op(), 1..24);
    let case = |ops: Vec<Op>| {
        run(&ops, &mut Cover::default());
        Ok(())
    };
    runner.run(&ops, case).unwrap();
}

#[test]
fn generated_faults_with_a_bucket_reach_copying_restored_and_an_object_judged_lost() {
    let mut runner = TestRunner::deterministic();
    let strat = proptest::collection::vec(arb_op(), 16..24);
    let mut cover = Cover::default();
    for _ in 0..40 {
        let ops = strat.new_tree(&mut runner).unwrap().current();
        run(&ops, &mut cover);
    }
    eprintln!("{cover:?}");
    let least = [
        cover.copying,
        cover.restored,
        cover.judged_lost,
        cover.swapped,
        cover.reuploaded,
        cover.refused,
        cover.awaiting_operator,
    ];
    assert!(least.iter().all(|n| *n >= 10), "{cover:?}");
    assert!(cover.closed_by_turn > 0, "{cover:?}");
}
