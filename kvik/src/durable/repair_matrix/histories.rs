//! Generated histories of damaged compacted files, damaged sealed segments and a damaged tail, with restarts,
//! read-only starts and clock moves between any two.

use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, TestRunner};

use kvik_model::engine::CorruptionReport;

use super::base::{BARE, COVERED, FILES, LOWER, NEXT_BARE, ONE, TWO, UPPER};
use super::segments::By;
use super::*;

/// How many sealed segments a case may damage.
const SEGMENTS: usize = 3;

/// How the damage of a segment is met.
#[derive(Clone, Copy, Debug)]
enum Met {
    Running(By),
    /// Made while the store is stopped.
    Stopped,
}

#[derive(Clone, Copy, Debug)]
enum Op {
    /// A file is damaged and the check finds it, damaged while the store is stopped or not.
    Damage(usize, bool),
    /// A file is recorded lost, damaged first if it is not.
    FileLost(usize),
    /// A file recorded lost, everything then acknowledged, and a second one lost (Q-7030).
    SecondFileLost(usize, usize),
    /// Three texts, the middle one damaged: met by a reader while the store runs, or by the next start.
    Tail(bool),
    /// A sealed segment is damaged whole, found and examined.
    Segment(usize, Met),
    /// A read-only start, in which a read finds the damage of a segment if one is named, minutes pass, and a start that
    /// writes. One step, as the check and a file recorded lost need a store that writes.
    ReadOnly(Option<usize>, u32),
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
    let file = || 0..FILES;
    // Damage under the compacted run hides every later loss from the compare (Q-13122).
    let segment = || prop_oneof![1 => Just(COVERED), 3 => Just(BARE), 3 => Just(NEXT_BARE)];
    let met = prop_oneof![
        Just(Met::Running(By::Check)),
        Just(Met::Running(By::Reader)),
        Just(Met::Stopped),
    ];
    prop_oneof![
        3 => (file(), proptest::bool::weighted(0.3)).prop_map(|(f, s)| Op::Damage(f, s)),
        3 => file().prop_map(Op::FileLost),
        1 => (file(), file()).prop_map(|(a, b)| Op::SecondFileLost(a, b)),
        2 => any::<bool>().prop_map(Op::Tail),
        3 => (segment(), met).prop_map(|(k, m)| Op::Segment(k, m)),
        2 => (proptest::option::weighted(0.7, segment()), prop_oneof![Just(0u32), Just(3), Just(2_880)])
            .prop_map(|(k, n)| Op::ReadOnly(k, n)),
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

/// A step, and whether the store restarts before it.
fn arb_step() -> impl Strategy<Value = (bool, Op)> {
    (proptest::bool::weighted(0.15), arb_op())
}

/// What the histories reached, as the store reports it after each operation.
#[derive(Default, Debug)]
struct Cover {
    found: usize,
    awaiting_resend: usize,
    awaiting_operator: usize,
    resend_ended: usize,
    operator: usize,
    suspect: usize,
    files_lost: usize,
    /// Segments quarantined with no loss, and with their loss, as the manifest says.
    covered: usize,
    uncovered: usize,
    /// Damaged segments a read met, in a store that writes and in a read-only one.
    read_met: usize,
    read_met_read_only: usize,
    /// Compares with a segment's loss recorded and nothing left out.
    lost_in_full: usize,
    /// Read-only starts, and those in which a loss was found.
    read_only: usize,
    found_read_only: usize,
    /// Restarts before a step, with a loss still waiting.
    restarted_between: usize,
    /// Reached only with a backup.
    copying: usize,
    restored: usize,
}

struct World {
    p: Pair,
    lost: BTreeSet<usize>,
    /// The segments counted in [`Cover`].
    recorded: BTreeSet<usize>,
}

impl World {
    fn intact(&self, role: usize) -> bool {
        !self.lost.contains(&role) && !self.p.damaged.contains(&role)
    }

    /// Whether a step on `role` would write `LOWER` a finding later than the one `UPPER` waits to be lost by: the
    /// model gives a loss the latest finding of any file holding its first position (Q-13106).
    fn out_of_order(&self, role: usize) -> bool {
        let f = self.p.file(LOWER).twin;
        let reports = self.p.twin.model.corruptions();
        let unseen =
            |c: &CorruptionReport| matches!(c.id, Corruption::File(g, _) if g == f) && !c.seen;
        role == LOWER && self.p.damaged.contains(&UPPER) && !reports.iter().any(unseen)
    }

    /// Whether `LOWER`, lost now, would take from the loss of `UPPER` the stage `repair_done` ended (Q-13109).
    fn undoes_repair_done(&self, role: usize) -> bool {
        role == LOWER && self.p.w.driver.noted(self.p.range(UPPER).0)
    }

    /// Whether a find hides losses: the model may have closed one the store has not (Q-13122), which a start under
    /// manual acknowledgement leaves to the operator, so none is made.
    fn hides_a_close(&self) -> bool {
        !self.p.hidden(&self.p.w.losses()).is_empty()
    }

    fn file_lost(&mut self, role: usize, cover: &mut Cover) {
        if self.lost.contains(&role) || self.out_of_order(role) || self.undoes_repair_done(role) {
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
        if open {
            self.p.damage_tail_read(n + 1);
        } else {
            let repair = self.p.config.repair;
            self.p.restart_after(repair, |p| p.damage_tail(n + 1));
        }
    }

    fn segment(&mut self, k: usize, met: Met, cover: &mut Cover) {
        let p = &mut self.p;
        if p.hurt.contains(&k) {
            return;
        }
        match met {
            Met::Stopped => p.restart_after(p.config.repair, |p| p.damage_segment(k)),
            Met::Running(by) => {
                p.damage_segment(k);
                if by == By::Reader {
                    p.find_segment(k, By::Reader);
                    cover.read_met += usize::from(p.met(k));
                }
                // The check, or for a reader refused or seeded above the segment.
                if !p.met(k) {
                    p.find_segment(k, By::Check);
                }
                p.examine_segment(k);
            }
        }
    }

    fn read_only(&mut self, k: Option<usize>, minutes: u32, cover: &mut Cover) {
        let p = &mut self.p;
        p.start_read_only();
        let before = p.manifest();
        assert!(matches!(p.w.health(), Health::ReadOnly { .. }));
        cover.read_only += 1;
        if let Some(k) = k.filter(|k| !p.hurt.contains(k)) {
            p.damage_segment(k);
            p.find_segment(k, By::Reader);
            if p.met(k) {
                cover.read_met_read_only += 1;
                p.examine_segment(k);
            }
        }
        p.advance(Duration::from_secs(60) * minutes);
        let found = |l: &LossReport| l.state == Some(LossState::Found) && !p.runs_on(l);
        cover.found_read_only += usize::from(p.w.losses().iter().any(found));
        assert!(p.manifest() == before, "a read-only store wrote");
        p.start_writable();
    }

    /// Acknowledges every loss that waits: one the engine closed (Q-13111) or that is only found (Q-13108) is left
    /// out.
    fn acknowledge_losses(&mut self) {
        let ids = self.waiting();
        self.p.acknowledge_losses(&ids);
    }

    /// The losses that wait for a re-send or the operator.
    fn waiting(&self) -> Vec<Position> {
        let open = |l: &LossReport| {
            use LossState::{AwaitingOperator, AwaitingResend};
            matches!(l.state, Some(AwaitingResend { .. } | AwaitingOperator))
        };
        let losses = self.p.w.losses();
        let waiting = losses.iter().filter(|l| open(l));
        waiting.map(|l| l.identity).collect()
    }

    /// Whether the turn would pass over a loss that is due, its finding seen (Q-13115).
    fn passed_over(&self) -> bool {
        let m = &self.p.twin.model;
        let reports = m.corruptions();
        let named = |c: &CorruptionReport| c.seen && matches!(c.id, Corruption::File(..));
        let seen = |id: P| reports.iter().any(|c| c.loss == Some(id) && named(c));
        let due = |s| matches!(s, Some(ModelState::AwaitingResend { until }) if until <= m.wall);
        m.losses().iter().any(|l| due(l.state) && seen(l.identity))
    }

    fn apply(&mut self, (restart, op): (bool, Op), cover: &mut Cover) {
        if restart {
            cover.restarted_between += usize::from(!self.waiting().is_empty());
            self.p.restart_after(self.p.config.repair, |_| ());
        }
        let (over, hides) = (self.passed_over(), self.hides_a_close());
        let p = &mut self.p;
        match op {
            Op::Damage(role, stopped) => {
                if !self.intact(role) || self.out_of_order(role) {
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
            Op::Segment(k, met) => self.segment(k, met, cover),
            Op::ReadOnly(k, minutes) => self.read_only(k, minutes, cover),
            Op::Minutes(n) => p.advance(Duration::from_secs(60) * n),
            Op::Days(n) => p.advance(DAY * n),
            Op::Restart => p.restart_after(p.config.repair, |_| ()),
            Op::Acknowledge(manual) => {
                let by = if manual && !hides {
                    RepairAcknowledge::Manual
                } else {
                    RepairAcknowledge::Automatic
                };
                p.restart_after(p.config.repair.acknowledge(by), |_| ());
            }
            Op::Tick => p.tick(),
            Op::Turn if over => p.tick(),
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

    fn watch(&mut self, cover: &mut Cover) {
        for k in 0..SEGMENTS {
            let records = (self.p.quarantines(k), self.p.lost_ranges(k).len());
            let hurt = self.p.hurt.contains(&k);
            let uncovered = hurt && !self.p.segment(k).covered;
            let once = (usize::from(hurt), usize::from(uncovered));
            assert_eq!(records, once, "the records of segment {k}");
            if hurt && self.recorded.insert(k) {
                let n = match records.1 {
                    0 => &mut cover.covered,
                    _ => &mut cover.uncovered,
                };
                *n += 1;
            }
        }
        let lost = (0..SEGMENTS).any(|k| !self.p.lost_ranges(k).is_empty());
        let in_full = self.p.left_out().is_empty() && !self.p.unread_records();
        cover.lost_in_full += usize::from(lost && in_full);
        let losses = self.p.w.losses();
        for l in losses.iter().filter(|l| !self.p.runs_on(l)) {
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

fn run(steps: &[(bool, Op)], cover: &mut Cover) {
    let mut w = World {
        p: Pair::new(Base::Sealed, RepairConfig::default()),
        lost: BTreeSet::new(),
        recorded: BTreeSet::new(),
    };
    for step in steps {
        w.apply(*step, cover);
    }
    let repair = w.p.config.repair;
    w.p.restart_after(repair, |_| ());
}

/// Losses with their states, re-send requests, corruptions, alerts and health of the durable store equal the model's
/// after every operation, under the projection of `seen`.
#[test]
fn the_durable_store_equals_the_model_over_generated_file_faults() {
    // At most 1,500 cases: one opens tens of stores and takes about 0.19 s in release, so five minutes, three times that
    // on a slow runner, and the deep job has 30 with its build.
    let config = Config::default();
    let mut runner = TestRunner::new(Config {
        cases: config.cases.min(1_500),
        failure_persistence: None,
        ..config
    });
    let steps = proptest::collection::vec(arb_step(), 1..24);
    let case = |steps: Vec<(bool, Op)>| {
        run(&steps, &mut Cover::default());
        Ok(())
    };
    runner.run(&steps, case).unwrap();
}

#[test]
fn generated_file_faults_reach_every_loss_state_of_a_store_with_no_backup() {
    let mut runner = TestRunner::deterministic();
    let strat = proptest::collection::vec(arb_step(), 16..24);
    let mut cover = Cover::default();
    for _ in 0..84 {
        let steps = strat.new_tree(&mut runner).unwrap().current();
        run(&steps, &mut cover);
    }
    let least = [
        cover.found,
        cover.awaiting_resend,
        cover.awaiting_operator,
        cover.resend_ended,
        cover.operator,
        cover.suspect,
        cover.files_lost,
        cover.covered,
        cover.uncovered,
        cover.read_met,
        cover.read_met_read_only,
        cover.lost_in_full,
        cover.read_only,
        cover.found_read_only,
        cover.restarted_between,
    ];
    assert!(least.iter().all(|n| *n >= 10), "{cover:?}");
    assert_eq!((cover.copying, cover.restored), (0, 0));
}

fn agrees(ops: &[Op]) {
    let steps: Vec<_> = ops.iter().map(|op| (false, *op)).collect();
    run(&steps, &mut Cover::default());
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

#[test]
fn a_segment_damaged_while_stopped_is_recorded_after_the_next_start() {
    for k in [COVERED, BARE, NEXT_BARE] {
        agrees(&[
            Op::Segment(k, Met::Stopped),
            Op::Restart,
            Op::Days(1),
            Op::Turn,
        ]);
    }
}

#[test]
fn two_segments_lost_side_by_side_in_either_order() {
    for (a, b) in [(BARE, NEXT_BARE), (NEXT_BARE, BARE)] {
        for met in [
            Met::Running(By::Check),
            Met::Running(By::Reader),
            Met::Stopped,
        ] {
            agrees(&[
                Op::Segment(a, met),
                Op::Minutes(3),
                Op::Segment(b, met),
                Op::RepairDone,
                Op::Restart,
                Op::Days(1),
                Op::Turn,
            ]);
        }
    }
}

#[test]
fn the_highest_sealed_segment_lost_below_a_damaged_tail() {
    for open in [false, true] {
        let (s, t) = (
            Op::Segment(NEXT_BARE, Met::Running(By::Reader)),
            Op::Tail(open),
        );
        agrees(&[s, t, Op::Restart, Op::Days(1), Op::Turn]);
        agrees(&[t, s, Op::Restart, Op::Days(1), Op::Turn]);
    }
}

#[test]
fn a_segment_damaged_beside_a_compacted_file_recorded_lost() {
    for k in [COVERED, BARE] {
        agrees(&[
            Op::FileLost(UPPER),
            Op::Segment(k, Met::Running(By::Check)),
            Op::Days(1),
            Op::Turn,
            Op::FileLost(ONE),
        ]);
    }
}

#[test]
fn a_loss_whose_wait_ends_under_a_read_only_start_closes_at_the_next_that_writes() {
    for k in [None, Some(NEXT_BARE)] {
        agrees(&[
            Op::Segment(BARE, Met::Running(By::Check)),
            Op::Days(1),
            Op::ReadOnly(k, 2_880),
            Op::Turn,
        ]);
    }
}

#[test]
fn a_find_of_damage_under_a_compacted_run_takes_in_the_recorded_loss_of_the_tail() {
    agrees(&[Op::Tail(false), Op::ReadOnly(Some(COVERED), 0)]);
}

#[test]
fn a_start_with_no_seed_reads_a_damaged_file_under_the_find_of_a_covered_segment() {
    agrees(&[
        Op::Segment(COVERED, Met::Running(By::Check)),
        Op::Damage(ONE, true),
    ]);
}

#[test]
fn a_segment_found_while_read_only_below_a_recorded_loss_of_the_tail() {
    for k in [BARE, NEXT_BARE] {
        agrees(&[Op::Tail(false), Op::ReadOnly(Some(k), 0), Op::Turn]);
    }
}

#[test]
fn a_damaged_tail_only_a_read_found_is_met_by_a_read_only_start() {
    for k in [None, Some(COVERED), Some(BARE)] {
        agrees(&[Op::Tail(true), Op::ReadOnly(k, 0)]);
    }
}

#[test]
fn a_file_lost_under_a_find_joined_to_a_second_damaged_batch_of_the_tail() {
    agrees(&[
        Op::Tail(false),
        Op::Segment(COVERED, Met::Running(By::Check)),
        Op::Tail(true),
        Op::FileLost(ONE),
    ]);
}

#[test]
fn a_loss_due_under_a_find_that_a_read_joined_to_a_damaged_tail() {
    agrees(&[
        Op::Segment(BARE, Met::Running(By::Check)),
        Op::Tail(true),
        Op::Days(1),
        Op::Tick,
        Op::Acknowledge(true),
    ]);
}
