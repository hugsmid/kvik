//! Rows 3 and 12 as lists of steps, and row 13: each list with a restart between every two of its steps.

use super::base::{ONE, TWO};
use super::seen::Seen;
use super::*;

#[derive(Clone, Copy, Debug)]
pub(super) enum Step {
    Damage(usize),
    Check(usize),
    RecordLost(usize),
    Pass(Duration),
    Turn,
    Tick,
    /// Every finding of a file is named seen.
    See(usize),
}

pub(super) const ROW_3: [Step; 9] = [
    Step::Damage(ONE),
    Step::Check(ONE),
    Step::RecordLost(ONE),
    Step::Pass(DAY.saturating_sub(TICK)),
    Step::Turn,
    Step::Tick,
    Step::Pass(TICK),
    Step::Turn,
    Step::See(ONE),
];

/// The steps of row 12 before its second corruption, and through it.
pub(super) const FIRST: usize = 5;
pub(super) const SECOND: usize = 8;

/// Row 12, its findings named seen or not. The last step ages the first corruption out.
pub(super) fn row_12(seen: bool) -> Vec<Step> {
    let mut steps = vec![
        Step::Damage(ONE),
        Step::Check(ONE),
        Step::RecordLost(ONE),
        Step::Pass(DAY.saturating_mul(5)),
        Step::Turn,
        Step::Damage(TWO),
        Step::Check(TWO),
        Step::RecordLost(TWO),
    ];
    if seen {
        steps.extend([Step::See(ONE), Step::See(TWO)]);
    }
    // 30 days after the first, a corruption still counts. A `tick` closes the second loss (Q-13115).
    steps.extend([
        Step::Pass(DAY.saturating_mul(25)),
        Step::Tick,
        Step::Pass(TICK),
    ]);
    steps
}

impl Pair {
    pub(super) fn step(&mut self, s: Step) {
        match s {
            Step::Damage(role) => self.damage(role),
            Step::Check(role) => self.check(role),
            Step::RecordLost(role) => drop(self.record_lost(role)),
            Step::Pass(d) => self.advance(d),
            Step::Turn => self.repair_turn(),
            Step::Tick => self.tick(),
            Step::See(role) => self.acknowledge_corruptions(role),
        }
    }

    pub(super) fn steps(&mut self, steps: &[Step]) {
        for s in steps {
            self.step(*s);
        }
    }
}

/// What the store shows after each step, with or without a restart before it.
fn shown(steps: &[Step], repair: RepairConfig, restarts: bool) -> Vec<Seen> {
    let mut p = Pair::new(Base::Released, repair);
    let step = |(i, s): (usize, &Step)| {
        if restarts && i > 0 {
            p.restart_after(repair, |_| ());
        }
        p.step(*s);
        p.seen()
    };
    steps.iter().enumerate().map(step).collect()
}

fn restarts_change_nothing(steps: &[Step], repair: RepairConfig) {
    let manual = repair.acknowledge(RepairAcknowledge::Manual);
    for repair in [repair, manual] {
        let (with, without) = (shown(steps, repair, true), shown(steps, repair, false));
        for ((with, without), s) in with.iter().zip(&without).zip(steps) {
            assert_eq!(with, without, "after {s:?}, restarts on the left");
        }
    }
}

#[test]
fn row_13_restarts_between_every_two_steps_of_row_3_change_no_state_or_count() {
    restarts_change_nothing(&ROW_3, quiet());
}

#[test]
fn row_13_restarts_between_every_two_steps_of_row_12_change_no_state_or_count() {
    for seen in [false, true] {
        restarts_change_nothing(&row_12(seen), RepairConfig::default());
    }
}
