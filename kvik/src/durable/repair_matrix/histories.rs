//! Generated histories of damaged compacted files, damaged sealed segments and a damaged tail, with restarts,
//! read-only starts and clock moves between any two.

use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, TestRunner};

use kvik_model::engine::CorruptionReport;

use super::base::{BARE, COVERED, FILES, LOWER, NEXT_BARE, ONE, TWO, UPPER};
use super::segments::By;
use super::*;

/// How the damage of a segment is met.
#[derive(Clone, Copy, Debug)]
pub(super) enum Met {
    Running(By),
    /// Made while the store is stopped.
    Stopped,
}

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

/// Any operation; one on a segment or a read-only start only where the base has sealed segments.
fn arb_op(base: Base) -> BoxedStrategy<Op> {
    let tail = any::<bool>().prop_map(Op::Tail);
    if base != Base::Sealed {
        return prop_oneof![2 => tail, 25 => arb_op_on_files()].boxed();
    }
    // Damage under the compacted run hides every later loss from the compare (Q-13122).
    let segment = || prop_oneof![1 => Just(COVERED), 3 => Just(BARE), 3 => Just(NEXT_BARE)];
    let met = prop_oneof![
        Just(Met::Running(By::Check)),
        Just(Met::Running(By::Reader)),
        Just(Met::Stopped),
    ];
    let named = proptest::option::weighted(0.7, segment());
    let minutes = prop_oneof![Just(0u32), Just(3), Just(2_880)];
    prop_oneof![
        2 => tail,
        3 => (segment(), met).prop_map(|(k, m)| Op::Segment(k, m)),
        2 => (named, minutes).prop_map(|(k, n)| Op::ReadOnly(k, n)),
        25 => arb_op_on_files(),
    ]
    .boxed()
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

/// A step, and whether the store restarts before it.
fn arb_step(base: Base) -> impl Strategy<Value = (bool, Op)> {
    (proptest::bool::weighted(0.15), arb_op(base))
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
    /// Segments quarantined with no loss, and with their loss, as the manifest says.
    pub(super) covered: usize,
    pub(super) uncovered: usize,
    /// Damaged segments a read met, in a store that writes and in a read-only one.
    pub(super) read_met: usize,
    pub(super) read_met_read_only: usize,
    /// Compares with a segment's loss recorded and nothing left out.
    pub(super) lost_in_full: usize,
    /// Read-only starts, and those in which a loss was found.
    pub(super) read_only: usize,
    pub(super) found_read_only: usize,
    /// Restarts before a step, with a loss still waiting.
    pub(super) restarted_between: usize,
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
    /// The segments counted in [`Cover`].
    recorded: BTreeSet<usize>,
}

impl World {
    pub(super) fn new(base: Base) -> Self {
        Self {
            p: Pair::new(base, RepairConfig::default()),
            lost: BTreeSet::new(),
            recorded: BTreeSet::new(),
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

    /// Whether a find hides losses: the model may have closed one the store has not (Q-13122), which a start under
    /// manual acknowledgement leaves to the operator, so none is made.
    fn hides_a_close(&self) -> bool {
        !self.p.hidden(&self.p.w.losses()).is_empty()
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
        if open && (self.p.base == Base::Sealed || !self.p.refused()) {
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

    /// Acknowledges every `data_lost`, one only found and one closed included, but for a find that runs on.
    pub(super) fn acknowledge_losses(&mut self) {
        let losses = self.p.w.losses();
        let data_lost = losses
            .iter()
            .filter(|l| l.state.is_some() && !self.p.runs_on(l));
        let ids: Vec<Position> = data_lost.map(|l| l.identity).collect();
        self.p.acknowledge_losses(&ids);
    }

    fn restart_between(&mut self, cover: &mut Cover) {
        cover.restarted_between += usize::from(!self.waiting().is_empty());
        self.p.restart_after(self.p.config.repair, |_| ());
    }

    pub(super) fn apply(&mut self, op: Op, cover: &mut Cover) {
        let hides = self.hides_a_close();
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

    pub(super) fn watch(&mut self, cover: &mut Cover) {
        for k in 0..self.p.twin.segments.len() {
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
        let lost = (0..self.p.twin.segments.len()).any(|k| !self.p.lost_ranges(k).is_empty());
        let in_full = !self.hides_a_close();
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

fn run(base: Base, steps: &[(bool, Op)], cover: &mut Cover) {
    let mut w = World::new(base);
    for step in steps {
        if step.0 {
            w.restart_between(cover);
        }
        w.apply(step.1, cover);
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
    // At most 1,500 cases: one opens tens of stores and takes about 0.19 s in release, so five minutes, three times that
    // on a slow runner, and the deep job has 30 with its build.
    let config = Config::default();
    let mut runner = TestRunner::new(Config {
        cases: config.cases.min(1_500),
        failure_persistence: None,
        ..config
    });
    let base = prop_oneof![Just(Base::Released), Just(Base::Sealed)];
    let steps = base.prop_flat_map(|b| (Just(b), proptest::collection::vec(arb_step(b), 1..24)));
    let case = |(base, steps): (Base, Vec<(bool, Op)>)| {
        run(base, &steps, &mut Cover::default());
        Ok(())
    };
    runner.run(&steps, case).unwrap();
}

#[test]
fn generated_file_faults_reach_every_loss_state_of_a_store_with_no_backup() {
    let mut runner = TestRunner::deterministic();
    let strat = proptest::collection::vec(arb_step(Base::Sealed), 16..24);
    let mut cover = Cover::default();
    for _ in 0..84 {
        let steps = strat.new_tree(&mut runner).unwrap().current();
        run(Base::Sealed, &steps, &mut cover);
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
        let steps: Vec<_> = ops.into_iter().map(|op| (false, op)).collect();
        run(Base::Released, &steps, &mut cover);
    }
    eprintln!("{cover:?}");
    assert!(cover.beside >= 50 && cover.older >= 50, "{cover:?}");
    assert_eq!(cover.reader_refused, 0);
}

fn agrees(ops: &[Op]) {
    let steps: Vec<_> = ops.iter().map(|op| (false, *op)).collect();
    run(Base::Sealed, &steps, &mut Cover::default());
    let of_segments = |op: &Op| matches!(op, Op::Segment(..) | Op::ReadOnly(..));
    if !ops.iter().any(of_segments) {
        run(Base::Released, &steps, &mut Cover::default());
    }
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

#[test]
fn two_segments_lost_right_above_a_damaged_one_a_compacted_run_holds() {
    agrees(&[
        Op::Segment(BARE, Met::Running(By::Check)),
        Op::Segment(NEXT_BARE, Met::Stopped),
        Op::Days(1),
        Op::Turn,
        Op::Segment(COVERED, Met::Running(By::Check)),
    ]);
}

#[test]
fn a_damaged_tail_a_read_found_and_an_acknowledgement_before_a_read_only_start() {
    agrees(&[Op::Tail(true), Op::AckLosses, Op::ReadOnly(None, 0)]);
}
