//! The generated histories of [`histories`](super::histories) with a backup attached: copies swapped in, objects lost
//! and found, uploads, the check of the bucket, and a bucket that goes away.

use kvik_model::engine::{ManifestOp, ManifestRecord, QuarantineCause};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, TestRunner};

use super::base::{FILES, LOWER, ONE, TWO, UPPER};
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
    /// A file is recorded lost, the bucket answers again, and a try finds its object absent.
    Absent(usize),
    /// An object the check judged lost is in the bucket again, and the check looks it up.
    AnswersAgain(usize),
}

fn arb_op() -> impl Strategy<Value = Op> {
    let file = || 0..FILES;
    prop_oneof![
        // Without the damaged tail: no turn closes its loss before the bucket was asked for the segment it is in, and
        // the harness asks for compacted files alone.
        30 => histories::arb_op_on_files().prop_map(Op::Fault),
        4 => Just(Op::CopySteps),
        2 => Just(Op::CopyStep),
        4 => Just(Op::SwapHeldOpen),
        8 => Just(Op::Uploads),
        2 => Just(Op::BucketCheck),
        2 => file().prop_map(Op::LoseObject),
        3 => file().prop_map(Op::FindObject),
        1 => Just(Op::Away(true)),
        3 => Just(Op::Away(false)),
        6 => (file(), any::<bool>()).prop_map(|(f, b)| Op::GiveUp(f, b)),
        8 => (file(), any::<bool>()).prop_map(|(f, c)| Op::JudgedLost(f, c)),
        2 => file().prop_map(Op::Absent),
        4 => file().prop_map(Op::AnswersAgain),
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
    /// recorded under the same loss is not there (Q-13133), or its finding is already seen (Q-13135).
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
        let sibling = self.sibling(role).map(|(r, _)| r);
        let taken = role == UPPER && self.p.damaged.contains(&LOWER) && self.copy_in_doubt(UPPER);
        seen || taken || sibling.is_some_and(|r| self.copy_in_doubt(r) || self.copy_in_doubt(role))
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
        self.p.repair_turn();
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

    /// Takes the object of `role`'s file out of the bucket. Of live files at most one lacks its object
    /// (Q-13131).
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

    fn bucket_check(&mut self, cover: &mut Cover) {
        let before = self.p.twin.judged.len();
        let judged = self.p.bucket_check().len();
        cover.judged_lost += judged;
        cover.answered_again += before + judged - self.p.twin.judged.len();
    }

    fn judged_lost(&mut self, role: usize, by_check: bool, cover: &mut Cover) {
        if !self.lose_object(role) {
            return;
        }
        self.p.away(false);
        for _ in 0..3 {
            self.p.advance(MIN * 5);
            if by_check || self.intact(role) {
                self.bucket_check(cover);
            } else {
                self.copy_steps(cover);
            }
        }
    }

    fn find_object(&mut self, role: usize) {
        if !self.p.held(role) {
            self.p.find_object(role);
        }
    }

    fn absent(&mut self, role: usize, cover: &mut Cover) {
        self.give_up(role, true, cover);
        if self.lose_object(role) {
            self.p.advance(TICK);
            self.copy_step(cover);
        }
    }

    fn answers_again(&mut self, role: usize, cover: &mut Cover) {
        self.judged_lost(role, true, cover);
        self.find_object(role);
        self.p.advance(MIN);
        self.bucket_check(cover);
    }

    pub(super) fn step(&mut self, op: Op, cover: &mut Cover) {
        match op {
            Op::Fault(histories::Op::Turn) => self.turn(),
            Op::Fault(op) => return self.apply(op, cover),
            Op::CopySteps => self.copy_steps(cover),
            Op::CopyStep => drop(self.copy_step(cover)),
            Op::SwapHeldOpen => self.swap_held_open(cover),
            Op::Uploads => cover.reuploaded += self.p.uploads().len(),
            Op::BucketCheck => self.bucket_check(cover),
            Op::LoseObject(role) => drop(self.lose_object(role)),
            Op::FindObject(role) => self.find_object(role),
            Op::Away(on) => self.p.away(on),
            Op::GiveUp(role, back) => self.give_up(role, back, cover),
            Op::JudgedLost(role, by_check) => self.judged_lost(role, by_check, cover),
            Op::Absent(role) => self.absent(role, cover),
            Op::AnswersAgain(role) => self.answers_again(role, cover),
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

/// Q-13684, as generated: the file damaged again is then recorded lost.
#[test]
fn a_file_back_and_damaged_again_before_its_sibling_is_back_is_lost_again_under_the_open_loss() {
    let ops = [
        Op::GiveUp(LOWER, false),
        Op::GiveUp(UPPER, true),
        Op::SwapHeldOpen,
        Op::CopyStep,
        Op::GiveUp(LOWER, false),
    ];
    run(&ops, &mut Cover::default());
}

/// Q-13850, as generated: the times a loss could not find beside a damaged file stay once that file is back.
#[test]
fn the_times_kept_at_a_loss_beside_a_damaged_file_stay_once_that_file_is_back() {
    let ops = [
        Op::Fault(histories::Op::Damage(3, false)),
        Op::GiveUp(4, true),
        Op::CopySteps,
    ];
    run(&ops, &mut Cover::default());
}

/// Q-11334: the first damaged file a start meets under a loss's range does not hide the next.
#[test]
fn a_start_names_every_damaged_file_under_a_lost_range_not_the_first_alone() {
    let ops = [
        Op::GiveUp(LOWER, true),
        Op::SwapHeldOpen,
        Op::Fault(histories::Op::Restart),
        Op::Fault(histories::Op::Damage(LOWER, false)),
        Op::Fault(histories::Op::Damage(UPPER, true)),
    ];
    run(&ops, &mut Cover::default());
}

/// Q-13717: the finding of the file already back is not seen either.
#[test]
fn naming_a_loss_with_one_file_back_and_the_copy_of_the_other_coming_sees_nothing() {
    let ops = [
        Op::Absent(UPPER),
        Op::FindObject(UPPER),
        Op::Absent(LOWER),
        Op::SwapHeldOpen,
        Op::Fault(histories::Op::AckLosses),
    ];
    let mut cover = Cover::default();
    run(&ops, &mut cover);
    assert_eq!((cover.swapped, cover.closed_by_turn), (1, 0));
}

/// Q-13129: the store reports the loss from the first position of `UPPER`, which `LOWER`, back, does not serve.
#[test]
fn a_loss_open_for_a_file_damaged_again_alone_starts_at_that_file() {
    let ops = [
        Op::GiveUp(UPPER, false),
        Op::Fault(histories::Op::Damage(TWO, false)),
        Op::JudgedLost(TWO, false),
        Op::GiveUp(LOWER, false),
        Op::Fault(histories::Op::Damage(UPPER, false)),
        Op::GiveUp(ONE, true),
        Op::CopySteps,
    ];
    run(&ops, &mut Cover::default());
}

/// Q-13134: the operator closed the loss before `LOWER` was lost again, and its copy back closes nothing.
#[test]
fn a_loss_opened_again_by_a_file_lost_twice_stays_open_for_its_sibling_once_that_file_is_back() {
    let mut w = World::new(Base::Copied);
    for op in [
        Op::GiveUp(UPPER, false),
        Op::GiveUp(LOWER, true),
        Op::SwapHeldOpen,
        Op::Fault(histories::Op::AckLosses),
        Op::GiveUp(LOWER, true),
        Op::CopyStep,
        Op::CopyStep,
    ] {
        w.step(op, &mut Cover::default());
    }
    assert!(w.p.live(LOWER) && !w.p.live(UPPER));
    for l in only_loss(&w.p) {
        assert!(!l.acknowledged, "{l:?}");
    }
    let repair = w.p.config.repair;
    w.p.restart_after(repair, |_| ());
    // The operator gave the copy of `UPPER` up (Q-246), and is asked again once the wait has passed.
    for op in [histories::Op::Days(1), histories::Op::Tick] {
        w.step(Op::CopySteps, &mut Cover::default());
        w.step(Op::Fault(op), &mut Cover::default());
    }
    assert!(!w.p.live(UPPER));
    assert_eq!(w.p.state(), LossState::AwaitingOperator);
    w.step(Op::Fault(histories::Op::AckLosses), &mut Cover::default());
    assert_eq!(w.p.state(), LossState::Closed(Closed::Operator));
}

/// Q-13684: the loss is closed at the swap of the file damaged again, not at that of the last one lost.
#[test]
fn a_loss_of_two_files_stays_open_while_the_first_one_back_is_damaged_again() {
    let mut cover = Cover::default();
    let mut w = World::new(Base::Copied);
    for op in [
        Op::GiveUp(LOWER, false),
        Op::GiveUp(UPPER, true),
        Op::SwapHeldOpen,
        Op::CopyStep,
    ] {
        w.step(op, &mut cover);
    }
    w.damage_found(LOWER);
    w.p.away(true);
    w.copy_steps(&mut cover);
    assert!(w.p.live(LOWER) && w.p.live(UPPER));
    assert!(w.p.damaged.contains(&LOWER));
    let waits = |w: &World| {
        matches!(
            w.p.state(),
            LossState::AwaitingResend { .. } | LossState::AwaitingOperator
        )
    };
    assert!(waits(&w), "{:?}", w.p.state());
    let repair = w.p.config.repair;
    w.p.restart_after(repair, |_| ());
    assert!(waits(&w), "{:?}", w.p.state());
    w.step(Op::Away(false), &mut cover);
    w.p.advance(TICK);
    w.step(Op::CopySteps, &mut cover);
    let restored = LossState::Closed(Closed::Restored { positions: 10 });
    assert_eq!(w.p.state(), restored);
    w.p.restart_after(repair, |_| ());
    assert_eq!(w.p.state(), restored);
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
        cover.answered_again,
        cover.refused,
        cover.awaiting_operator,
    ];
    assert!(least.iter().all(|n| *n >= 10), "{cover:?}");
    assert!(cover.closed_by_turn > 0, "{cover:?}");
}

/// Q-1108: the report is down to the range acknowledged before the loss grew; the loss is not.
#[test]
fn a_loss_grown_after_it_was_acknowledged_stays_open_once_the_file_it_grew_by_is_back() {
    let mut w = World::new(Base::Copied);
    for op in [
        Op::GiveUp(UPPER, false),
        Op::Fault(histories::Op::AckLosses),
        Op::GiveUp(LOWER, false),
        Op::Away(false),
        Op::Fault(histories::Op::AckCorruptions),
        Op::CopySteps,
    ] {
        w.step(op, &mut Cover::default());
    }
    assert!(w.p.live(LOWER) && !w.p.live(UPPER));
    let (first, last) = w.p.range(UPPER);
    let repair = w.p.config.repair;
    for restarted in [false, true] {
        if restarted {
            w.p.restart_after(repair, |_| ());
        }
        let reader = settled(|| w.p.reader()?.losses().map_err(|e| e.to_string()));
        for losses in [w.p.w.losses(), reader] {
            let [l] = &losses[..] else {
                panic!("{losses:?}");
            };
            assert_eq!((l.first, l.last), (Some(first), Some(last)));
            assert!(!l.acknowledged, "{l:?}");
        }
    }
}

/// Both files of run 4 recorded lost, `LOWER` back from its copy and that of `UPPER` judged lost.
fn back_in_part_with_no_other_copy() -> World {
    let mut w = World::new(Base::Copied);
    for op in [Op::GiveUp(UPPER, false), Op::GiveUp(LOWER, false)] {
        w.step(op, &mut Cover::default());
    }
    w.p.lose_object(UPPER);
    w.p.away(false);
    for _ in 0..3 {
        w.p.advance(MIN * 5);
        w.copy_steps(&mut Cover::default());
    }
    assert!(w.p.live(LOWER) && !w.p.live(UPPER));
    assert!(matches!(w.p.state(), LossState::AwaitingResend { .. }));
    w
}

/// What the writer and a reader opened now each say of the only loss.
fn only_loss(p: &Pair) -> [LossReport; 2] {
    let reader = settled(|| p.reader()?.losses().map_err(|e| e.to_string()));
    [p.w.losses(), reader].map(|v| {
        let [l] = &v[..] else {
            panic!("{v:?}");
        };
        l.clone()
    })
}

/// Q-11331: the closing record names the whole loss, not the part no live file serves.
#[test]
fn a_loss_with_one_file_back_is_closed_by_the_wait_once() {
    let mut w = back_in_part_with_no_other_copy();
    let (first, last) = (w.p.range(LOWER).0, w.p.range(UPPER).1);
    let at = w.p.epoch();
    w.p.pass(DAY);
    w.p.tick();
    let ended = Some(LossState::Closed(Closed::ResendEnded));
    let c = w.p.catalogue();
    let closings: Vec<_> = c.closings().map(|(_, k)| (k.first, k.last)).collect();
    let of = |p: Position| (p.generation, p.sequence);
    assert_eq!(closings, [(of(first), of(last))]);
    let repair = w.p.config.repair;
    for restarted in [false, true] {
        if restarted {
            w.p.restart_after(repair, |_| ());
        }
        for _ in 0..3 {
            assert_eq!(only_loss(&w.p).map(|l| l.state), [ended; 2]);
            assert_eq!(w.p.epoch(), at + 1);
            w.p.pass(DAY);
            w.p.tick();
            w.p.repair_turn();
        }
    }
}

/// The record that closed the loss is over the file that was back too, and hides no later loss of it.
#[test]
fn a_file_back_under_a_loss_closed_by_the_wait_opens_it_again_when_it_is_lost_again() {
    let mut w = back_in_part_with_no_other_copy();
    w.p.pass(DAY);
    w.p.tick();
    assert_eq!(w.p.state(), LossState::Closed(Closed::ResendEnded));
    let (first, last) = (w.p.range(LOWER).0, w.p.range(UPPER).1);
    w.p.lose_after_the_copy_wait(LOWER);
    assert!(!w.p.live(LOWER));
    let repair = w.p.config.repair;
    for restarted in [false, true] {
        if restarted {
            w.p.restart_after(repair, |_| ());
        }
        for l in only_loss(&w.p) {
            assert_eq!((l.first, l.last), (Some(first), Some(last)));
            assert!(
                matches!(l.state, Some(LossState::AwaitingResend { .. })),
                "{l:?}"
            );
        }
        let lost = |r: &Reason| matches!(r, Reason::DataLost(l) if l.first == Some(first));
        let health = w.p.w.health();
        assert!(matches!(&health, Health::Degraded { reasons } if reasons.iter().any(lost)));
        assert_eq!(w.p.w.resend_requests().len(), 1);
    }
}
