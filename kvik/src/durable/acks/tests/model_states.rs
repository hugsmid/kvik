//! I-5 (repair-85c): the store's loss states equal the model's over generated histories of lost-range and closing
//! records, for the states a store reaches without the driver (no copy is ever pending).

use std::time::Duration;

use kvik_files::record::{OUTCOME_RESEND_ENDED, OUTCOME_RESTORED};
use kvik_model::recovery::{self as mr, Acknowledged, LostRecord, Outcome};
use kvik_model::types::Position as MPos;
use proptest::prelude::*;

use super::*;
use crate::config::RepairAcknowledge;
use crate::durable::loss::fold_recorded;
use crate::health::{Closed, LossState};

const HOUR: i64 = 3_600_000_000_000;

#[derive(Clone, Debug)]
enum Op {
    Record { from: u64, len: u64 },
    Close { pick: usize, outcome: u8 },
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    let op = prop_oneof![
        3 => (1u64..30, 0u64..4).prop_map(|(from, len)| Op::Record { from, len }),
        2 => (any::<usize>(), 1u8..=3).prop_map(|(pick, outcome)| Op::Close { pick, outcome }),
    ];
    prop::collection::vec(op, 1..14)
}

fn mp(s: u64) -> MPos {
    MPos::new(0, s)
}

fn state_of(s: mr::LossState) -> LossState {
    match s {
        mr::LossState::Found => LossState::Found,
        mr::LossState::Copying => LossState::Copying,
        mr::LossState::AwaitingResend { until } => LossState::AwaitingResend {
            until: Timestamp(until),
        },
        mr::LossState::AwaitingOperator => LossState::AwaitingOperator,
        mr::LossState::Closed(Outcome::Restored(positions)) => {
            LossState::Closed(Closed::Restored { positions })
        }
        mr::LossState::Closed(Outcome::ResendEnded) => LossState::Closed(Closed::ResendEnded),
        mr::LossState::Closed(Outcome::Operator) => LossState::Closed(Closed::Operator),
    }
}

/// One history written to both: the store's records (epoch `i + 1`, `written_at` `1_000 + i`, as `acks_of`) and the
/// model's. A new record takes the lowest identity it meets; a loss is closed only while open, by an operator
/// naming every identity it stands for (as `acknowledging`), or by the engine naming its own (repair-85c 2.4).
struct History {
    bodies: Vec<Body>,
    records: Vec<LostRecord>,
    acks: Vec<(u64, Acknowledged)>,
}

impl History {
    fn model(&self, stage: impl Fn(&mr::Loss) -> mr::LossState) -> Vec<mr::Loss> {
        mr::losses(&self.records, &[], &[], &self.acks, stage)
    }

    fn apply(&mut self, op: &Op) {
        let epoch = self.bodies.len() as u64 + 1;
        let at = 1_000 + self.bodies.len() as i64;
        let losses = self.model(|_| mr::LossState::Found);
        match *op {
            Op::Record { from, len } => {
                let to = from + len;
                let identity = losses
                    .iter()
                    .filter(|l| l.first <= Some(mp(to)) && Some(mp(from)) <= l.last)
                    .map(|l| l.identity.sequence)
                    .min()
                    .unwrap_or(from);
                let Body::LostRange(l) = log_lost(identity, from, to) else {
                    unreachable!()
                };
                let extends = self.records.iter().any(|r| r.identity == mp(identity));
                self.bodies
                    .push(Body::LostRange(LostRange { extends, ..l }));
                self.records.push(LostRecord {
                    identity: mp(identity),
                    from: mp(from),
                    to: mp(to),
                    cause: mr::LossCause::Corruption,
                    at,
                    epoch,
                });
            }
            Op::Close { pick, outcome } => {
                let open: Vec<_> = losses.iter().filter(|l| !l.acknowledged).collect();
                if open.is_empty() {
                    return;
                }
                let l = open[pick % open.len()];
                let (first, last) = (l.first.unwrap(), l.last.unwrap());
                let ids: Vec<MPos> = if outcome == OUTCOME_OPERATOR {
                    std::iter::once(l.identity)
                        .chain(l.absorbed.iter().copied())
                        .collect()
                } else {
                    vec![l.identity]
                };
                let count = last.sequence - first.sequence + 1;
                let o = match outcome {
                    OUTCOME_RESTORED => Outcome::Restored(count),
                    OUTCOME_RESEND_ENDED => Outcome::ResendEnded,
                    _ => Outcome::Operator,
                };
                let entry = |i: &MPos| AckedLoss {
                    identity: (0, i.sequence),
                    first: (0, first.sequence),
                    last: (0, last.sequence),
                };
                self.bodies.push(Body::Acknowledgement(Acknowledgement {
                    losses: ids.iter().map(entry).collect(),
                    outcome: Some(outcome),
                    restored: (outcome == OUTCOME_RESTORED).then_some(count),
                    seen: if outcome == OUTCOME_OPERATOR {
                        ids.iter()
                            .map(|i| Corruption::Loss((0, i.sequence)))
                            .collect()
                    } else {
                        Vec::new()
                    },
                    ..Default::default()
                }));
                for i in &ids {
                    let a = Acknowledged {
                        identity: *i,
                        from: first,
                        to: last,
                        outcome: o,
                    };
                    self.acks.push((epoch, a));
                }
            }
        }
    }
}

/// Every loss as `(identity, first, last, absorbed, state)`.
type Shown = Vec<(u64, u64, u64, Vec<u64>, Option<LossState>)>;

fn store_states(h: &History, repair: &RepairConfig, now: i64) -> Shown {
    let mut by_id: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
    for r in &h.records {
        let e = by_id
            .entry(r.identity.sequence)
            .or_insert((r.from.sequence, r.to.sequence));
        *e = (e.0.min(r.from.sequence), e.1.max(r.to.sequence));
    }
    let reports = by_id
        .iter()
        .map(|(id, (a, b))| LossReport {
            first: Some(Position::new(0, *a)),
            last: Some(Position::new(0, *b)),
            ..report(Position::new(0, *id))
        })
        .collect();
    let mut out = fold_recorded(reports);
    out.sort_by_key(|l| l.identity);
    acks_of(&h.bodies).mark(&mut out, repair, now);
    out.iter()
        .map(|l| {
            (
                l.identity.sequence,
                l.first.unwrap().sequence,
                l.last.unwrap().sequence,
                l.absorbed.iter().map(|p| p.sequence).collect(),
                l.state,
            )
        })
        .collect()
}

/// The model engine's stage of a recorded open loss with no copy pending (`model/src/engine/repair.rs`
/// `loss_stage`, `resend_until`, `resend_ended`).
fn model_states(h: &History, wait: i64, manual: bool, now: i64) -> Shown {
    let stage = |l: &mr::Loss| {
        let at = h
            .records
            .iter()
            .filter(|r| r.identity == l.identity)
            .map(|r| r.at)
            .max()
            .unwrap_or(now);
        let until = at.saturating_add(wait);
        if manual && (wait == 0 || now >= until) {
            mr::LossState::AwaitingOperator
        } else {
            mr::LossState::AwaitingResend { until }
        }
    };
    h.model(stage)
        .into_iter()
        .map(|l| {
            (
                l.identity.sequence,
                l.first.unwrap().sequence,
                l.last.unwrap().sequence,
                l.absorbed.iter().map(|p| p.sequence).collect(),
                l.state.map(state_of),
            )
        })
        .collect()
}

proptest! {
    #[test]
    fn loss_states_equal_the_models_over_generated_histories(
        ops in ops(),
        manual in any::<bool>(),
        wait_hours in 0i64..2,
        after in 0i64..3 * HOUR,
    ) {
        let mut h = History { bodies: Vec::new(), records: Vec::new(), acks: Vec::new() };
        for op in &ops {
            h.apply(op);
        }
        let wait = wait_hours * HOUR;
        let repair = RepairConfig::default()
            .resend_wait(Duration::from_nanos(wait as u64))
            .acknowledge(if manual { RepairAcknowledge::Manual } else { RepairAcknowledge::Automatic });
        let now = 1_000 + after;
        prop_assert_eq!(store_states(&h, &repair, now), model_states(&h, wait, manual, now));
    }
}
