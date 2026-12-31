//! Generated histories of damaged compacted files and a damaged tail, with restarts and clock moves between.

use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, TestRunner};

use kvik_model::engine::CorruptionReport;

use super::base::{FILES, LOWER, ONE, TWO, UPPER};
use super::*;

#[derive(Clone, Copy, Debug)]
pub(super) enum Op {
    /// A file is damaged and the check finds it, damaged while the store is stopped or not.
    Damage(usize, bool),
    /// A file is recorded lost, damaged first if it is not.
    FileLost(usize),
    /// A file recorded lost, everything then acknowledged, and a second one lost (Q-7030).
    SecondFileLost(usize, usize),
    /// Three texts, the middle one damaged: met by a reader while the store runs, or by the next start.
    Tail(bool),
    Minutes(u32),
    Days(u32),
    Restart,
    /// A restart under manual acknowledgement or not.
    Acknowledge(bool),
    Tick,
    Turn,
    RepairDone,
    AckLosses,
    AckCorruptions,
}

fn arb_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        2 => any::<bool>().prop_map(Op::Tail),
        25 => arb_op_on_files(),
    ]
}

/// Every operation but the damaged tail.
pub(super) fn arb_op_on_files() -> impl Strategy<Value = Op> {
    let file = || 0..FILES;
    prop_oneof![
        3 => (file(), proptest::bool::weighted(0.3)).prop_map(|(f, s)| Op::Damage(f, s)),
        3 => file().prop_map(Op::FileLost),
        1 => (file(), file()).prop_map(|(a, b)| Op::SecondFileLost(a, b)),
        2 => prop_oneof![Just(3u32), Just(720)].prop_map(Op::Minutes),
        4 => prop_oneof![Just(1u32), Just(7), Just(31)].prop_map(Op::Days),
        2 => Just(Op::Restart),
        2 => any::<bool>().prop_map(Op::Acknowledge),
        2 => Just(Op::Tick),
        3 => Just(Op::Turn),
        1 => Just(Op::RepairDone),
        1 => Just(Op::AckLosses),
        1 => Just(Op::AckCorruptions),
    ]
}

/// What the histories reached, as the store reports it after each operation.
#[derive(Default, Debug)]
pub(super) struct Cover {
    pub(super) found: usize,
    pub(super) awaiting_resend: usize,
    pub(super) awaiting_operator: usize,
    pub(super) resend_ended: usize,
    pub(super) operator: usize,
    pub(super) suspect: usize,
    pub(super) files_lost: usize,
    /// These and all below are reached only with a backup.
    pub(super) copying: usize,
    pub(super) restored: usize,
    /// Copies judged lost, by the check of the bucket or by the tries of the swap.
    pub(super) judged_lost: usize,
    pub(super) reuploaded: usize,
    /// Objects judged lost that the check found in the bucket again.
    pub(super) answered_again: usize,
    pub(super) swapped: usize,
    /// Calls of `record_file_lost` refused for a copy that may come.
    pub(super) refused: usize,
    /// Losses the maintenance thread's step closed as restored.
    pub(super) closed_by_turn: usize,
    /// What the new readers met.
    pub(super) beside: usize,
    pub(super) reader_refused: usize,
    pub(super) older: usize,
}

pub(super) struct World {
    pub(super) p: Pair,
    pub(super) lost: BTreeSet<usize>,
}

impl World {
    pub(super) fn new(base: Base) -> Self {
        Self {
            p: Pair::new(base, RepairConfig::default()),
            lost: BTreeSet::new(),
        }
    }

    pub(super) fn intact(&self, role: usize) -> bool {
        !self.lost.contains(&role) && !self.p.damaged.contains(&role)
    }

    /// Whether a step on `role` would write `LOWER` a finding later than the one `UPPER` waits to be lost by: the
    /// model gives a loss the latest finding of any file holding its first position (Q-13106).
    pub(super) fn out_of_order(&self, role: usize) -> bool {
        let f = self.p.file(LOWER).twin;
        let model = self.p.twin.shown();
        let stands = model.disk.quarantined.contains(&f);
        let reports = model.corruptions();
        let unseen =
            |c: &CorruptionReport| matches!(c.id, Corruption::File(g, _) if g == f) && !c.seen;
        let named = stands && reports.iter().any(unseen);
        role == LOWER && self.p.damaged.contains(&UPPER) && !named
    }

    pub(super) fn file_lost(&mut self, role: usize, cover: &mut Cover) {
        if self.p.refuses_a_copied_file(role) {
            cover.refused += 1;
            return;
        }
        let held_back = self.out_of_order(role) || self.held_back_by_its_copy(role);
        if self.lost.contains(&role) || held_back {
            return;
        }
        if self.intact(role) {
            self.p.damage(role);
        }
        self.p.record_lost(role);
        self.lost.insert(role);
        cover.files_lost += 1;
    }

    fn tail(&mut self, open: bool) {
        let n = self.p.notes.len();
        let texts: Vec<String> = (n..n + 3).map(|k| format!("TAIL-{k:04}")).collect();
        self.p
            .tail(&texts.iter().map(String::as_str).collect::<Vec<_>>());
        // A reader refused for a damaged file, in a run that can write no series directory, finds nothing (Q-13114).
        if open && !self.p.refused() {
            self.p.damage_tail_read(n + 1);
        } else {
            let repair = self.p.config.repair;
            self.p.restart_after(repair, |p| p.damage_tail(n + 1));
        }
    }

    /// Acknowledges every `data_lost`, one only found and one closed included.
    pub(super) fn acknowledge_losses(&mut self) {
        let losses = self.p.w.losses();
        let data_lost = losses.iter().filter(|l| l.state.is_some());
        let ids: Vec<Position> = data_lost.map(|l| l.identity).collect();
        self.p.acknowledge_losses(&ids);
    }

    pub(super) fn apply(&mut self, op: Op, cover: &mut Cover) {
        let p = &mut self.p;
        match op {
            Op::Damage(role, stopped) => {
                if !self.intact(role) || self.out_of_order(role) || self.takes_the_stage(role) {
                    return;
                }
                let p = &mut self.p;
                if stopped {
                    p.restart_after(p.config.repair, |p| p.poke(role));
                } else {
                    p.damage(role);
                }
                p.check(role);
            }
            Op::FileLost(role) => self.file_lost(role, cover),
            Op::SecondFileLost(a, b) => {
                self.file_lost(a, cover);
                self.acknowledge_losses();
                self.p.acknowledge_every_corruption();
                self.file_lost(b, cover);
            }
            Op::Tail(open) => self.tail(open),
            Op::Minutes(n) => p.advance(Duration::from_secs(60) * n),
            Op::Days(n) => p.advance(DAY * n),
            Op::Restart => p.restart_after(p.config.repair, |_| ()),
            Op::Acknowledge(manual) => {
                let by = if manual {
                    RepairAcknowledge::Manual
                } else {
                    RepairAcknowledge::Automatic
                };
                p.restart_after(p.config.repair.acknowledge(by), |_| ());
            }
            Op::Tick => p.tick(),
            Op::Turn => p.repair_turn(),
            Op::RepairDone => {
                if let Some(r) = p.w.resend_requests().first() {
                    p.repair_done(r.identity);
                }
            }
            Op::AckLosses => self.acknowledge_losses(),
            Op::AckCorruptions => p.acknowledge_every_corruption(),
        }
        self.watch(cover);
    }

    pub(super) fn watch(&self, cover: &mut Cover) {
        for l in self.p.w.losses() {
            let n = match l.state {
                Some(LossState::Found) => &mut cover.found,
                Some(LossState::Copying) => &mut cover.copying,
                Some(LossState::AwaitingResend { .. }) => &mut cover.awaiting_resend,
                Some(LossState::AwaitingOperator) => &mut cover.awaiting_operator,
                Some(LossState::Closed(Closed::Restored { .. })) => &mut cover.restored,
                Some(LossState::Closed(Closed::ResendEnded)) => &mut cover.resend_ended,
                Some(LossState::Closed(Closed::Operator)) => &mut cover.operator,
                None => continue,
            };
            *n += 1;
        }
        cover.suspect += usize::from(self.p.suspect().is_some());
    }
}

fn run(ops: &[Op], cover: &mut Cover) {
    let mut w = World::new(Base::Released);
    for op in ops {
        w.apply(*op, cover);
    }
    // A start beside a damaged file writes no directory (Q-13621), so what it meets is not counted.
    cover.beside += w.p.met.beside.get();
    cover.reader_refused += w.p.met.refused.get();
    cover.older += w.p.met.older.get();
    let repair = w.p.config.repair;
    w.p.restart_after(repair, |_| ());
}

/// Losses with their states, re-send requests, corruptions, alerts and health of the durable store equal the model's
/// after every operation, under the projection of `seen`.
#[test]
fn the_durable_store_equals_the_model_over_generated_file_faults() {
    // At most 2,500 cases: one opens tens of stores and takes about 0.12 s in release, and the deep job has 30 minutes.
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
fn generated_file_faults_reach_every_loss_state_of_a_store_with_no_backup() {
    let mut runner = TestRunner::deterministic();
    let strat = proptest::collection::vec(arb_op(), 16..24);
    let mut cover = Cover::default();
    for _ in 0..40 {
        let ops = strat.new_tree(&mut runner).unwrap().current();
        run(&ops, &mut cover);
    }
    eprintln!("{cover:?}");
    let least = [
        cover.found,
        cover.awaiting_resend,
        cover.awaiting_operator,
        cover.resend_ended,
        cover.operator,
        cover.suspect,
        cover.files_lost,
    ];
    assert!(least.iter().all(|n| *n >= 10), "{cover:?}");
    assert_eq!((cover.copying, cover.restored), (0, 0));
}

/// The compare opens a reader after every operation: beside a loss and another damaged file it reads from the directory
/// of the run, and is refused by none of these faults.
#[test]
fn a_new_reader_reads_beside_a_loss_at_every_step_of_a_generated_history() {
    let mut runner = TestRunner::deterministic();
    let faults = prop_oneof![
        (0..FILES).prop_map(|f| Op::Damage(f, false)),
        (0..FILES).prop_map(Op::FileLost),
        Just(Op::Minutes(3)),
    ];
    let strat = proptest::collection::vec(faults, 8..16);
    let mut cover = Cover::default();
    for _ in 0..16 {
        let ops = strat.new_tree(&mut runner).unwrap().current();
        run(&ops, &mut cover);
    }
    eprintln!("{cover:?}");
    assert!(cover.beside >= 50 && cover.older >= 50, "{cover:?}");
    assert_eq!(cover.reader_refused, 0);
}

fn agrees(ops: &[Op]) {
    run(ops, &mut Cover::default());
}

#[test]
fn a_file_lost_below_a_lost_sibling_and_every_loss_closed_by_one_repair_done() {
    agrees(&[
        Op::FileLost(UPPER),
        Op::Days(1),
        Op::FileLost(LOWER),
        Op::FileLost(ONE),
        Op::RepairDone,
    ]);
}

#[test]
fn a_file_damaged_under_a_lost_sibling_is_met_by_the_next_start() {
    agrees(&[
        Op::SecondFileLost(UPPER, ONE),
        Op::Damage(LOWER, false),
        Op::Restart,
        Op::FileLost(LOWER),
    ]);
}

#[test]
fn a_file_damaged_while_stopped_is_met_by_a_start_with_no_seed_only() {
    agrees(&[Op::FileLost(ONE), Op::Damage(TWO, true)]);
    agrees(&[Op::Tail(false), Op::Tail(false), Op::Damage(ONE, true)]);
}

#[test]
fn a_reader_does_not_know_a_stage_repair_done_ended_under_manual() {
    agrees(&[
        Op::Acknowledge(true),
        Op::Tail(false),
        Op::Restart,
        Op::RepairDone,
        Op::Restart,
    ]);
}

#[test]
fn a_tail_damaged_while_a_damaged_file_refuses_every_new_reader() {
    agrees(&[Op::Damage(ONE, false), Op::FileLost(TWO), Op::Tail(true)]);
}
