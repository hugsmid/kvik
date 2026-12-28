//! Generated histories run twice: every start judged off the lock with calls falling while it is, and the same calls
//! after a start judged under the lock. Every delivery, state and checkpoint is the same.

use proptest::prelude::*;
use proptest::test_runner::{RngSeed, TestRunner};

use super::super::tests::emit_all;
use super::*;
use crate::series::ParameterChange;
use crate::time::Timestamp;
use crate::types::Reading;

const SERIES: [&str; 3] = ["hall/a/w", "hall/b/w", "hall/c/w"];

#[derive(Clone, Debug)]
enum Op {
    /// Series, value, seconds before now it is of (after, below 0), seconds the clock moves first.
    Emit(usize, f64, i64, u64),
    Clock(u64),
    /// Takes so many deliveries, confirming them.
    Poll(usize),
    Unwatch(usize),
    Interval(usize, u64),
    Define(usize),
    /// What the log holds is as if changed: every job begins again.
    Void,
    /// Watches a gate, the calls falling while it is judged.
    Watch(Gate, Vec<Op>),
    /// Restarts, the calls falling while the take is judged.
    Restart(u64, Vec<Op>),
}

fn gate() -> impl Strategy<Value = Gate> {
    let width = prop_oneof![
        Just(60u64),
        Just(600),
        Just(3_600),
        Just(7_200),
        Just(90_000)
    ];
    let pace = prop_oneof![
        (Just(1u64), prop_oneof![Just(0u64), Just(60), Just(300)]),
        (
            prop_oneof![Just(60u64), Just(600), Just(3_600)],
            prop_oneof![Just(0u64), Just(60), Just(900), Just(5_400)]
        ),
    ];
    let of = prop_oneof![
        Just(Aggregate::Avg),
        Just(Aggregate::Min),
        Just(Aggregate::Max),
        Just(Aggregate::Count),
        Just(Aggregate::Last)
    ];
    let stale = proptest::option::weighted(0.3, 60u64..4_000);
    (0usize..4, width, pace, of, stale, any::<bool>()).prop_map(
        |(series, width, (cadence, hold), of, stale, up)| {
            let input = match SERIES.get(series) {
                Some(s) => Input::window(*s, secs(width), of),
                None => Input::window_each(secs(width), of),
            }
            .cadence(secs(cadence));
            let level = Level::above(20.0).clear(12.0);
            let level = if up {
                level.hold_up(secs(hold))
            } else {
                level.hold_down(secs(hold))
            };
            let mut g = Gate::levels(input, [level]);
            if series >= SERIES.len() {
                g = g.each("hall/*/w");
            }
            stale.map_or(g.clone(), |s| g.stale_after(secs(s)))
        },
    )
}

/// A gate judged on values alone, never a start of its own.
fn value_gate() -> impl Strategy<Value = Gate> {
    (0usize..3, 1u32..20)
        .prop_map(|(s, d)| Gate::change(Input::value(SERIES[s])).deadband(f64::from(d)))
}

fn emit_op() -> impl Strategy<Value = Op> {
    let back = prop_oneof![4 => Just(0i64), 2 => 1i64..7_200, 1 => -300i64..0];
    (0usize..3, -5i32..45, back, 0u64..200)
        .prop_map(|(s, v, back, step)| Op::Emit(s, f64::from(v), back, step))
}

fn call() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => emit_op(),
        2 => (1u64..1_000).prop_map(Op::Clock),
        2 => (0usize..5).prop_map(Op::Poll),
        1 => (0usize..5).prop_map(Op::Unwatch),
        1 => (0usize..3, 30u64..3_000).prop_map(|(s, n)| Op::Interval(s, n)),
        1 => (0usize..3).prop_map(Op::Define),
        1 => Just(Op::Void),
    ]
}

fn while_judged() -> impl Strategy<Value = Vec<Op>> {
    let second =
        (prop_oneof![2 => gate(), 1 => value_gate()]).prop_map(|g| Op::Watch(g, Vec::new()));
    let call = prop_oneof![9 => call(), 1 => second];
    proptest::collection::vec(call, 0..14)
}

/// Calls while a take is judged: no poll, which the consumer cannot make before it returns.
fn while_taken() -> impl Strategy<Value = Vec<Op>> {
    let call =
        prop_oneof![8 => emit_op(), 1 => (1u64..1_000).prop_map(Op::Clock), 1 => Just(Op::Void)];
    proptest::collection::vec(call, 0..14)
}

fn script() -> impl Strategy<Value = Vec<Op>> {
    let restart = (prop_oneof![Just(0u64), 1u64..9_000], while_taken())
        .prop_map(|(away, during)| Op::Restart(away, during));
    let op = prop_oneof![
        6 => call(),
        3 => (gate(), while_judged()).prop_map(|(g, during)| Op::Watch(g, during)),
        1 => value_gate().prop_map(|g| Op::Watch(g, Vec::new())),
        1 => restart,
    ];
    let first = (gate(), while_judged()).prop_map(|(g, during)| Op::Watch(g, during));
    (
        proptest::collection::vec(emit_op(), 5..60),
        first,
        proptest::collection::vec(op, 0..12),
    )
        .prop_map(|(mut before, first, after)| {
            before.push(first);
            before.extend(after);
            before
        })
}

struct Run {
    rig: Rig,
    w: Arc<Writer>,
    /// Starts are judged off the lock.
    apart: bool,
    series: Vec<SeriesId>,
    /// Read by no gate.
    beyond: SeriesId,
    /// A take replays; else its bound is no facts.
    replay: bool,
    watched: usize,
    defined: usize,
    log: Vec<String>,
    /// What each poll took off the lock, which the run under it takes too: less is ready while a gate starts.
    polled: std::collections::VecDeque<usize>,
}

impl Run {
    fn new(name: &str, polled: Option<Vec<usize>>, replay: bool) -> Run {
        let apart = polled.is_none();
        let polled = polled.unwrap_or_default();
        let mut rig = Rig::new(&format!("{name}-{apart}"));
        // Bounded by facts: a checkpoint's instant is that of the last pump's timers, which wait for a start.
        let facts = if replay { 1_000 } else { 0 };
        let bound = ReplayMax::new(secs(86_400), facts);
        let conditions = ConditionsConfig::default().replay_max(bound);
        rig.config = rig.config.clone().conditions(conditions);
        let w = rig.open();
        let series = SERIES.iter().map(|n| gauge(&w, n)).collect();
        let beyond = gauge(&w, "yard/a/w");
        let mut run = Run {
            beyond,
            replay,
            rig,
            w,
            apart,
            series,
            watched: 0,
            defined: 0,
            log: Vec::new(),
            polled: polled.into(),
        };
        run.here();
        take(&run.w);
        run.w.route("c", &Funnel::facts(Select::All)).unwrap();
        run
    }

    fn here(&mut self) {
        let here = !self.apart;
        self.w.hub().unwrap().run(|d, _| d.start_here(here));
    }

    /// `call` on a thread of its own with `during` falling while its start is judged, or before it.
    fn beside(&mut self, call: impl FnOnce(&Writer) + Send + 'static, during: &[Op]) {
        if !self.apart {
            call(&self.w);
            during.iter().for_each(|op| self.step(op));
            return;
        }
        let judging = self.rig.pause(Point::GateJudge);
        let w = self.w.clone();
        let t = std::thread::spawn(move || call(&w));
        // A take with nothing to judge ends without a pause.
        while !judging.has_reached() && !t.is_finished() {
            std::thread::yield_now();
        }
        let mut second = Vec::new();
        for op in during {
            match op {
                Op::Watch(g, _) => {
                    let (name, g, w) = (self.name(), g.clone(), self.w.clone());
                    let gates = |w: &Writer| w.gates("c").unwrap().len();
                    let before = gates(&self.w);
                    second.push(std::thread::spawn(move || {
                        w.watch("c", &name, &g).unwrap();
                    }));
                    while gates(&self.w) == before {
                        std::thread::yield_now();
                    }
                }
                op => self.step(op),
            }
        }
        judging.release();
        t.join().unwrap();
        second.into_iter().for_each(|t| t.join().unwrap());
    }

    fn name(&mut self) -> String {
        self.watched += 1;
        format!("g{}", self.watched)
    }

    /// Commits a fact no gate reads. While a transition is unconfirmed the checkpoint is a snapshot from before it, older
    /// or newer by what the last pump took: with a bound of no facts that alone would decide between replay and reseed.
    fn pass_the_bound(&self) {
        let now = self.rig.clock.wall();
        emit_all(&self.w, &[Reading::new(self.beyond, now, Value::F64(0.0))]);
        self.w.hub().unwrap().run(|d, c| d.pump(c));
    }

    fn step(&mut self, op: &Op) {
        match op {
            Op::Emit(s, v, back, step) => {
                self.rig.clock.advance(secs(*step));
                let t = Timestamp(self.rig.clock.wall().0 - back * 1_000_000_000);
                emit_all(&self.w, &[Reading::new(self.series[*s], t, Value::F64(*v))]);
            }
            Op::Clock(n) => self.rig.clock.advance(secs(*n)),
            Op::Poll(n) => {
                let ready = match self.apart {
                    true => *n,
                    false => self.polled.pop_front().expect("the same polls"),
                };
                let got: Vec<Delivery> = (0..ready).map_while(|_| next(&self.w)).collect();
                self.log.extend(shown(&got));
                if self.apart {
                    self.polled.push_back(got.len());
                } else if ready < *n {
                    // The poll that found nothing ready may still have ended a resume.
                    let hub = self.w.hub().unwrap();
                    hub.run(|d, _| d.withhold(true));
                    assert!(next(&self.w).is_none(), "nothing was ready");
                    hub.run(|d, _| d.withhold(false));
                }
            }
            Op::Unwatch(k) => {
                let _ = self.w.unwatch("c", &format!("g{}", k + 1));
            }
            Op::Interval(s, n) => {
                let change = ParameterChange {
                    expected_interval: Some(secs(*n)),
                    ..ParameterChange::default()
                };
                let id = self.series[*s];
                self.w.set_parameters(id, Timestamp::MIN, &change).unwrap();
            }
            Op::Define(k) => {
                self.defined = self.defined.max(k + 1);
                gauge(&self.w, &format!("hall/more{k}/w"));
            }
            Op::Void => self.w.hub().unwrap().run(|d, _| d.void_starts()),
            Op::Watch(g, during) => {
                let (name, g) = (self.name(), g.clone());
                self.beside(
                    move |w| {
                        w.watch("c", &name, &g).unwrap();
                    },
                    during,
                );
            }
            Op::Restart(away, during) => {
                if !self.replay {
                    self.pass_the_bound();
                }
                self.w.release("c");
                self.w.shutdown().unwrap();
                self.rig.clock.advance(secs(*away));
                // The old writer's threads hold it no more.
                self.w = self.rig.open();
                self.here();
                self.beside(take, during);
            }
        }
    }

    /// Everything delivered, and what is left of the gates and their checkpoint.
    fn end(mut self) -> (Vec<String>, Vec<usize>) {
        let left = rest(&self.w);
        self.log.extend(shown(&left));
        let hub = self.w.hub().unwrap().clone();
        let (states, checkpoint, st, failed) = hub.run(|d, _| {
            (
                d.gate_states("c"),
                d.checkpoint_now("c"),
                d.delivery_stats(),
                d.starts_failed(),
            )
        });
        assert_eq!(failed, 0, "no job failed");
        self.log.push(format!("{states:?} {checkpoint:?}"));
        self.log.push(format!(
            "{} {} {} {} {}",
            st.gates_reseeded,
            st.transitions_not_replayed,
            st.transitions_not_delivered,
            st.gate_errors,
            st.instances_refused
        ));
        assert_eq!(state(&self.w), None);
        self.w.shutdown().unwrap();
        (self.log, self.polled.into())
    }
}

fn same(name: &str, script: &[Op], replay: bool) {
    let run = |polled| {
        let mut run = Run::new(name, polled, replay);
        script.iter().for_each(|op| run.step(op));
        run.end()
    };
    let (apart, polled) = run(None);
    let (here, _) = run(Some(polled));
    for (i, (a, b)) in apart.iter().zip(&here).enumerate() {
        assert_eq!(a, b, "{i} of {} and {}", apart.len(), here.len());
    }
    assert_eq!(apart.len(), here.len());
}

#[test]
fn a_resume_ended_by_a_poll_during_a_start_has_the_state_as_of_that_poll() {
    let gate = || {
        let input = Input::window(SERIES[0], secs(60), Aggregate::Avg).cadence(secs(1));
        Gate::levels(input, [Level::above(20.0).clear(12.0)])
    };
    let now = |step| Op::Emit(0, 0.0, 0, step);
    let mut script: Vec<Op> = (0..5).map(|_| now(0)).collect();
    script.extend([
        Op::Watch(gate(), vec![now(30)]),
        Op::Poll(1),
        Op::Poll(3),
        Op::Restart(0, Vec::new()),
        // Nothing is handed out, but the poll makes up the resync, before the fact (Q-13325, Q-13802).
        Op::Watch(gate(), vec![Op::Poll(1), now(1)]),
    ]);
    same("resume-ended", &script, true);
}

/// The parts the property runs in, a deep shard each: a case takes about 0.25 s, more on a runner.
const PARTS: u32 = 8;

/// Part `part` of [`PARTS`], each an equal share of the configured cases.
fn a_start_judged_off_the_lock(part: u32) {
    let config = ProptestConfig::default();
    let rng_seed = match config.rng_seed {
        RngSeed::Fixed(s) => RngSeed::Fixed(s.wrapping_add(u64::from(part))),
        random => random,
    };
    // Each shrink step runs a history twice.
    let mut runner = TestRunner::new(ProptestConfig {
        cases: config.cases.div_ceil(PARTS),
        max_shrink_iters: 512,
        failure_persistence: None,
        rng_seed,
        ..config
    });
    let name = format!("differential-{part}");
    runner
        .run(&(script(), any::<bool>()), |(script, replay)| {
            same(&name, &script, replay);
            Ok(())
        })
        .unwrap();
}

macro_rules! parts {
    ($($name:ident: $part:literal,)*) => {$(
        #[test]
        fn $name() {
            a_start_judged_off_the_lock($part);
        }
    )*};
}

parts! {
    a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_1: 1,
    a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_2: 2,
    a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_3: 3,
    a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_4: 4,
    a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_5: 5,
    a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_6: 6,
    a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_7: 7,
    a_start_judged_off_the_lock_delivers_what_one_judged_under_it_does_part_8: 8,
}
