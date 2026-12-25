//! Generated histories: whatever was written, checkpointed, merged, restarted and stormed, every evaluation that is
//! not deferred is the window of the facts and of the reference model, and none is deferred once the tree has settled.

use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::*;
use crate::error::QueryError;

#[derive(Clone, Debug)]
enum Op {
    /// `(ago, code)` into series `.0`; `.2` revises.
    Emit(usize, Vec<(i64, u8)>, bool),
    /// Late readings into series `.0`: days, one in how many quarter-hours, and a code.
    Storm(usize, i64, usize, u8),
    Advance(i64),
    /// The tree job, one unit a step.
    Units(u32),
    Checkpoint,
    /// `.0`: the shutdown checkpoints first; `.1`: the start's scan runs before anything else.
    Restart(bool, bool),
    Eval(usize, usize),
    /// Drops the folds held, as a void does.
    Drop,
}

fn width() -> impl Strategy<Value = i64> {
    prop_oneof![
        6 => 25 * HOUR..4 * DAY,
        3 => 4 * DAY..40 * DAY,
        1 => 40 * DAY..=400 * DAY,
    ]
}

/// Mostly within the last few days, down to the nanosecond.
fn ago() -> impl Strategy<Value = i64> {
    prop_oneof![
        3 => 1i64..12 * HOUR,
        4 => 1i64..5 * DAY,
        2 => (0i64..500).prop_map(|q| q * QUARTER),
        1 => 1i64..60 * DAY,
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        5 => (0usize..3, prop::collection::vec((ago(), any::<u8>()), 1..40), any::<bool>())
            .prop_map(|(k, r, revise)| Op::Emit(k, r, revise)),
        2 => (0usize..3, 1i64..6, 1usize..9, any::<u8>())
            .prop_map(|(k, d, e, c)| Op::Storm(k, d, e, c)),
        2 => prop_oneof![1i64..HOUR, HOUR..DAY, DAY..3 * DAY].prop_map(Op::Advance),
        2 => (1u32..12).prop_map(Op::Units),
        2 => Just(Op::Checkpoint),
        1 => (any::<bool>(), any::<bool>()).prop_map(|(c, s)| Op::Restart(c, s)),
        6 => (0usize..3, 0usize..3).prop_map(|(k, w)| Op::Eval(k, w)),
        1 => Just(Op::Drop),
    ]
}

type History = ((usize, usize, usize), [i64; 3], Vec<Op>);

fn histories() -> impl Strategy<Value = History> {
    let bounds = prop_oneof![
        2 => Just(WIDE),
        3 => (4usize..64, 2usize..24, 100usize..3_000),
    ];
    (
        bounds,
        [width(), width(), width()],
        prop::collection::vec(op(), 4..24),
    )
}

/// What a history met.
#[derive(Debug, Default)]
struct Seen {
    nodes: u32,
    deferred: u32,
    /// Evaluations of a series marked over days or whole.
    storms: u32,
    /// Evaluations not deferred after one of the same window that was.
    recovered: u32,
}

/// A unit in hand over an advance of the clock past its cut's greatest age fails, once, and is begun again (Q-2553).
/// `f` gives the cause of a failure; no other is let pass.
fn past_an_aged_cut(f: impl Fn() -> Option<String>) {
    if let Some(cause) = f() {
        assert_eq!(cause, QueryError::CutExpired.to_string());
        assert_eq!(f(), None);
    }
}

fn run((bounds, widths, ops): &History, seen: &mut Seen) {
    let mut r = Rig::bounded("generated", *bounds);
    let mut last = [[false; 3]; 3];
    let mut eval = |r: &Rig, k: usize, w: usize, seen: &mut Seen| {
        let marks = r.st.w.dirty.dirty_in(r.ids[k].0, i64::MIN, i64::MAX);
        seen.storms += u32::from(marks.is_some_and(|m| m.whole || !m.days.is_empty()));
        let e = r.eval(k, widths[w]);
        seen.nodes += e.nodes.min(1);
        seen.deferred += u32::from(e.deferred);
        seen.recovered += u32::from(last[k][w] && !e.deferred);
        last[k][w] = e.deferred;
        e
    };
    for o in ops {
        match o {
            Op::Emit(k, readings, revise) => {
                let mut rs = readings.clone();
                rs.sort_unstable();
                rs.dedup_by_key(|x| x.0);
                // A versioned fact is revised by its rank, not by the intent.
                let intent = if *revise && *k != VERSIONED {
                    Intent::Revise
                } else {
                    Intent::Normal
                };
                r.emit(*k, intent, &rs);
            }
            Op::Storm(k, days, every, code) => r.late(*k, 1..=*days, *every, *code),
            Op::Advance(d) => r.advance(*d),
            Op::Units(n) => {
                r.st.w.reader().unwrap();
                r.job().unit_cost(Some(STEP_WORK));
                later(INTERVAL / 4);
                for _ in 0..*n {
                    r.job()
                        .step(r.st.synced(), later(Duration::from_secs(1)), false);
                }
                r.job().unit_cost(None);
            }
            Op::Checkpoint => past_an_aged_cut(|| r.checkpointed()),
            Op::Restart(clean, scan) => {
                if *clean {
                    r.st.read_now();
                }
                r.reopen();
                if *scan {
                    r.start();
                }
            }
            Op::Eval(k, w) => {
                eval(&r, *k, *w, seen);
            }
            Op::Drop => r.on(|d| d.drop_folds()),
        }
    }
    past_an_aged_cut(|| match r.st.w.settle_tree() {
        Err(crate::SettleError::Failed { cause }) => Some(cause),
        settled => {
            settled.unwrap();
            None
        }
    });
    for k in 0..3 {
        for (w, width) in widths.iter().enumerate() {
            let e = eval(&r, k, w, seen);
            assert!(!e.deferred, "series {k} width {width} after a settle");
        }
    }
}

/// 24 histories unless `PROPTEST_CASES` says otherwise, at most 1,024 (Q-2131, Q-2113).
fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(24u32)
        .clamp(1, 1024)
}

#[test]
fn the_tree_backed_fold_equals_the_fact_backed_fold_and_the_model_at_every_evaluation() {
    let config = ProptestConfig {
        cases: cases(),
        max_shrink_iters: 256,
        ..ProptestConfig::default()
    };
    TestRunner::new(config)
        .run(&histories(), |h| {
            run(&h, &mut Seen::default());
            Ok(())
        })
        .unwrap();
}

#[test]
fn the_drawn_histories_reach_nodes_deferrals_and_storms() {
    use proptest::strategy::ValueTree;
    let mut runner = TestRunner::deterministic();
    let mut seen = Seen::default();
    for _ in 0..24 {
        run(
            &histories().new_tree(&mut runner).unwrap().current(),
            &mut seen,
        );
    }
    assert!(
        seen.nodes >= 40 && seen.deferred >= 8 && seen.storms >= 8 && seen.recovered >= 4,
        "{seen:?}"
    );
}
