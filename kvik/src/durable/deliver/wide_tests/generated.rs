//! The funnel differential for windows from 25 hours to 400 days: the durable backend beside the reference model over
//! generated histories. While no evaluation was deferred, what is delivered is the same. One that was deferred may
//! miss a crossing the model saw, so from then on the states are compared with the window: once the tree has settled
//! and the timers have run, each backend's state is one that the value now allows, and where that is one state only
//! (outside a threshold's levels, or a dead-band of zero) the two are equal.

use std::collections::BTreeMap;

use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::*;
use crate::Window;
use crate::error::QueryError;

#[derive(Clone, Debug)]
enum Op {
    /// `(ago, code)` into series `.0`; `.2` revises.
    Emit(usize, Vec<(i64, u8)>, bool),
    /// Late readings into series `.0`: days, one in how many quarter-hours, and a code.
    Storm(usize, i64, usize, u8),
    Advance(i64),
    Tick,
    Checkpoint,
    /// `.0`: the start's scan has run before the consumer is taken.
    Restart(bool),
    Drain,
    /// Settles the tree, runs the timers and compares the states.
    Settle,
}

/// A funnel: series, aggregate, width, and a condition whose level and dead-band are parts of what the aggregate gives.
pub(super) type Shape = (usize, usize, i64, bool, u8, u8);

pub(super) const AGGREGATES: [Aggregate; 10] = [
    Aggregate::Avg,
    Aggregate::Sum,
    Aggregate::Integral,
    Aggregate::Min,
    Aggregate::Max,
    Aggregate::Count,
    Aggregate::Increase,
    Aggregate::Rate,
    Aggregate::Last,
    Aggregate::TimeInState(Value::Bool(true)),
];

/// Aggregates that have values, by series.
const OF: [&[usize]; 3] = [&[0, 1, 2, 3, 4, 5, 8], &[3, 4, 5, 6, 7, 8], &[5, 9, 9]];

fn width() -> impl Strategy<Value = i64> {
    prop_oneof![
        6 => 25 * HOUR..4 * DAY,
        3 => 4 * DAY..40 * DAY,
        1 => 40 * DAY..=400 * DAY,
    ]
}

pub(super) fn shape() -> impl Strategy<Value = Shape> {
    (
        0usize..3,
        any::<prop::sample::Index>(),
        width(),
        any::<bool>(),
        1u8..100,
        0u8..3,
    )
        .prop_map(|(k, a, w, t, on, gap)| (k, OF[k][a.index(OF[k].len())], w, t, on, gap))
}

/// About the size of an aggregate's values in these histories.
fn scale(aggregate: usize) -> f64 {
    match aggregate {
        1 => 3_000.0,
        2 => 100_000.0,
        5 => 100.0,
        6 => 500.0,
        7 => 0.01,
        9 => 20_000.0,
        _ => 64.0,
    }
}

fn condition(&(_, a, _, threshold, on, gap): &Shape) -> Condition {
    let on = f64::from(on) / 100.0 * scale(a);
    let gap = f64::from(gap) / 20.0 * scale(a);
    if threshold {
        Condition::above(on).clear_below(on - gap)
    } else {
        Condition::on_change(gap)
    }
}

/// Mostly within the last few days, down to the nanosecond.
fn ago() -> impl Strategy<Value = i64> {
    prop_oneof![
        2 => 0i64..60 * S,
        3 => 1i64..12 * HOUR,
        4 => 1i64..5 * DAY,
        2 => (0i64..500).prop_map(|q| q * QUARTER),
        1 => 1i64..60 * DAY,
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => (0usize..3, prop::collection::vec((ago(), any::<u8>()), 1..24), any::<bool>())
            .prop_map(|(k, r, revise)| Op::Emit(k, r, revise)),
        1 => (0usize..3, 1i64..5, 1usize..9, any::<u8>())
            .prop_map(|(k, d, e, c)| Op::Storm(k, d, e, c)),
        3 => prop_oneof![3 => S..HOUR, 2 => HOUR..DAY, 1 => DAY..3 * DAY].prop_map(Op::Advance),
        3 => Just(Op::Tick),
        2 => Just(Op::Checkpoint),
        2 => prop::bool::weighted(0.6).prop_map(Op::Restart),
        3 => Just(Op::Drain),
        1 => Just(Op::Settle),
    ]
}

type History = (Bounds, Vec<Shape>, Vec<Op>);

fn histories() -> impl Strategy<Value = History> {
    let bounds = prop_oneof![
        2 => Just(WIDE),
        1 => (4usize..64, 2usize..24, 100usize..3_000),
    ];
    (
        bounds,
        prop::collection::vec(shape(), 1..4),
        prop::collection::vec(op(), 4..24),
    )
}

/// What the histories met.
#[derive(Debug, Default)]
struct Seen {
    /// Histories no evaluation of which was deferred.
    exact: u32,
    /// Triggers compared one by one, and those of them on a timer.
    same: usize,
    timed: usize,
    /// Settles after a deferral.
    recovered: u32,
    /// Resyncs sent with every window deferred, from a latch.
    latched: u32,
    nodes: u32,
}

/// A delivery as both backends make it: without its position, and the value only the durable one gives.
fn plain(ds: &[Delivery]) -> Vec<String> {
    ds.iter()
        .map(|d| match &d.kind {
            DeliveryKind::Trigger(t) => format!("{:?} {:?} {:?}", t.funnel, t.state, t.cause),
            DeliveryKind::Resync(r) => format!("{:?} {:?}", r.cause, r.funnels),
            k => format!("{k:?}"),
        })
        .collect()
}

type States = BTreeMap<FunnelId, ConditionState>;

/// The state each funnel was last delivered.
fn note(states: &mut States, ds: &[Delivery]) {
    for d in ds {
        match &d.kind {
            DeliveryKind::Trigger(t) => {
                states.insert(t.funnel, t.state.clone());
            }
            DeliveryKind::Resync(r) => {
                for f in &r.funnels {
                    states.insert(f.funnel, f.condition.clone().unwrap());
                }
            }
            k => panic!("{k:?}"),
        }
    }
}

/// The states `v` allows a condition to be in, one of them being `state`; true when there is no other.
fn allowed(shape: &Shape, v: Option<f64>, state: Option<&ConditionState>) -> bool {
    let Some(v) = v else { return false };
    match condition(shape) {
        Condition::Threshold { on, clear } => {
            if v > on {
                assert_eq!(state, Some(&ConditionState::True), "{shape:?} at {v}");
            } else if v < clear {
                assert_ne!(state, Some(&ConditionState::True), "{shape:?} at {v}");
            }
            v > on || v < clear
        }
        Condition::OnChange { deadband } => {
            let Some(ConditionState::Value(Some(at))) = state else {
                panic!("{shape:?} at {v}: {state:?}");
            };
            assert!((at - v).abs() <= deadband, "{shape:?}: {at} at {v}");
            deadband == 0.0
        }
        c => unreachable!("{c:?}"),
    }
}

struct Pair {
    model: Side,
    store: Side,
    funnels: Vec<(FunnelId, Shape)>,
    /// What each side delivered last, by funnel.
    states: [States; 2],
    /// An evaluation was deferred since both were last in the same states.
    parted: bool,
    /// The deferrals and deliveries flagged so far in this run of the store.
    counted: (u64, u64),
}

impl Pair {
    fn both(&self, f: impl Fn(&Side)) {
        f(&self.model);
        f(&self.store);
    }

    fn drain(&mut self, seen: &mut Seen) -> Vec<Delivery> {
        let (m, d) = (self.model.drain(), self.store.drain());
        let flagged = d.iter().filter(|d| d.flags.unchecked).count();
        let s = self.store.stats();
        let deferred = s.window_deferred > self.counted.0;
        self.parted |= deferred || flagged > 0;
        assert_eq!(s.unchecked, self.counted.1 + flagged as u64);
        self.counted = (s.window_deferred, s.unchecked);
        assert_eq!(s.evaluations_unchecked, s.window_deferred);
        assert_eq!(self.store.unreadable(), None);
        assert!(
            triggers(&d).iter().all(|(_, unchecked)| !unchecked),
            "a deferred evaluation moves neither condition: {d:?}"
        );
        if !self.parted {
            assert_eq!(plain(&d), plain(&m));
            let ts = triggers(&d);
            seen.same += ts.len();
            seen.timed += ts
                .iter()
                .filter(|(t, _)| t.cause == crate::consume::TriggerCause::Timer)
                .count();
        }
        note(&mut self.states[0], &m);
        note(&mut self.states[1], &d);
        d
    }

    fn restart(&mut self, scan: bool, seen: &mut Seen) {
        // Deferrals not yet drained go with the run that counted them.
        self.parted |= self.store.stats().window_deferred > self.counted.0;
        self.counted = (0, 0);
        let latches = self.states[1].clone();
        self.model.restart(scan);
        self.store.restart(scan);
        let d = self.drain(seen);
        if scan {
            return;
        }
        // Every window was deferred: each funnel goes on from its latch.
        let (part, unchecked) = resync(&d);
        assert!(unchecked);
        for (id, shape) in &self.funnels {
            let f = part.funnels.iter().find(|f| f.funnel == *id).unwrap();
            let fresh = match shape.3 {
                true => ConditionState::False,
                false => ConditionState::Value(None),
            };
            let latch = latches.get(id);
            assert_eq!(f.condition.as_ref(), Some(latch.unwrap_or(&fresh)));
            assert_eq!(f.transition, latch.is_none());
            seen.latched += u32::from(latch.is_some());
        }
    }

    fn settle(&mut self, seen: &mut Seen) {
        let settled = self.store.store().settle();
        // A unit in hand over an advance of the clock past its cut's greatest age fails once (Q-2553).
        if let Err(crate::SettleError::Failed { cause }) = &settled {
            assert_eq!(*cause, QueryError::CutExpired.to_string());
            self.store.store().settle().unwrap();
        } else {
            settled.unwrap();
        }
        self.drain(seen);
        self.both(Side::tick);
        let deferred = self.store.stats().window_deferred;
        self.both(Side::tick);
        assert_eq!(self.store.stats().window_deferred, deferred, "settled");
        self.drain(seen);
        seen.recovered += u32::from(self.parted);
        for (id, shape) in &self.funnels {
            let series = self.model.ids[shape.0];
            let of = |s: &Side| {
                let w = Window::rolling(secs(shape.2));
                let r = s
                    .store()
                    .reader()
                    .window(series, w, AGGREGATES[shape.1].clone());
                r.unwrap().number()
            };
            let v = of(&self.model);
            let [m, d] = [0, 1].map(|i| self.states[i].get(id));
            if allowed(shape, v, m) {
                allowed(shape, v, d);
                let held = |s: Option<&ConditionState>| s.cloned().unwrap_or(ConditionState::False);
                assert_eq!(held(d), held(m), "{shape:?}");
            } else {
                allowed(shape, v, d);
            }
            // From the tree again, by a fold of its own.
            let now = self.store.now();
            let (ev, _) = self.store.on(|d| {
                d.drop_folds();
                d.window_node(series.0, shape.2, now)
            });
            assert!(!ev.deferred && ev.complete);
            seen.nodes += u32::from(ev.nodes > 0);
        }
        self.parted &= self.states[0] != self.states[1];
    }
}

fn run((bounds, shapes, ops): &History, seen: &mut Seen) {
    // The model's directories are the process's.
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let name = format!("generated-{}", N.fetch_add(1, Relaxed));
    let mut p = Pair {
        model: Side::of(Backend::Model, &name, *bounds),
        store: Side::of(Backend::Durable, &name, *bounds),
        funnels: Vec::new(),
        states: Default::default(),
        parted: false,
        counted: (0, 0),
    };
    for s in shapes {
        let ids =
            [&p.model, &p.store].map(|x| x.route(s.0, AGGREGATES[s.1].clone(), s.2, condition(s)));
        assert_eq!(ids[0], ids[1]);
        // The same funnel drawn twice is one.
        if p.funnels.iter().all(|(id, _)| *id != ids[0]) {
            p.funnels.push((ids[0], *s));
        }
    }
    let mut ever = false;
    for o in ops {
        match o {
            Op::Emit(k, readings, revise) => {
                let mut rs = readings.clone();
                rs.sort_unstable();
                rs.dedup_by_key(|x| x.0);
                let intent = if *revise {
                    Intent::Revise
                } else {
                    Intent::Normal
                };
                p.both(|s| s.emit(*k, intent, &rs));
            }
            Op::Storm(k, days, every, code) => p.both(|s| s.late(*k, *days, *every, *code)),
            Op::Advance(d) => p.both(|s| s.advance(*d)),
            Op::Tick => p.both(Side::tick),
            Op::Checkpoint => p.store.checkpoint(),
            Op::Restart(scan) => p.restart(*scan, seen),
            Op::Drain => {
                p.drain(seen);
            }
            Op::Settle => p.settle(seen),
        }
        ever |= p.parted;
    }
    p.settle(seen);
    seen.exact += u32::from(!ever);
}

/// 16 histories unless `PROPTEST_CASES` says otherwise, at most 1,024 (Q-2131, Q-2113).
pub(super) fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(16u32)
        .clamp(1, 1024)
}

#[test]
fn wide_funnels_deliver_what_the_model_delivers_across_restarts_storms_and_checkpoints() {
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
fn the_drawn_histories_reach_nodes_deferrals_and_triggers() {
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
        seen.exact >= 6
            && seen.same >= 20
            && seen.timed >= 5
            && seen.recovered >= 6
            && seen.latched >= 5
            && seen.nodes >= 40,
        "{seen:?}"
    );
}
