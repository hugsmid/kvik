//! Generated self-repair histories: the operations of `model/tests/self_repair/properties.rs` restated (Q-12754).

use km::engine::RecordLost;
use km::types::DAY;
use proptest::prelude::*;

use super::*;

#[derive(Clone, Debug)]
enum Op {
    /// A new sealed segment of three facts.
    Segment,
    Upload,
    /// The hot copy of a segment verified in the bucket leaves the fast disk.
    Evict(usize),
    /// The hot copy of a segment is damaged and a scrub runs; with `true` while the store is stopped.
    Damage(usize, bool),
    Lose(usize),
    Find(usize),
    Check,
    /// An evicted object is lost, then three checks 5 minutes apart.
    LoseEvicted(usize),
    /// Damage while stopped, a start, and the copy swapped in.
    DamageStoppedRestore(usize),
    Minutes(u16),
    Days(u16),
    Restart,
    /// A restart under manual acknowledgement or not.
    Acknowledge(bool),
    Restore,
    Tick,
    RepairDone,
    AckLosses,
    AckCorruptions,
    Reachable(bool),
    FileLost(usize),
    /// Every corruption acknowledged, then a segment recorded lost (Q-7030).
    AckThenFileLost(usize),
    /// A segment recorded lost and acknowledged, then a second one (Q-7030).
    SecondFileLost(usize, usize),
}

fn arb_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        1 => Just(Op::Segment),
        2 => Just(Op::Upload),
        1 => (0usize..6).prop_map(Op::Evict),
        4 => (0usize..6, proptest::bool::weighted(0.3)).prop_map(|(k, s)| Op::Damage(k, s)),
        2 => (0usize..6).prop_map(Op::Lose),
        2 => (0usize..6).prop_map(Op::Find),
        3 => Just(Op::Check),
        3 => (0usize..6).prop_map(Op::LoseEvicted),
        3 => (0usize..6).prop_map(Op::DamageStoppedRestore),
        2 => prop_oneof![Just(3u16), Just(12)].prop_map(Op::Minutes),
        2 => prop_oneof![Just(1u16), Just(7), Just(40)].prop_map(Op::Days),
        1 => Just(Op::Restart),
        1 => any::<bool>().prop_map(Op::Acknowledge),
        3 => Just(Op::Restore),
        2 => Just(Op::Tick),
        1 => Just(Op::RepairDone),
        1 => Just(Op::AckLosses),
        1 => Just(Op::AckCorruptions),
        1 => proptest::bool::weighted(0.7).prop_map(Op::Reachable),
        1 => (0usize..6).prop_map(Op::FileLost),
        1 => (0usize..6).prop_map(Op::AckThenFileLost),
        1 => (0usize..6, 0usize..6).prop_map(|(a, b)| Op::SecondFileLost(a, b)),
    ]
}

/// What the histories reached, as the store reports it.
#[derive(Default, Debug)]
struct Cover {
    copying: usize,
    awaiting_resend: usize,
    awaiting_operator: usize,
    restored: usize,
    resend_ended: usize,
    operator: usize,
    suspect: usize,
    files_lost: usize,
}

struct World {
    p: Pair,
    segs: Vec<FileId>,
}

impl World {
    fn new() -> Self {
        let mut p = Pair::new(RepairConfig::default());
        let segs = (0..3).map(|_| p.segment().0).collect();
        p.upload();
        World { p, segs }
    }

    fn seg(&self, k: usize) -> FileId {
        self.segs[k % self.segs.len()]
    }

    fn intact_hot(&self, f: FileId) -> bool {
        let d = &self.p.twin.disk;
        d.hot.contains(&f) && !d.corrupt.contains(&f) && !d.quarantined.contains(&f)
    }

    fn stop(&mut self) {
        if self.p.up() {
            self.p.crash();
        }
    }

    fn file_lost(&mut self, f: FileId, cover: &mut Cover) {
        let before = self.p.twin.disk.lost_files().len();
        // A refusal is part of the history: both sides must give the same one.
        let _ = self.p.both(|m| {
            m.record_file_lost(RecordLost {
                file: f,
                abandon_sources: false,
            })
        });
        cover.files_lost += self.p.twin.disk.lost_files().len() - before;
    }

    fn apply(&mut self, op: &Op, cover: &mut Cover) {
        match op {
            Op::Segment if self.segs.len() < 6 => {
                self.p.start();
                let f = self.p.segment().0;
                self.segs.push(f);
            }
            Op::Segment => {}
            Op::Upload => self.p.upload(),
            Op::Evict(k) => {
                let f = self.seg(*k);
                if self.intact_hot(f) && self.p.twin.disk.in_bucket(f) {
                    self.p.evict(f);
                }
            }
            Op::Damage(k, stopped) => {
                let f = self.seg(*k);
                if self.intact_hot(f) {
                    if *stopped {
                        self.stop();
                    } else {
                        self.p.start();
                    }
                    self.p.damage(f);
                }
            }
            Op::Lose(k) => {
                let f = self.seg(*k);
                if self.p.twin.disk.bucket.objects.contains_key(&f) {
                    self.p.lose(f);
                }
            }
            Op::Find(k) => self.p.find(self.seg(*k)),
            Op::Check => {
                self.p.start();
                self.p.check_bucket();
            }
            Op::LoseEvicted(k) => {
                let f = self.seg(*k);
                let d = &self.p.twin.disk;
                if d.bucket.objects.contains_key(&f) && !d.quarantined.contains(&f) {
                    self.p.evict(f);
                    self.p.lose(f);
                    self.p.start();
                    self.p.judge();
                }
            }
            Op::DamageStoppedRestore(k) => {
                let f = self.seg(*k);
                if self.intact_hot(f) && self.p.twin.disk.in_bucket(f) {
                    self.stop();
                    self.p.damage(f);
                    self.p.restart();
                    self.watch(cover);
                    self.p.restore(f);
                }
            }
            Op::Minutes(n) => self.p.advance(i64::from(*n) * MINUTE),
            Op::Days(n) => self.p.advance(i64::from(*n) * DAY),
            Op::Restart => self.p.restart(),
            Op::Acknowledge(by_hand) => {
                self.p.config.repair.acknowledge = if *by_hand {
                    RepairAcknowledge::Manual
                } else {
                    RepairAcknowledge::Automatic
                };
                self.p.restart();
            }
            Op::Restore => {
                self.p.start();
                for f in self.p.twin.disk.quarantined.clone() {
                    self.p.restore(f);
                }
            }
            Op::Tick => {
                self.p.start();
                self.p.tick();
            }
            Op::RepairDone => {
                self.p.start();
                if let Some(r) = self.p.twin.resend_requests().first() {
                    self.p.repair_done(r.identity);
                }
            }
            Op::AckLosses => {
                self.p.start();
                self.p.acknowledge_every_loss();
            }
            Op::AckCorruptions => {
                self.p.start();
                self.p.acknowledge_every_corruption();
            }
            Op::Reachable(r) => self.p.both(|m| m.disk.bucket.reachable = *r),
            Op::FileLost(k) => {
                self.p.start();
                self.file_lost(self.seg(*k), cover);
            }
            Op::AckThenFileLost(k) => {
                self.p.start();
                self.p.acknowledge_every_corruption();
                self.file_lost(self.seg(*k), cover);
            }
            Op::SecondFileLost(a, b) => {
                self.p.start();
                self.file_lost(self.seg(*a), cover);
                self.p.acknowledge_every_loss();
                self.p.acknowledge_every_corruption();
                self.file_lost(self.seg(*b), cover);
            }
        }
        self.watch(cover);
    }

    fn watch(&self, cover: &mut Cover) {
        for l in self.p.store.losses() {
            match l.state {
                Some(LossState::Copying) => cover.copying += 1,
                Some(LossState::AwaitingResend { .. }) => cover.awaiting_resend += 1,
                Some(LossState::AwaitingOperator) => cover.awaiting_operator += 1,
                Some(LossState::Closed(Closed::Restored { .. })) => cover.restored += 1,
                Some(LossState::Closed(Closed::ResendEnded)) => cover.resend_ended += 1,
                Some(LossState::Closed(Closed::Operator)) => cover.operator += 1,
                Some(LossState::Found) | None => {}
            }
        }
        if self.p.up() {
            cover.suspect += usize::from(self.p.suspect().is_some());
        }
    }
}

fn run(ops: &[Op], cover: &mut Cover) {
    let mut w = World::new();
    for op in ops {
        w.apply(op, cover);
    }
    w.p.start();
}

proptest! {
    /// I-13 and step L3: losses with their states, re-send requests, corruptions, alerts and health through `Store`
    /// equal the model's after every operation.
    #[test]
    fn the_in_memory_backend_equals_the_model_over_self_repair_histories(
        ops in proptest::collection::vec(arb_op(), 1..40)
    ) {
        run(&ops, &mut Cover::default());
    }
}

#[test]
fn generated_self_repair_histories_reach_every_state_and_a_suspect_store() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;
    let mut runner = TestRunner::deterministic();
    let strat = proptest::collection::vec(arb_op(), 30..40);
    let mut cover = Cover::default();
    for _ in 0..40 {
        let ops = strat.new_tree(&mut runner).unwrap().current();
        run(&ops, &mut cover);
    }
    eprintln!("{cover:?}");
    let Cover {
        copying,
        awaiting_resend,
        awaiting_operator,
        restored,
        resend_ended,
        operator,
        suspect,
        files_lost,
    } = cover;
    let least = [
        copying,
        awaiting_resend,
        awaiting_operator,
        restored,
        resend_ended,
        operator,
        suspect,
        files_lost,
    ]
    .into_iter()
    .min();
    assert!(least >= Some(10));
}

#[test]
fn a_copy_restored_under_a_second_unacknowledged_file_loss() {
    let ops = [Op::Damage(2, false), Op::SecondFileLost(0, 2), Op::Restore];
    run(&ops, &mut Cover::default());
}

#[test]
fn a_segment_found_and_lost_again_after_a_start() {
    let ops = [
        Op::Reachable(false),
        Op::LoseEvicted(2),
        Op::Restart,
        Op::Reachable(true),
        Op::Segment,
        Op::LoseEvicted(0),
        Op::Find(2),
        Op::Upload,
        Op::LoseEvicted(3),
        Op::LoseEvicted(2),
    ];
    run(&ops, &mut Cover::default());
}

#[test]
fn a_start_with_a_segment_awaiting_its_copy() {
    let ops = [
        Op::Reachable(false),
        Op::LoseEvicted(2),
        Op::Restart,
        Op::Segment,
    ];
    run(&ops, &mut Cover::default());
}
