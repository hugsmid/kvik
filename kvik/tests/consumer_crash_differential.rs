//! Consumer deliveries over crashes and power losses compared with the model backend, told what each crash lost
//! (roadmap 5.5 steps 1 and 2: the crash bridge, and starts and saved points in generated histories).

#![forbid(unsafe_code)]

mod common;
#[path = "consumer_crash_differential/release.rs"]
mod release;
#[path = "consumer_crash_differential/release_starts.rs"]
mod release_starts;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use common::block_on;
use common::crash_bridge::{Pair, positions};
use common::world::{gauge, resync};
use kvik::{
    Condition, Consumer, Delivery, DeliveryKind, Funnel, PointCheck, Position, ResetStamp,
    ResyncCause, SavedPoint, Select, SeriesId, Start, Store,
};
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

const NAMES: [&str; 3] = ["site/a/power", "site/b/power", "site/a/energy"];

#[derive(Clone, Debug, PartialEq)]
enum Step {
    Emit(usize, u8),
    Advance(u64),
    Route(usize, u8),
    Drain(usize, usize),
    /// A new consumer in the slot, started now, at a time, or at a saved point (by fact ordinal).
    Register(usize, u8),
    /// `Reader::check` of the saved point at a fact ordinal.
    Check(u8),
    /// `lose`: with `power`, how many synced batches above the synced mark the power loss makes invalid (Q-10551).
    Crash {
        ops: u8,
        power: bool,
        lose: u8,
    },
    Restart,
    /// Everything sealed, compacted and released as far as it may be, over clean starts; with `away`, no consumer is
    /// taken again until the next start.
    Release {
        away: bool,
    },
    /// The durable log has sealed all it holds; a history with one seals as soon as it can.
    Seal,
    /// The newest sealed segment but one is zeroed; the running store finds it and records the loss.
    Lose,
}

/// What a history leaves out of its comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Compare {
    /// The masks of [`Side`], and the facts a lagging cursor repeats.
    Masked,
    /// Only the facts a lagging cursor repeats (Q-10273). A second passes before each confirmation, so that it
    /// reaches the cursor file: one lost in a released segment would change the resync, not only repeat facts.
    Lag,
    /// Nothing: the pinned disagreements show.
    Raw,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        10 => (0usize..3, any::<u8>()).prop_map(|(i, v)| Step::Emit(i, v)),
        3 => (0u64..3).prop_map(Step::Advance),
        3 => (0usize..2, 0u8..6).prop_map(|(c, k)| Step::Route(c, k)),
        5 => (0usize..2, 0usize..6).prop_map(|(c, n)| Step::Drain(c, n)),
        2 => (0usize..2, any::<u8>()).prop_map(|(c, k)| Step::Register(c, k)),
        1 => any::<u8>().prop_map(Step::Check),
        3 => (0u8..16, any::<bool>(), 0u8..3).prop_map(|(ops, power, lose)| Step::Crash { ops, power, lose }),
        1 => Just(Step::Restart),
    ]
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    prop::collection::vec(step(), 1..40)
}

fn is_condition(k: u8) -> bool {
    k >= 4
}

fn funnel(k: u8, ids: &[SeriesId]) -> Funnel {
    let id = ids[usize::from(k) % ids.len()];
    match k {
        0..=2 => Funnel::facts(Select::Ids(vec![id])),
        3 => Funnel::facts(Select::All),
        _ => Funnel {
            series: Select::Ids(vec![id]),
            operator: None,
            condition: Some(Condition::above(50.0).clear_below(30.0)),
        },
    }
}

/// One backend's consumers and what they were handed, in a form both backends share.
struct Side {
    names: Vec<String>,
    cs: Vec<Option<Consumer>>,
    out: Vec<String>,
    compare: Compare,
    /// A reset as the bridge tells the model of one (`Told::reset`: a power loss or a torn tail cut), Q-10550.
    reset: bool,
    /// By slot, the fact count when its consumer was last taken or registered. Since a reset, what a fact above it
    /// gives while the consumer is live is left out: the fact's `replayed` flag (Q-10270) and the triggers it fires
    /// (Q-10272).
    started_at: Vec<usize>,
    /// By slot, a condition routed since a reset: its live triggers and the state and `transition` of its funnel
    /// states are left out (Q-10272).
    routed_since_reset: Vec<bool>,
    /// By slot: facts were committed since a reset while the consumer was live, so a trigger left out may have moved
    /// a latch on one backend only; from that consumer's next resume on, funnel states and `transition`s are left out
    /// (Q-10272).
    latch_unsure: Vec<bool>,
    /// By slot, a consumer started since a reset: a reset point part of its resume is folded into the resume that
    /// follows it (Q-10271).
    started_since_reset: Vec<bool>,
    /// By slot, the fact ordinal of the last confirmation. A crash may lose confirmations the model keeps (the
    /// cursor may lag, Q-10273); facts at or below it replayed after a crash are left out of the comparison.
    confirmed: Vec<usize>,
    /// Live triggers written down while no reset has been told (Q-11475).
    triggers_before_reset: u64,
}

fn ordinal(ps: &[Position], p: Position) -> usize {
    ps.partition_point(|q| *q <= p)
}

fn lone_reset_part(d: &Delivery) -> bool {
    resync(d).is_some_and(|r| r.cause == ResyncCause::ResetPoint && r.last && r.funnels.is_empty())
}

impl Side {
    fn new(s: &Store, compare: Compare) -> Side {
        let names: Vec<String> = ["c0", "c1"].iter().map(|n| n.to_string()).collect();
        let cs = names
            .iter()
            .map(|n| block_on(s.consumer(n, Start::Now, Select::None)).ok())
            .collect();
        Side {
            names,
            cs,
            out: Vec::new(),
            compare,
            reset: false,
            started_at: vec![0; 2],
            routed_since_reset: vec![false; 2],
            latch_unsure: vec![false; 2],
            started_since_reset: vec![false; 2],
            confirmed: vec![0; 2],
            triggers_before_reset: 0,
        }
    }

    fn take(&mut self, c: usize) -> Vec<Delivery> {
        let mut got = Vec::new();
        if let Some(cons) = self.cs[c].as_mut() {
            while let Some(d) = cons.try_next().unwrap() {
                got.push(d);
            }
        }
        got
    }

    fn normal(&self, ps: &[Position], c: usize, d: &Delivery) -> String {
        let masked = self.compare == Compare::Masked;
        match &d.kind {
            DeliveryKind::Fact(f) => {
                let at = ordinal(ps, f.position);
                let hide = masked && self.reset && at > self.started_at[c];
                let r = if hide {
                    "?".into()
                } else {
                    d.flags.replayed.to_string()
                };
                format!("fact @{at} s{} {:?} r={r}", f.series.0, f.value)
            }
            DeliveryKind::Resync(r) => {
                let hide = masked && (self.routed_since_reset[c] || self.latch_unsure[c]);
                format!(
                    "resync {:?} fa={:?} last={} {:?}",
                    r.cause,
                    r.forget_above.map(|p| ordinal(ps, p)),
                    r.last,
                    r.funnels
                        .iter()
                        .map(|f| (
                            f.funnel.0,
                            f.series.0,
                            (!hide).then(|| f.condition.clone()),
                            (!hide).then_some(f.transition)
                        ))
                        .collect::<Vec<_>>()
                )
            }
            DeliveryKind::Trigger(t) => {
                format!("trigger f{} {:?} {:?}", t.funnel.0, t.state, t.cause)
            }
            other => format!("{other:?}").split('(').next().unwrap().to_string(),
        }
    }

    /// Writes the deliveries down, leaving out what the masks name and facts replayed at or below `lagged`.
    /// Returns those written down.
    fn record(
        &mut self,
        ps: &[Position],
        c: usize,
        got: &[Delivery],
        live: bool,
        lagged: usize,
    ) -> Vec<Delivery> {
        let mut kept = Vec::new();
        for d in got {
            let left_out = match &d.kind {
                DeliveryKind::Trigger(_) => {
                    self.compare == Compare::Masked
                        && live
                        && (self.routed_since_reset[c]
                            || self.reset && ordinal(ps, d.position) > self.started_at[c])
                }
                DeliveryKind::Fact(f) => d.flags.replayed && ordinal(ps, f.position) <= lagged,
                _ => false,
            };
            if !left_out {
                if live && !self.reset && matches!(d.kind, DeliveryKind::Trigger(_)) {
                    self.triggers_before_reset += 1;
                }
                let line = format!("{}: {}", self.names[c], self.normal(ps, c, d));
                self.out.push(line);
                kept.push(d.clone());
            }
        }
        kept
    }

    /// The deliveries ready, as compared: a confirmation by index then picks the same delivery on both backends.
    fn drain(&mut self, s: &Store, ids: &[SeriesId], c: usize) -> Vec<Delivery> {
        let ps = positions(s, ids);
        let got = self.take(c);
        self.record(&ps, c, &got, true, 0)
    }

    fn confirm(&mut self, s: &Store, ids: &[SeriesId], c: usize, d: &Delivery) {
        block_on(self.cs[c].as_ref().unwrap().confirm(d.id)).unwrap();
        let at = ordinal(&positions(s, ids), d.position);
        if resync(d).is_none_or(|r| r.forget_above.is_none()) {
            self.confirmed[c] = self.confirmed[c].max(at);
        }
    }

    /// The bridge told the model of a reset.
    fn on_reset(&mut self) {
        self.reset = true;
    }

    /// After a start: every slot taken again from its cursor and its resume read to the end, through reset points.
    /// Returns how many replayed facts the resumes handed.
    fn resume(&mut self, s: &Store, ids: &[SeriesId], resets: &AtomicU64, crashed: bool) -> u64 {
        self.cs.clear();
        let mut replayed = 0;
        for c in 0..self.names.len() {
            let r = block_on(s.consumer(&self.names[c], Start::Now, Select::None));
            self.out
                .push(format!("take {} {}", self.names[c], r.is_ok()));
            self.cs.push(r.ok());
            let facts = positions(s, ids).len();
            self.latch_unsure[c] |= self.reset && facts > self.started_at[c];
            self.started_at[c] = facts;
            let lagged = if crashed && self.compare != Compare::Raw {
                self.confirmed[c]
            } else {
                0
            };
            let fold = self.compare == Compare::Masked && self.started_since_reset[c];
            let mut held: Option<Delivery> = None;
            loop {
                let ps = positions(s, ids);
                let mut got = self.take(c);
                let Some(last) = got.last().cloned() else {
                    break;
                };
                self.confirm(s, ids, c, &last);
                replayed += got
                    .iter()
                    .filter(|d| d.flags.replayed && matches!(d.kind, DeliveryKind::Fact(_)))
                    .count() as u64;
                if let Some(h) = held.take() {
                    match got.first_mut().map(|d| &mut d.kind) {
                        Some(DeliveryKind::Resync(r))
                            if r.cause == ResyncCause::Resume && r.forget_above.is_none() =>
                        {
                            r.forget_above = resync(&h).and_then(|p| p.forget_above);
                        }
                        _ => got.insert(0, h),
                    }
                }
                let reset = resync(&last).is_some_and(|r| r.cause == ResyncCause::ResetPoint);
                if fold && reset && lone_reset_part(&last) {
                    held = got.pop();
                }
                let _ = self.record(&ps, c, &got, false, lagged);
                if !reset {
                    break;
                }
                resets.fetch_add(1, Ordering::Relaxed);
            }
            if let Some(h) = held {
                let ps = positions(s, ids);
                let _ = self.record(&ps, c, &[h], false, lagged);
            }
        }
        replayed
    }

    fn step(&mut self, s: &Store, ids: &[SeriesId], wall: kvik::Timestamp, step: &Step) {
        match step {
            Step::Route(c, k) => {
                if let Some(cons) = &self.cs[*c] {
                    let r = block_on(cons.route(funnel(*k, ids)));
                    self.out.push(format!("route {}", r.is_ok()));
                    self.routed_since_reset[*c] |= self.reset && is_condition(*k);
                }
            }
            Step::Drain(c, n) => {
                let got = self.drain(s, ids, *c);
                if let Some(d) = got.get(*n).or(got.last().filter(|_| *n >= 4)) {
                    self.confirm(s, ids, *c, d);
                }
            }
            Step::Register(c, k) => {
                self.cs[*c] = None;
                self.confirmed[*c] = 0;
                self.routed_since_reset[*c] = false;
                self.latch_unsure[*c] = false;
                self.started_since_reset[*c] = self.reset;
                self.names[*c] = format!("r{}", self.out.len());
                let ps = positions(s, ids);
                let start = match k % 3 {
                    0 => Start::Now,
                    // Releases move the clock by hours: a start inside a released prefix is counted from the first step.
                    1 if self.compare == Compare::Lag && *k >= 128 => {
                        Start::Time(common::at(i64::from(*k % 16)))
                    }
                    1 => Start::Time(kvik::Timestamp(wall.0 - i64::from(*k % 5) * 1_000_000_000)),
                    _ => Start::Position(SavedPoint {
                        position: ps
                            .get(usize::from(*k) % (ps.len() + 1))
                            .copied()
                            .unwrap_or_default(),
                        stamp: ResetStamp::default(),
                    }),
                };
                let r = block_on(s.consumer(&self.names[*c], start, Select::None));
                self.out.push(format!(
                    "register {} {:?}",
                    k % 3,
                    r.as_ref().map(|_| ()).map_err(|e| format!("{e:?}")
                        .split(['(', ' ', '{'])
                        .next()
                        .unwrap()
                        .to_string())
                ));
                self.cs[*c] = r.ok();
                self.started_at[*c] = ps.len();
            }
            Step::Check(k) => {
                let ps = positions(s, ids);
                let Some(p) = ps.get(usize::from(*k) % (ps.len() + 1)).copied() else {
                    return;
                };
                let r = s.reader().check(SavedPoint {
                    position: p,
                    stamp: ResetStamp::default(),
                });
                self.out.push(match r {
                    Ok(PointCheck::VoidAbove(v)) => {
                        format!("check void above @{}", ordinal(&ps, v))
                    }
                    Ok(c) => format!("check {c:?}"),
                    Err(_) => "check err".into(),
                });
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct Tally {
    kept: AtomicU64,
    lost: AtomicU64,
    power: AtomicU64,
    resets: AtomicU64,
    starts: [AtomicU64; 3],
    checks: AtomicU64,
    replayed_after_restart: AtomicU64,
    triggers_before_reset: AtomicU64,
    releases: release::Tally,
}

impl Tally {
    fn assert_reached(self) {
        let n = |a: AtomicU64| a.into_inner();
        assert!(n(self.power) > 0, "some history loses power");
        assert!(n(self.kept) > 0, "some interrupted emit reaches the log");
        assert!(n(self.lost) > 0, "some reset loses a batch (Q-10551)");
        assert!(n(self.resets) > 0, "some resume pauses at a reset point");
        assert!(n(self.checks) > 0, "some history checks a saved point");
        assert!(
            n(self.triggers_before_reset) > 0,
            "some live trigger is compared before a reset (Q-11475)"
        );
        assert!(
            n(self.replayed_after_restart) > 0,
            "some resume after a clean restart replays a fact (Q-10553)"
        );
        for (k, s) in self.starts.into_iter().enumerate() {
            assert!(n(s) > 0, "some history starts a consumer by start kind {k}");
        }
    }
}

fn define_all(p: &Pair) -> Vec<SeriesId> {
    NAMES
        .iter()
        .map(|n| {
            let d = block_on(p.d().define_series(gauge(n))).unwrap();
            let m = block_on(p.m().define_series(gauge(n))).unwrap();
            assert_eq!(d, m);
            d
        })
        .collect()
}

static N: AtomicU64 = AtomicU64::new(0);

fn history_on_both(history: &[Step], t: &Tally, compare: Compare) -> (Vec<String>, Vec<String>) {
    let n = N.fetch_add(1, Ordering::SeqCst);
    // Every other history with a delivery bound of a few records, so catch-ups cross it (Q-12516).
    let records = n.is_multiple_of(2).then_some(8);
    let seal = match history.contains(&Step::Seal) {
        true => Duration::from_millis(5),
        false => kvik::LogConfig::default().seal_interval,
    };
    let mut p = Pair::with_records(&format!("crash-differential-{n}"), records, seal);
    let ids = define_all(&p);
    let mut d = Side::new(p.d(), compare);
    let mut m = Side::new(p.m(), compare);
    for step in history {
        if compare == Compare::Lag {
            p.advance(Duration::from_secs(1));
        }
        match step {
            Step::Emit(i, v) => {
                let r = p.reading(ids[*i], f64::from(*v % 8) * 10.0);
                let a = block_on(p.d().emit(std::slice::from_ref(&r))).is_ok();
                let b = block_on(p.m().emit(&[r])).is_ok();
                d.out.push(format!("emit {a}"));
                m.out.push(format!("emit {b}"));
            }
            Step::Advance(secs) => p.advance(Duration::from_secs(*secs)),
            Step::Crash { ops, power, lose } => {
                let r = p.reading(ids[0], 60.0);
                let consumers = d.cs.drain(..).flatten().collect();
                m.cs.clear();
                let told = p.crash(
                    consumers,
                    usize::from(*ops),
                    r,
                    *power,
                    usize::from(*lose),
                    &ids,
                );
                if told.reset {
                    d.on_reset();
                    m.on_reset();
                }
                t.kept
                    .fetch_add(u64::from(told.emit_kept), Ordering::Relaxed);
                t.lost.fetch_add(told.lost as u64, Ordering::Relaxed);
                t.power.fetch_add(u64::from(*power), Ordering::Relaxed);
                t.releases.crashed(&p);
                d.resume(p.d(), &ids, &t.resets, true);
                m.resume(p.m(), &ids, &t.resets, true);
            }
            Step::Seal => p.sealed(),
            Step::Lose => p.lose(&ids),
            Step::Restart => {
                d.cs.clear();
                m.cs.clear();
                p.restart();
                d.resume(p.d(), &ids, &t.resets, false);
                let n = m.resume(p.m(), &ids, &t.resets, false);
                t.replayed_after_restart.fetch_add(n, Ordering::Relaxed);
            }
            Step::Release { away } => {
                release::on_both(&mut p, &mut d, &mut m, &ids, *away, &t.releases);
            }
            other => {
                if let Step::Register(_, k) = other {
                    t.starts[usize::from(k % 3)].fetch_add(1, Ordering::Relaxed);
                }
                if let Step::Check(_) = other {
                    t.checks.fetch_add(1, Ordering::Relaxed);
                }
                let wall = p.w.clock.wall();
                d.step(p.d(), &ids, wall, other);
                m.step(p.m(), &ids, wall, other);
            }
        }
    }
    for c in 0..2 {
        d.drain(p.d(), &ids, c);
        m.drain(p.m(), &ids, c);
    }
    t.triggers_before_reset
        .fetch_add(d.triggers_before_reset, Ordering::Relaxed);
    (m.out, d.out)
}

/// The bridge's work: the durable store crashes mid-emit, with or without the power; the model is told whether the
/// emit survived and how many batches the reset took, then both resume every consumer from its cursor. Three
/// disagreements after a reset are left out of the comparison, each as narrowly as its pin below: a live fact's
/// `replayed` flag (Q-10270), the triggers and transitions of a condition routed since (Q-10272), and the reset point
/// a consumer started since sends as a part of its own (Q-10271). After a reset no live trigger is compared, and the
/// histories generate no catch-up trigger; live triggers are compared before the first reset only (Q-11475).
#[test]
fn deliveries_after_crashes_follow_the_model() {
    let t = Tally::default();
    // Q-10741: the configured count, capped so the deep shard ends inside its limit.
    let cases = ProptestConfig::default().cases.min(CASE_CAP);
    TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&steps(), |history| {
        let (m, d) = history_on_both(&history, &t, Compare::Masked);
        prop_assert_eq!(m, d);
        Ok(())
    })
    .unwrap();
    // Fewer histories miss a live trigger before a reset by chance (Q-12960): the test below reaches each at any count.
    if cases >= REACH_FROM {
        t.assert_reached();
    }
}

const CASE_CAP: u32 = 2_048;

/// The count of generated histories from which they are asked to reach every case themselves.
const REACH_FROM: u32 = 256;

/// Every case the property above is asked to reach, reached by fixed histories compared as its own are.
#[test]
fn fixed_histories_reach_every_case_the_crash_property_counts() {
    let crash = |ops, power, lose| Step::Crash { ops, power, lose };
    let histories = [
        vec![Step::Route(0, 4), Step::Emit(1, 6), Step::Drain(0, 5)],
        vec![Step::Route(0, 3), Step::Emit(0, 0), Step::Restart],
        // The second resume of the consumer registered after a reset pauses at its reset point.
        vec![
            Step::Emit(0, 7),
            Step::Route(0, 3),
            Step::Emit(1, 1),
            Step::Emit(1, 7),
            Step::Emit(2, 4),
            Step::Emit(0, 2),
            crash(0, true, 1),
            Step::Register(0, 113),
            crash(10, false, 2),
            Step::Check(0),
        ],
        vec![Step::Emit(0, 0), Step::Emit(1, 1), crash(15, true, 2)],
        vec![Step::Register(0, 0), Step::Register(1, 1)],
    ];
    let t = Tally::default();
    for h in histories {
        let (m, d) = history_on_both(&h, &t, Compare::Masked);
        assert_eq!(m, d, "{h:?}");
    }
    t.assert_reached();
}

/// Q-10553: a consumer started at a time after a reset begins after its start point, not at it.
#[test]
fn a_consumer_started_at_a_time_after_a_reset_begins_after_its_point_as_the_model_does() {
    let history = [
        Step::Crash {
            ops: 1,
            power: false,
            lose: 0,
        },
        Step::Advance(5),
        Step::Emit(0, 0),
        Step::Register(0, 4),
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), Compare::Masked);
    assert_eq!(m, d);
}

/// Q-10272: a latch left unsure by a trigger left out stays unsure over a later resume with no fact since.
#[test]
fn a_second_resume_after_live_facts_since_a_reset_leaves_the_latch_out() {
    let history = [
        Step::Route(0, 4),
        Step::Route(0, 1),
        Step::Crash {
            ops: 0,
            power: true,
            lose: 0,
        },
        Step::Emit(1, 38),
        Step::Emit(1, 43),
        Step::Emit(2, 0),
        Step::Drain(0, 4),
        Step::Crash {
            ops: 3,
            power: false,
            lose: 0,
        },
        Step::Crash {
            ops: 0,
            power: false,
            lose: 0,
        },
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), Compare::Masked);
    assert_eq!(m, d);
}

/// Q-10273: a resume's own confirmation raises the mark below which replayed facts after a crash are left out.
#[test]
fn a_resumes_confirmation_counts_towards_the_lag_left_out_after_a_crash() {
    let history = [
        Step::Crash {
            ops: 0,
            power: true,
            lose: 0,
        },
        Step::Register(1, 4),
        Step::Route(1, 0),
        Step::Crash {
            ops: 3,
            power: false,
            lose: 0,
        },
        Step::Crash {
            ops: 0,
            power: false,
            lose: 0,
        },
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), Compare::Masked);
    assert_eq!(m, d);
}

/// Q-10272: a drain confirms by index into the deliveries compared, not those taken, so a trigger left out on one
/// backend does not shift which delivery is confirmed.
#[test]
fn a_drain_confirms_the_same_compared_delivery_on_both_backends() {
    let history = [
        Step::Crash {
            ops: 0,
            power: true,
            lose: 0,
        },
        Step::Emit(1, 86),
        Step::Route(0, 4),
        Step::Route(0, 3),
        Step::Emit(0, 1),
        Step::Emit(0, 2),
        Step::Drain(0, 0),
        Step::Restart,
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), Compare::Masked);
    assert_eq!(m, d);
}

/// Q-10550: the masks follow a reset as the model is told of one, here a crash without a power loss.
#[test]
fn a_reset_without_a_power_loss_keys_the_masks_as_the_model_is_told() {
    let history = [
        Step::Route(0, 2),
        Step::Crash {
            ops: 1,
            power: false,
            lose: 0,
        },
        Step::Emit(2, 0),
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), Compare::Masked);
    assert_eq!(m, d);
}

/// Q-10270: a consumer registered after a reset has its live facts' `replayed` flags left out as a resumed one does.
#[test]
fn a_consumer_registered_after_a_reset_has_its_live_flags_left_out() {
    let history = [
        Step::Crash {
            ops: 1,
            power: false,
            lose: 0,
        },
        Step::Register(0, 7),
        Step::Route(0, 3),
        Step::Restart,
        Step::Emit(0, 0),
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), Compare::Masked);
    assert_eq!(m, d);
}

#[test]
fn a_fact_committed_after_a_power_loss_resume_is_flagged_as_the_model_flags_it() {
    let history = [
        Step::Route(0, 2),
        Step::Crash {
            ops: 0,
            power: true,
            lose: 0,
        },
        Step::Emit(2, 0),
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), Compare::Raw);
    assert_eq!(m, d);
}

#[test]
fn a_consumer_started_after_a_power_loss_resumes_as_the_model_resumes_it() {
    let history = [
        Step::Crash {
            ops: 0,
            power: true,
            lose: 0,
        },
        Step::Register(0, 4),
        Step::Route(0, 0),
        Step::Restart,
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), Compare::Raw);
    assert_eq!(m, d);
}

#[test]
fn a_condition_routed_after_a_power_loss_fires_with_the_models_cause() {
    let history = [
        Step::Emit(1, 246),
        Step::Crash {
            ops: 0,
            power: true,
            lose: 0,
        },
        Step::Route(0, 4),
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), Compare::Raw);
    assert_eq!(m, d);
}

#[test]
fn a_condition_routed_after_a_power_loss_fires_as_the_model_fires_it() {
    let history = [
        Step::Crash {
            ops: 0,
            power: true,
            lose: 0,
        },
        Step::Emit(1, 86),
        Step::Route(0, 4),
        Step::Emit(1, 32),
        Step::Emit(0, 0),
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), Compare::Raw);
    assert_eq!(m, d);
}

#[test]
fn a_resume_after_a_condition_routed_since_a_power_loss_carries_the_models_transition() {
    let history = [
        Step::Crash {
            ops: 0,
            power: true,
            lose: 0,
        },
        Step::Route(0, 5),
        Step::Emit(2, 6),
        Step::Emit(2, 72),
        Step::Drain(0, 4),
        Step::Crash {
            ops: 0,
            power: false,
            lose: 0,
        },
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), Compare::Raw);
    assert_eq!(m, d);
}

#[test]
fn a_condition_routed_before_a_power_loss_first_fires_after_it_with_the_models_cause() {
    let history = [
        Step::Route(1, 4),
        Step::Emit(1, 6),
        Step::Crash {
            ops: 0,
            power: true,
            lose: 0,
        },
        Step::Emit(1, 2),
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), Compare::Raw);
    assert_eq!(m, d);
}

#[test]
fn a_fact_confirmed_in_a_resume_and_replayed_after_a_crash_counts_as_a_lagging_cursor() {
    let history = [
        Step::Crash {
            ops: 0,
            power: true,
            lose: 0,
        },
        Step::Register(0, 4),
        Step::Route(0, 2),
        Step::Emit(2, 0),
        Step::Restart,
        Step::Crash {
            ops: 0,
            power: false,
            lose: 0,
        },
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), Compare::Masked);
    assert_eq!(m, d);
}

/// A segment zeroed while the store runs: a consumer that has its facts gets a plain resync, one that resumes below it
/// afterwards a reset point (`docs/spec.md` §4 Resync).
#[test]
fn a_loss_recorded_while_the_store_runs_is_delivered_as_the_model_delivers_it() {
    for restart in [false, true] {
        let mut history = vec![Step::Route(0, 3), Step::Route(1, 3), Step::Emit(0, 1)];
        history.extend([Step::Drain(0, 9), Step::Drain(1, 9), Step::Seal]);
        history.extend([Step::Emit(0, 2), Step::Seal, Step::Emit(1, 3)]);
        // The second consumer has the facts and confirms none.
        history.extend([Step::Drain(0, 9), Step::Seal]);
        history.extend([Step::Emit(0, 6), Step::Seal, Step::Lose]);
        history.extend(restart.then_some(Step::Restart));
        history.extend([Step::Emit(0, 4), Step::Drain(0, 9), Step::Drain(1, 9)]);
        history.extend([Step::Restart, Step::Emit(1, 5)]);
        let (m, d) = history_on_both(&history, &Tally::default(), Compare::Raw);
        assert_eq!(m, d);
        let told = |at: &str| {
            m.iter()
                .filter(|l| l.contains("ResetPoint") && l.contains(at))
                .count()
        };
        assert_eq!(
            (told("fa=None"), told("fa=Some")),
            if restart { (0, 1) } else { (2, 0) },
            "{m:#?}"
        );
    }
}
