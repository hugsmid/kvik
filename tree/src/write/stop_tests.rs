//! T1, T5, T6 and T8 across histories with a stop at any write step of a checkpoint (section 5, design tree-memory
//! section 5's resumption, base case).

use std::io;

use kvik_log::fs::FaultOp;
use proptest::prelude::*;

use super::tests::{S, SERIES, World};
use crate::level::MINUTE;
use crate::set::DAY;

#[derive(Clone, Debug)]
pub(super) enum Stop {
    Kill,
    Power,
    Partial(u64),
    FailSync(usize),
    FullDisk,
}

#[derive(Clone, Debug)]
enum Op {
    Facts(Vec<(u64, i64, Option<f64>)>),
    Sync,
    Checkpoint,
    /// A checkpoint during which the file system stops after `at` operations.
    Stopped {
        at: usize,
        stop: Stop,
    },
}

fn fact() -> impl Strategy<Value = (u64, i64, Option<f64>)> {
    (
        0..SERIES,
        0..2i64,
        0..400i64,
        prop::option::weighted(0.8, -40..40i32),
    )
        .prop_map(|(s, d, k, v)| {
            (
                s,
                d * DAY - 3_600 * S + k * 20 * S,
                v.map(|v| f64::from(v) / 4.0),
            )
        })
}

fn op() -> impl Strategy<Value = Op> {
    let stop = prop_oneof![
        Just(Stop::Kill),
        Just(Stop::Power),
        any::<u64>().prop_map(Stop::Partial),
        (0..4usize).prop_map(Stop::FailSync),
        Just(Stop::FullDisk),
    ];
    prop_oneof![
        4 => prop::collection::vec(fact(), 1..12).prop_map(Op::Facts),
        2 => Just(Op::Sync),
        2 => Just(Op::Checkpoint),
        2 => (0..48usize, stop).prop_map(|(at, stop)| Op::Stopped { at, stop }),
    ]
}

/// Runs `ops`; returns whether the last stopped checkpoint ended before its stop.
fn run(ops: &[Op]) -> bool {
    let mut w = World::new();
    let mut ended = false;
    for op in ops {
        match op {
            Op::Facts(f) => w.append(f),
            Op::Sync => w.sync(),
            Op::Checkpoint => w
                .checkpoint()
                .expect("a checkpoint on a working file system"),
            Op::Stopped { at, stop } => {
                match stop {
                    Stop::Kill | Stop::Power | Stop::Partial(_) => w.fs.crash_after(*at),
                    Stop::FailSync(n) => {
                        w.fs.fail_nth(FaultOp::Sync, "tree", *n, io::ErrorKind::Other)
                    }
                    Stop::FullDisk => w.fs.set_free_space(*at as u64 * 512),
                }
                let r = w.checkpoint();
                ended = r.is_ok();
                match stop {
                    Stop::Kill => {
                        w.stop();
                        w.restart();
                    }
                    Stop::Power => {
                        w.stop();
                        w.fs.power_loss();
                        w.restart();
                    }
                    Stop::Partial(seed) => {
                        w.stop();
                        w.fs.power_loss_partial(*seed);
                        w.restart();
                    }
                    Stop::FailSync(_) | Stop::FullDisk => {
                        w.fs.restart();
                        w.fs.set_free_space(1 << 40);
                        if r.is_err() {
                            assert_eq!(w.temporaries(), 0, "a failed job leaves no temporary file");
                        }
                    }
                }
            }
        }
        w.check();
    }
    w.sync();
    w.checkpoint().expect("a last checkpoint");
    w.check();
    let f = w.files.as_ref().unwrap();
    assert_eq!(f.root().checkpoint, w.synced, "the tree reaches the mark");
    assert!(w.dirty.is_empty());
    ended
}

proptest! {
    #![proptest_config(ProptestConfig { cases: ProptestConfig::default().cases.min(1024), ..ProptestConfig::default() })]

    #[test]
    fn t1_t5_t6_t8_hold_over_histories_with_a_stop_at_any_write_step(ops in prop::collection::vec(op(), 1..30)) {
        run(&ops);
    }
}

#[test]
fn every_write_step_of_a_checkpoint_can_be_stopped_by_each_kind_of_stop() {
    let base = vec![
        Op::Facts(vec![
            (0, 0, Some(1.0)),
            (1, DAY - 60 * S, Some(2.0)),
            (1, DAY + 60 * S, None),
        ]),
        Op::Sync,
        Op::Checkpoint,
        Op::Facts(vec![
            (0, 0, Some(3.0)),
            (2, 5 * MINUTE, Some(4.0)),
            (1, DAY + 60 * S, Some(5.0)),
        ]),
        Op::Sync,
    ];
    let mut at = 0;
    loop {
        let mut ended = false;
        for stop in [
            Stop::Kill,
            Stop::Power,
            Stop::Partial(at as u64),
            Stop::Partial(!(at as u64)),
            Stop::FailSync(at % 3),
            Stop::FullDisk,
        ] {
            let kill = matches!(stop, Stop::Kill);
            let mut ops = base.clone();
            ops.push(Op::Stopped { at, stop });
            ops.push(Op::Facts(vec![(0, 7 * MINUTE, Some(6.0))]));
            ops.push(Op::Sync);
            ops.push(Op::Checkpoint);
            let ok = run(&ops);
            ended |= kill && ok;
        }
        if ended {
            break;
        }
        at += 1;
    }
    assert!(
        at > 20,
        "the sweep stopped every write step of a checkpoint ({at})"
    );
}
