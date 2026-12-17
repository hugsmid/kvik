//! Consumer deliveries over crashes and power losses compared with the model backend, told what each crash lost
//! (roadmap 5.5 steps 1 and 2: the crash bridge, and starts and saved points in generated histories).

#![forbid(unsafe_code)]

mod common;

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

#[derive(Clone, Debug)]
enum Step {
    Emit(usize, u8),
    Advance(u64),
    Route(usize, u8),
    Drain(usize, usize),
    /// A new consumer in the slot, started now, at a time, or at a saved point (by fact ordinal).
    Register(usize, u8),
    /// `Reader::check` of the saved point at a fact ordinal.
    Check(u8),
    Crash {
        ops: u8,
        power: bool,
    },
    Restart,
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let step = prop_oneof![
        10 => (0usize..3, any::<u8>()).prop_map(|(i, v)| Step::Emit(i, v)),
        3 => (0u64..3).prop_map(Step::Advance),
        3 => (0usize..2, 0u8..6).prop_map(|(c, k)| Step::Route(c, k)),
        5 => (0usize..2, 0usize..6).prop_map(|(c, n)| Step::Drain(c, n)),
        2 => (0usize..2, any::<u8>()).prop_map(|(c, k)| Step::Register(c, k)),
        1 => any::<u8>().prop_map(Step::Check),
        3 => (0u8..16, any::<bool>()).prop_map(|(ops, power)| Step::Crash { ops, power }),
        1 => Just(Step::Restart),
    ];
    prop::collection::vec(step, 1..40)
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
    /// Since a power loss: a live fact's `replayed` flag (Q-10270) and condition triggers (Q-10272) are left out of the
    /// comparison.
    after_power: bool,
    raw: bool,
    /// By slot, the fact ordinal of the last confirmation. A crash may lose confirmations the model keeps (the
    /// cursor may lag); facts at or below it replayed after a crash are left out of the comparison.
    confirmed: Vec<usize>,
}

fn ordinal(ps: &[Position], p: Position) -> usize {
    ps.partition_point(|q| *q <= p)
}

fn normal(ps: &[Position], d: &Delivery, live_after_power: bool) -> String {
    match &d.kind {
        DeliveryKind::Fact(f) => format!(
            "fact @{} s{} {:?} r={}",
            ordinal(ps, f.position),
            f.series.0,
            f.value,
            if live_after_power {
                "?".into()
            } else {
                d.flags.replayed.to_string()
            }
        ),
        DeliveryKind::Resync(r) => format!(
            "resync {:?} fa={:?} last={} {:?}",
            r.cause,
            r.forget_above.map(|p| ordinal(ps, p)),
            r.last,
            r.funnels
                .iter()
                .map(|f| (f.funnel.0, f.series.0, f.condition.clone(), f.transition))
                .collect::<Vec<_>>()
        ),
        DeliveryKind::Trigger(t) => format!("trigger f{} {:?} {:?}", t.funnel.0, t.state, t.cause),
        other => format!("{other:?}").split('(').next().unwrap().to_string(),
    }
}

/// A resume's reset point sent as a part of its own, followed by a resume without `forget_above`, is written as the
/// one resume that carries it, as the model sends it (Q-10271).
fn fold_reset_part(out: &mut Vec<String>, from: usize) {
    let mut i = from;
    while i + 1 < out.len() {
        let (a, b) = (&out[i], &out[i + 1]);
        if let (Some((who, fa)), Some((who2, rest))) = (
            a.split_once(": resync ResetPoint fa=")
                .map(|(w, r)| (w, r.trim_end_matches(" last=true []"))),
            b.split_once(": resync Resume fa=None "),
        ) && who == who2
        {
            out[i] = format!("{who}: resync Resume fa={fa} {rest}");
            out.remove(i + 1);
        }
        i += 1;
    }
}

impl Side {
    fn new(s: &Store, raw: bool) -> Side {
        let names: Vec<String> = ["c0", "c1"].iter().map(|n| n.to_string()).collect();
        let cs = names
            .iter()
            .map(|n| block_on(s.consumer(n, Start::Now, Select::None)).ok())
            .collect();
        Side {
            names,
            cs,
            out: Vec::new(),
            after_power: false,
            raw,
            confirmed: vec![0; 2],
        }
    }

    fn drain(&mut self, s: &Store, ids: &[SeriesId], c: usize) -> Vec<Delivery> {
        self.drain_as(s, ids, c, self.after_power, 0)
    }

    fn drain_as(
        &mut self,
        s: &Store,
        ids: &[SeriesId],
        c: usize,
        mask: bool,
        lagged: usize,
    ) -> Vec<Delivery> {
        let ps = positions(s, ids);
        let mut got = Vec::new();
        if let Some(cons) = self.cs[c].as_mut() {
            while let Some(d) = cons.try_next().unwrap() {
                let trigger = mask && matches!(&d.kind, DeliveryKind::Trigger(_));
                let lag = trigger
                    || matches!(&d.kind, DeliveryKind::Fact(f) if d.flags.replayed && ordinal(&ps, f.position) <= lagged);
                if !lag {
                    self.out
                        .push(format!("{}: {}", self.names[c], normal(&ps, &d, mask)));
                }
                got.push(d);
            }
        }
        got
    }

    /// After a start: every slot taken again from its cursor and its resume read to the end, through reset points.
    fn resume(&mut self, s: &Store, ids: &[SeriesId], resets: &AtomicU64, crashed: bool) {
        self.cs.clear();
        for c in 0..self.names.len() {
            let from = self.out.len();
            let r = block_on(s.consumer(&self.names[c], Start::Now, Select::None));
            self.out
                .push(format!("take {} {}", self.names[c], r.is_ok()));
            self.cs.push(r.ok());
            loop {
                let lagged = if crashed && !self.raw {
                    self.confirmed[c]
                } else {
                    0
                };
                let got = self.drain_as(s, ids, c, false, lagged);
                let Some(last) = got.last() else { break };
                let reset = resync(last).is_some_and(|r| r.cause == ResyncCause::ResetPoint);
                block_on(self.cs[c].as_ref().unwrap().confirm(last.id)).unwrap();
                if !reset {
                    break;
                }
                resets.fetch_add(1, Ordering::Relaxed);
            }
            if !self.raw {
                fold_reset_part(&mut self.out, from);
            }
        }
    }

    fn step(&mut self, s: &Store, ids: &[SeriesId], wall: kvik::Timestamp, step: &Step) {
        match step {
            Step::Route(c, k) => {
                if let Some(cons) = &self.cs[*c] {
                    let r = block_on(cons.route(funnel(*k, ids)));
                    self.out.push(format!("route {}", r.is_ok()));
                }
            }
            Step::Drain(c, n) => {
                let got = self.drain(s, ids, *c);
                if let Some(d) = got.get(*n).or(got.last().filter(|_| *n >= 4)) {
                    block_on(self.cs[*c].as_ref().unwrap().confirm(d.id)).unwrap();
                    let at = ordinal(&positions(s, ids), d.position);
                    self.confirmed[*c] = self.confirmed[*c].max(at);
                }
            }
            Step::Register(c, k) => {
                self.cs[*c] = None;
                self.confirmed[*c] = 0;
                self.names[*c] = format!("r{}", self.out.len());
                let ps = positions(s, ids);
                let start = match k % 3 {
                    0 => Start::Now,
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
}

static N: AtomicU64 = AtomicU64::new(0);

/// With `raw`, nothing is left out of the comparison: the pinned disagreements show.
fn history_on_both(history: &[Step], t: &Tally, raw: bool) -> (Vec<String>, Vec<String>) {
    let mut p = Pair::new(&format!(
        "crash-differential-{}",
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let ids: Vec<SeriesId> = NAMES
        .iter()
        .map(|n| {
            let d = block_on(p.d().define_series(gauge(n))).unwrap();
            let m = block_on(p.m().define_series(gauge(n))).unwrap();
            assert_eq!(d, m);
            d
        })
        .collect();
    let mut d = Side::new(p.d(), raw);
    let mut m = Side::new(p.m(), raw);
    for step in history {
        match step {
            Step::Emit(i, v) => {
                let r = p.reading(ids[*i], f64::from(*v % 8) * 10.0);
                let a = block_on(p.d().emit(std::slice::from_ref(&r))).is_ok();
                let b = block_on(p.m().emit(&[r])).is_ok();
                d.out.push(format!("emit {a}"));
                m.out.push(format!("emit {b}"));
            }
            Step::Advance(secs) => p.advance(Duration::from_secs(*secs)),
            Step::Crash { ops, power } => {
                let r = p.reading(ids[0], 60.0);
                let consumers = d.cs.drain(..).flatten().collect();
                m.cs.clear();
                let told = p.crash(consumers, usize::from(*ops), r, *power, &ids);
                d.after_power |= *power && !raw;
                m.after_power |= *power && !raw;
                t.kept
                    .fetch_add(u64::from(told.emit_kept), Ordering::Relaxed);
                t.lost.fetch_add(told.lost as u64, Ordering::Relaxed);
                t.power.fetch_add(u64::from(*power), Ordering::Relaxed);
                d.resume(p.d(), &ids, &t.resets, true);
                m.resume(p.m(), &ids, &t.resets, true);
            }
            Step::Restart => {
                d.cs.clear();
                m.cs.clear();
                p.restart();
                d.resume(p.d(), &ids, &t.resets, false);
                m.resume(p.m(), &ids, &t.resets, false);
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
    (m.out, d.out)
}

/// The bridge's work: the durable store crashes mid-emit, with or without the power; the model is told whether the
/// emit survived and how many batches the power loss took, then both resume every consumer from its cursor.
/// Three disagreements are left out of the comparison and pinned below: after a power loss a live fact's `replayed`
/// flag (Q-10270) and condition triggers (Q-10272), and the reset point a resume sends as a part of its own (Q-10271).
#[test]
fn deliveries_after_crashes_follow_the_model() {
    let t = Tally::default();
    let cases = (ProptestConfig::default().cases / 4).max(16);
    TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&steps(), |history| {
        let (m, d) = history_on_both(&history, &t, false);
        prop_assert_eq!(m, d);
        Ok(())
    })
    .unwrap();
    assert!(t.power.into_inner() > 0, "some history loses power");
    assert!(
        t.kept.into_inner() > 0,
        "some interrupted emit reaches the log"
    );
    assert!(
        t.resets.into_inner() > 0,
        "some resume pauses at a reset point"
    );
    assert!(
        t.checks.into_inner() > 0,
        "some history checks a saved point"
    );
    for (k, s) in t.starts.into_iter().enumerate() {
        assert!(
            s.into_inner() > 0,
            "some history starts a consumer by start kind {k}"
        );
    }
}

#[test]
#[ignore = "Q-10270: after a power loss the model flags a fact committed after the resume as replayed, the durable engine as live"]
fn a_fact_committed_after_a_power_loss_resume_is_flagged_as_the_model_flags_it() {
    let history = [
        Step::Route(0, 2),
        Step::Crash {
            ops: 0,
            power: true,
        },
        Step::Emit(2, 0),
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), true);
    assert_eq!(m, d);
}

#[test]
#[ignore = "Q-10271: a consumer started at a time after a power loss resumes on the durable engine with a reset point part the model does not send"]
fn a_consumer_started_after_a_power_loss_resumes_as_the_model_resumes_it() {
    let history = [
        Step::Crash {
            ops: 0,
            power: true,
        },
        Step::Register(0, 4),
        Step::Route(0, 0),
        Step::Restart,
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), true);
    assert_eq!(m, d);
}

#[test]
#[ignore = "Q-10272: a condition routed after a power loss first fires with cause Reattach on the model, Timer on the durable engine"]
fn a_condition_routed_after_a_power_loss_fires_with_the_models_cause() {
    let history = [
        Step::Emit(1, 246),
        Step::Crash {
            ops: 0,
            power: true,
        },
        Step::Route(0, 4),
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), true);
    assert_eq!(m, d);
}

#[test]
#[ignore = "Q-10272: a condition routed after a power loss fires on the durable engine and not on the model"]
fn a_condition_routed_after_a_power_loss_fires_as_the_model_fires_it() {
    let history = [
        Step::Crash {
            ops: 0,
            power: true,
        },
        Step::Emit(1, 86),
        Step::Route(0, 4),
        Step::Emit(1, 32),
        Step::Emit(0, 0),
    ];
    let (m, d) = history_on_both(&history, &Tally::default(), true);
    assert_eq!(m, d);
}
