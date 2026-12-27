//! A gate's start with the fold's middle kept, the look-back read once and the window seeded once (Q-13449) against
//! the same core over the fold as it was, and against `judge`.

use std::cell::Cell;

use kvik_model::gate::{
    ConditionId, Gate, Input, Kind, Level, Selector, Transition, Window, judge,
};
use kvik_model::summary::{Aggregate, Params};
use kvik_model::types::{
    HOUR, Kind as SeriesKind, MINUTE, Nanos, Position, Quality, SECOND, SeriesId, StateKey, Value,
};
use proptest::prelude::*;

use super::differential::{Drive, Log, S, arb_drive, run};
use super::tests::Failing;
use super::{Body, Core, FactItem, History, HistoryError, SeriesParams, SeriesState};
use crate::wfold::{Sourced, present};

const DAY: Nanos = 24 * HOUR;
const NAMES: [&str; 3] = ["s0", "s1", "s2"];

/// A series' parameters and the names its facts' states take.
fn params_of(kind: usize, staleness: Option<Nanos>) -> SeriesParams {
    let params = match kind {
        0 => Params::new(SeriesKind::Gauge, staleness),
        1 => Params::new(SeriesKind::Counter, staleness),
        2 => Params::new(SeriesKind::State, staleness),
        _ => Params::interval(MINUTE, 0),
    };
    let states = if kind == 2 { &NAMES[..] } else { &[] };
    SeriesParams {
        params,
        states: states.iter().map(|n| (*n).to_string()).collect(),
    }
}

fn aggregate(kind: usize, k: usize) -> Aggregate {
    use Aggregate as A;
    let of: &[Aggregate] = match kind {
        0 => &[A::Avg, A::Count, A::Max, A::Integral, A::Last, A::Min],
        1 => &[A::Increase, A::Rate, A::Count, A::Last],
        2 => &[
            A::TimeInState(StateKey::Name("s0".into())),
            A::Last,
            A::Count,
        ],
        _ => &[A::Sum, A::Count, A::Max, A::Last],
    };
    of[k % of.len()].clone()
}

/// The size of an aggregate's usual values over a window of `width`, for the boundaries drawn.
fn scale(a: &Aggregate, width: Nanos) -> f64 {
    let secs = width as f64 / SECOND as f64;
    match a {
        Aggregate::Integral => 5.0 * secs,
        Aggregate::TimeInState(_) => secs / 2.0,
        Aggregate::Rate => 5.0 / secs,
        Aggregate::Sum | Aggregate::Increase => 40.0,
        _ => 5.0,
    }
}

#[derive(Clone, Debug)]
struct Drawn {
    aggregate: usize,
    width: usize,
    kind: u8,
    at: (u8, u8),
    holds: (Nanos, Nanos),
    coverage: u16,
    stale: bool,
}

/// A cadence with the widths of the case and holds that keep its look-back within some 1,500 ticks.
#[derive(Clone, Debug)]
struct Shape {
    cadence: Nanos,
    widths: [Nanos; 2],
    gates: Vec<Drawn>,
}

fn arb_shape() -> impl Strategy<Value = Shape> {
    let cadence = prop_oneof![
        2 => Just((SECOND, 6 * MINUTE)),
        2 => Just((10 * SECOND, HOUR)),
        3 => Just((MINUTE, 6 * HOUR)),
        1 => Just((MINUTE, 13 * HOUR)),
        3 => Just((10 * MINUTE, 13 * HOUR)),
        2 => Just((HOUR, 13 * HOUR)),
    ];
    let width = || {
        prop_oneof![
            1 => MINUTE..=15 * MINUTE,
            2 => 15 * MINUTE..=3 * HOUR,
            1 => (1i64..=180).prop_map(|m| m * MINUTE),
            2 => 3 * HOUR..=2 * DAY,
            1 => 2 * DAY..=30 * DAY,
        ]
    };
    (cadence, width(), width()).prop_flat_map(|((cadence, most), a, b)| {
        let hold = move || {
            prop_oneof![
                2 => Just(0),
                1 => Just(12 * HOUR),
                4 => 1..=most,
                1 => Just(most),
            ]
            .prop_map(move |h: Nanos| h.min(most))
        };
        let drawn = (
            0usize..6,
            0usize..2,
            0u8..4,
            (1u8..12, 0u8..6),
            (hold(), hold()),
            prop_oneof![3 => Just(0u16), 1 => 1u16..900],
            prop::bool::weighted(0.2),
        )
            .prop_map(
                |(aggregate, width, kind, at, holds, coverage, stale)| Drawn {
                    aggregate,
                    width,
                    kind,
                    at,
                    holds,
                    coverage,
                    stale,
                },
            );
        prop::collection::vec(drawn, 1..4).prop_map(move |gates| Shape {
            cadence,
            widths: [a, b],
            gates,
        })
    })
}

impl Shape {
    fn gates(&self, series: usize) -> Vec<Gate> {
        self.gates
            .iter()
            .map(|g| {
                let width = self.widths[g.width];
                let aggregate = aggregate(series, g.aggregate);
                let unit = scale(&aggregate, width) / 5.0;
                let (at, gap) = (f64::from(g.at.0) * unit, f64::from(g.at.1) * unit);
                let state = series == 2 && aggregate == Aggregate::Last;
                let kind = match g.kind {
                    0 | 1 if !state => Kind::Levels(vec![
                        Level::at(at).clear(at - gap).hold(g.holds.0, g.holds.1),
                    ]),
                    3 if !state => Kind::Change { deadband: gap },
                    _ => {
                        let member = if state {
                            Value::Str(NAMES[usize::from(g.at.0) % 3].into())
                        } else {
                            Value::Num(f64::from(g.at.0))
                        };
                        Kind::Set {
                            members: vec![member],
                            hold_on: g.holds.0,
                            hold_off: g.holds.1,
                        }
                    }
                };
                Gate {
                    selector: Selector::Series(S),
                    input: Input::Window(Window {
                        width,
                        aggregate,
                        min_coverage: g.coverage,
                        cadence: self.cadence,
                    }),
                    kind,
                    stale_after: g.stale.then_some(3 * self.cadence),
                }
            })
            .collect()
    }

    /// The longest look-back of the case.
    fn look_back(&self) -> Nanos {
        let hold = |g: &Drawn| g.holds.0.max(g.holds.1);
        let longest = self.gates.iter().map(hold).max().unwrap_or(0);
        (2 * longest).min(DAY)
    }
}

/// One step of a history: how far the clock moves (of 256), what happens, and draws for it.
type Step = (u8, u8, i64, u8, u8);

fn arb_steps(n: std::ops::Range<usize>) -> impl Strategy<Value = Vec<Step>> {
    prop::collection::vec(
        (any::<u8>(), 0u8..32, any::<i64>(), any::<u8>(), any::<u8>()),
        n,
    )
}

struct Case {
    log: Log,
    until: Nanos,
    /// A parameter changed where a later start's look-back may see it: `judge` takes those of the start throughout.
    redefined: bool,
}

/// A history, the gates watched one after another beside more of it, and what follows; the clock crosses the look-back
/// before the first watch, and some 700 cadences at most after it.
fn case(shape: &Shape, kind: usize, versioned: bool, before: &[Step], after: &[Step]) -> Case {
    let gates = shape.gates(kind);
    let mut log = Log::default();
    let mut now = 1_000 * DAY + 17 * SECOND;
    let grid = if kind == 3 { MINUTE } else { 1 };
    log.define_sp(now, S, params_of(kind, None));
    let mut put: Vec<Nanos> = Vec::new();
    let mut redefined = false;
    let deep = shape.widths[0].max(shape.widths[1]);
    let history = (shape.look_back() + deep / 4 + MINUTE) / before.len().max(1) as i64;
    let runs = [
        (before, history),
        (after, 700 * shape.cadence / after.len().max(1) as i64),
    ];
    let mut ids = 0;
    for (k, (steps, most)) in runs.into_iter().enumerate() {
        for &(dt, op, off, x, v) in steps {
            now += most / 256 * i64::from(dt);
            let old = (!put.is_empty())
                .then(|| put[usize::try_from(off.rem_euclid(put.len() as i64)).unwrap()]);
            let t = match (op, old) {
                (0..=2, Some(t)) => t,
                (3, _) => now + off.rem_euclid(HOUR),
                (4..=5, _) => now - off.rem_euclid(deep + 2 * HOUR),
                (6..=8, _) => now - off.rem_euclid(2 * HOUR),
                (9..=12, _) => now - off.rem_euclid(3 * MINUTE),
                _ => now - off.rem_euclid(SECOND),
            };
            match op {
                29 if x < 128 => log.reset(now),
                30 if x < 128 => {
                    redefined = true;
                    let stale = [None, Some(MINUTE), Some(HOUR)][usize::from(x) % 3];
                    log.define_sp(now, S, params_of(kind, stale));
                }
                31 => log.other(now),
                _ => {
                    let t = t - t.rem_euclid(grid);
                    put.push(t);
                    let value = match kind {
                        2 => Value::Str(NAMES[usize::from(v) % 3].into()),
                        1 if v % 8 == 0 => Value::Num(0.0),
                        _ => Value::Num(f64::from(v % 21) / 2.0),
                    };
                    let (value, quality) = match x {
                        0..=19 => (value, Quality::Bad),
                        20..=25 => (Value::Absent, Quality::Bad),
                        _ => (value, Quality::Good),
                    };
                    let version = versioned.then_some(u64::from(x % 4));
                    log.fact_v(S, now, t, value, quality, version);
                }
            }
            if k == 1 && ids < gates.len() && dt % 3 == 0 {
                log.watch(now, ConditionId(ids as u32 + 1), gates[ids].clone());
                ids += 1;
            }
        }
        if k == 0 {
            log.watch(now, ConditionId(1), gates[0].clone());
            ids = 1;
        }
    }
    let until = log.last_commit() + 100 * shape.cadence;
    Case {
        log,
        until,
        redefined,
    }
}

proptest! {
    /// Every transition in order, every state and what each instance has pending equal the core's over the fold as it
    /// was, and `judge`'s.
    #[test]
    fn a_gate_starts_and_goes_on_as_with_the_present_fold(
        shape in arb_shape(),
        kind in 0usize..4,
        versioned in prop::bool::weighted(0.3),
        before in arb_steps(0..60),
        after in arb_steps(0..24),
        drive in arb_drive(),
    ) {
        let c = case(&shape, kind, versioned, &before, &after);
        let (want, was) = present::with(|| run(&c.log, &drive, c.until));
        let (got, core) = run(&c.log, &drive, c.until);
        prop_assert_eq!(&got, &want);
        prop_assert_eq!(core.states(), was.states());
        prop_assert_eq!(&core, &was);
        if !c.redefined {
            let model = judge(&c.log.entries, c.until).expect("valid log");
            prop_assert_eq!(&got, &model.transitions);
            prop_assert_eq!(core.states(), model.states);
        }
    }
}

/// A history counting its `readings` calls, the one of number `fail` failing.
struct Counting<'a> {
    replay: &'a super::Replay,
    calls: Cell<usize>,
    fail: Option<usize>,
}

impl<'a> Counting<'a> {
    fn new(replay: &'a super::Replay, fail: Option<usize>) -> Self {
        Counting {
            replay,
            calls: Cell::new(0),
            fail,
        }
    }
}

impl History for Counting<'_> {
    fn series(
        &self,
        s: SeriesId,
        now: Nanos,
        through: Position,
    ) -> Result<SeriesState, HistoryError> {
        self.replay.series(s, now, through)
    }

    fn at_look_back(
        &self,
        s: SeriesId,
        from: Nanos,
        through: Position,
    ) -> Result<SeriesState, HistoryError> {
        self.replay.at_look_back(s, from, through)
    }

    fn matching(&self, pattern: &str, through: Position) -> Result<Vec<SeriesId>, HistoryError> {
        self.replay.matching(pattern, through)
    }

    fn facts_since(
        &self,
        s: SeriesId,
        from: Nanos,
        through: Position,
    ) -> Result<Vec<(Nanos, Position, FactItem, bool)>, HistoryError> {
        self.replay.facts_since(s, from, through)
    }

    fn readings(
        &self,
        s: SeriesId,
        from: Nanos,
        to: Nanos,
        through: Position,
    ) -> Result<Sourced, HistoryError> {
        let n = self.calls.get();
        self.calls.set(n + 1);
        if self.fail == Some(n) {
            return Err(HistoryError("readings".into()));
        }
        self.replay.readings(s, from, to, through)
    }

    fn params(&self, s: SeriesId, through: Position) -> Result<SeriesParams, HistoryError> {
        self.replay.params(s, through)
    }
}

const T0: Nanos = 1_000 * DAY + 17 * SECOND;

fn put(log: &mut Log, commit: Nanos, t: Nanos, v: f64) {
    log.fact(S, commit, t, Value::Num(v), Quality::Good);
}

fn above(width: Nanos, aggregate: Aggregate, hold: Nanos) -> Gate {
    Gate {
        selector: Selector::Series(S),
        input: Input::Window(Window {
            width,
            aggregate,
            min_coverage: 0,
            cadence: MINUTE,
        }),
        kind: Kind::Levels(vec![Level::at(5.0).clear(4.0).hold(hold, hold)]),
        stale_after: None,
    }
}

fn each_alone() -> Drive {
    Drive {
        cuts: vec![true],
        floors: vec![0],
        restores: vec![false],
    }
}

/// The transitions of `log` up to `until`, the same with the fold as it was; and whether `judge` gives them too.
fn judged(log: &Log, until: Nanos) -> (Vec<Transition>, bool) {
    let (got, core) = run(log, &each_alone(), until);
    let (want, was) = present::with(|| run(log, &each_alone(), until));
    assert_eq!(got, want);
    assert_eq!(core, was);
    let model = judge(&log.entries, until).unwrap();
    (got.clone(), got == model.transitions)
}

/// Reads of history a watch at `T0 + 6 h` makes, with a reading each `step` behind it, each `late` after its time.
fn reads_of_a_watch(width: Nanos, hold: Nanos, step: Nanos, late: Nanos) -> usize {
    let mut log = Log::default();
    let now = T0 + 6 * HOUR;
    let mut t = T0;
    while t < now {
        put(&mut log, t, t - late, 6.0);
        t += step;
    }
    let id = ConditionId(1);
    log.watch(now, id, above(width, Aggregate::Avg, hold));
    let h = Counting::new(&log.replay, None);
    let (_, item) = log.items.last().unwrap();
    let out = Core::new()
        .apply_batch(now, std::slice::from_ref(item), &h)
        .unwrap();
    assert_eq!(out.len(), 1);
    h.calls.get()
}

#[test]
fn a_seed_reads_history_a_bounded_number_of_times_whatever_its_facts() {
    for late in [0, 90 * SECOND, 25 * MINUTE] {
        let few = reads_of_a_watch(HOUR, HOUR, 10 * MINUTE, late);
        let many = reads_of_a_watch(HOUR, HOUR, 5 * SECOND, late);
        // The window's two ranges and the rest, then the hours the head and the late facts reach.
        assert!(few <= many && many <= 3 + 5, "{late}: {few} {many}");
    }
}

/// The reading before the window is the caller's; a fact inside the look-back that lies after it takes its place.
#[test]
fn a_late_fact_below_the_look_backs_span_changes_the_reading_before_it() {
    let now = T0 + 6 * HOUR;
    let log = |late: bool| {
        let mut log = Log::default();
        put(&mut log, T0, T0, 1.0);
        if late {
            put(&mut log, now - 15 * MINUTE, now - 3 * HOUR, 9.0);
        }
        log.watch(
            now,
            ConditionId(1),
            above(HOUR, Aggregate::Last, 10 * MINUTE),
        );
        log
    };
    let state = |late| {
        let (ts, model) = judged(&log(late), now);
        assert!(model);
        ts[0].to.clone()
    };
    use kvik_model::gate::GateState::Level;
    assert_eq!(
        (state(false), state(true)),
        (Some(Level(0)), Some(Level(1)))
    );
}

/// Its withdrawal inside the look-back falls back to the one before that, and that one's to the next.
#[test]
fn a_withdrawal_of_the_reading_before_a_window_falls_back_through_the_history() {
    let now = T0 + 6 * HOUR;
    let mut log = Log::default();
    put(&mut log, T0, T0, 9.0);
    put(&mut log, T0 + HOUR, T0 + HOUR, 1.0);
    put(&mut log, T0 + 2 * HOUR, T0 + 2 * HOUR, 1.0);
    for (k, t) in [T0 + 2 * HOUR, T0 + HOUR].into_iter().enumerate() {
        let commit = now - (40 - k as i64) * MINUTE;
        log.fact(S, commit, t, Value::Num(1.0), Quality::Bad);
    }
    log.watch(
        now,
        ConditionId(1),
        above(HOUR, Aggregate::Last, 25 * MINUTE),
    );
    let (ts, model) = judged(&log, now + HOUR);
    assert!(model);
    assert_eq!(ts[0].to, Some(kvik_model::gate::GateState::Level(1)));
}

#[test]
fn a_redefinition_inside_the_look_back_judges_as_the_present_code() {
    let now = T0 + 6 * HOUR;
    for stale in [None, Some(MINUTE), Some(HOUR)] {
        let mut log = Log::default();
        log.define_sp(T0, S, params_of(0, Some(10 * MINUTE)));
        for k in 0..72 {
            let t = T0 + k * 5 * MINUTE;
            if k == 65 {
                log.define_sp(t, S, params_of(0, stale));
            }
            put(&mut log, t, t, (k % 13) as f64);
        }
        log.watch(now, ConditionId(1), above(HOUR, Aggregate::Avg, HOUR));
        judged(&log, now + 3 * HOUR);
    }
}

/// States renamed inside the look-back: the readings are formed as of each position, as before.
#[test]
fn a_series_whose_states_are_renamed_inside_the_look_back_judges_as_the_present_code() {
    let now = T0 + 6 * HOUR;
    let mut log = Log::default();
    log.define_sp(T0, S, params_of(2, None));
    for k in 0..72 {
        let t = T0 + k * 5 * MINUTE;
        if k == 65 {
            let mut sp = params_of(2, None);
            sp.states.swap(0, 1);
            log.define_sp(t, S, sp);
        }
        let v = Value::Str(NAMES[k as usize % 2].into());
        log.fact(S, t, t, v, Quality::Good);
    }
    let gate = Gate {
        kind: Kind::Set {
            members: vec![Value::Str("s0".into())],
            hold_on: 2 * MINUTE,
            hold_off: 2 * HOUR,
        },
        ..above(HOUR, Aggregate::Last, 0)
    };
    log.watch(now, ConditionId(1), gate);
    judged(&log, now + 3 * HOUR);
}

/// Q-1881, at whichever read it fails: the start itself reads nothing more.
#[test]
fn a_failed_read_in_the_look_back_adds_nothing_of_the_gate() {
    let mut log = Log::default();
    let now = T0 + 6 * HOUR;
    for k in 0..360 {
        put(
            &mut log,
            T0 + k * MINUTE,
            T0 + k * MINUTE,
            f64::from(k as u8 % 9),
        );
    }
    log.watch(now, ConditionId(1), above(HOUR, Aggregate::Avg, HOUR));
    let (_, item) = log.items.last().unwrap();
    let mut n = 0;
    loop {
        let mut core = Core::new();
        let h = Counting::new(&log.replay, Some(n));
        if core
            .apply_batch(now, std::slice::from_ref(item), &h)
            .is_ok()
        {
            break;
        }
        assert!(core.states().is_empty() && !core.reads(S) && core.defs.is_empty());
        assert!(core.windows.keys().is_empty() && core.next_due().is_none());
        n += 1;
    }
    assert!(n >= 5, "{n}");
    let h = Failing {
        replay: &log.replay,
        fail: "params",
    };
    let mut core = Core::new();
    core.apply_batch(now, std::slice::from_ref(item), &h)
        .unwrap_err();
    assert!(core.defs.is_empty());
}

/// States renamed inside the look-back of a window wide enough to read history again after it: each reading takes the
/// state it names as of the position read at.
#[test]
fn a_window_read_again_after_its_states_are_renamed_judges_as_the_present_code() {
    let now = T0 + 9 * HOUR;
    for limit in [1_200.0, 2_400.0, 3_600.0, 5_400.0, 7_200.0, 9_000.0] {
        let mut log = Log::default();
        log.define_sp(T0, S, params_of(2, None));
        for k in 0..108 {
            let t = T0 + k * 5 * MINUTE;
            if k == 90 {
                let mut sp = params_of(2, None);
                sp.states.swap(0, 1);
                log.define_sp(t, S, sp);
            }
            let v = Value::Str(NAMES[usize::from(k % 5 == 0)].into());
            log.fact(S, t, t, v, Quality::Good);
        }
        let of = Aggregate::TimeInState(StateKey::Name("s0".into()));
        let gate = Gate {
            kind: Kind::Levels(vec![Level::at(limit).clear(limit).hold(HOUR, 30 * MINUTE)]),
            ..above(3 * HOUR, of, 0)
        };
        log.watch(now, ConditionId(1), gate);
        judged(&log, now + 4 * HOUR);
    }
}

#[test]
fn an_adopted_fold_is_the_fold_a_fresh_seed_builds() {
    let mut log = Log::default();
    let now = T0 + 9 * HOUR;
    for k in 0..540 {
        let (t, late) = (T0 + k * MINUTE, (k * 7 % 5) * 40 * SECOND);
        put(&mut log, t, t - late, (k % 9) as f64);
    }
    let gate = above(3 * HOUR, Aggregate::Avg, HOUR);
    let Input::Window(w) = gate.input.clone() else {
        unreachable!()
    };
    log.watch(now, ConditionId(1), gate.clone());
    let (_, item) = log.items.last().unwrap();
    let h = Counting::new(&log.replay, None);
    let mut core = Core::new();
    core.apply_batch(now, std::slice::from_ref(item), &h)
        .unwrap();
    let calls = h.calls.get();
    for k in 0..240 {
        let at = now + k * 47 * SECOND;
        let got = core.windows.value(S, &w, at, item.position, &h).unwrap();
        let mut fresh = super::Windows::default();
        let want = fresh.value(S, &w, at, item.position, &log.replay).unwrap();
        assert_eq!(got, want, "{k}");
        if k == 0 {
            assert_eq!(h.calls.get(), calls, "seeded once");
        }
    }
    // Shed, the pair stays shed at the next gate's start on it.
    core.shed_window((S, w.width));
    let next = super::Item {
        position: log.next(),
        body: Body::Watch {
            id: ConditionId(2),
            gate,
        },
    };
    core.apply_batch(now, &[next], &log.replay).unwrap();
    assert!(core.windows.keys().is_empty());
}

/// The property's histories reach what it is about: holds complete inside a look-back, and gates that move after.
#[test]
fn the_drawn_histories_start_gates_across_their_boundaries_and_move_them_after() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;
    let mut r = TestRunner::deterministic();
    let (mut crossed, mut moved, mut redefined) = (0, 0, 0);
    for n in 0..64 {
        let shape = arb_shape().new_tree(&mut r).unwrap().current();
        let before = arb_steps(0..60).new_tree(&mut r).unwrap().current();
        let after = arb_steps(0..24).new_tree(&mut r).unwrap().current();
        let c = case(&shape, n % 4, false, &before, &after);
        let (ts, _) = run(&c.log, &each_alone(), c.until);
        let held = shape.look_back() > 0;
        let on = |t: &Transition| {
            use kvik_model::gate::GateState::{Level, Match};
            matches!(t.to, Some(Level(1) | Match(true)))
        };
        crossed += usize::from(held && ts.iter().any(|t| t.from.is_none() && on(t)));
        moved += usize::from(ts.iter().filter(|t| t.from.is_some()).count() > 1);
        redefined += usize::from(c.redefined);
    }
    assert!(crossed >= 8 && moved >= 24, "{crossed} {moved}");
    assert!((8..=56).contains(&redefined), "{redefined}");
}

/// Readings half an hour apart, and a staleness limit raised from ten minutes to an hour just before the watch: the
/// model judges the look-back under the new limit, this core under the one at its start (Q-13799).
#[test]
fn a_limit_raised_inside_the_look_back_starts_a_gate_below_the_models_state() {
    use kvik_model::gate::GateState::Level;
    let now = T0 + 6 * HOUR;
    let mut log = Log::default();
    log.define_sp(T0, S, params_of(0, Some(10 * MINUTE)));
    for k in 0..12 {
        let t = T0 + k * 30 * MINUTE;
        put(&mut log, t, t, 10.0);
    }
    log.define_sp(now - 10 * MINUTE, S, params_of(0, Some(HOUR)));
    let mut gate = above(HOUR, Aggregate::Avg, HOUR);
    if let Input::Window(w) = &mut gate.input {
        w.min_coverage = 800;
    }
    log.watch(now, ConditionId(1), gate);
    let until = now + MINUTE;
    let (got, _) = judged(&log, until);
    let model = judge(&log.entries, until).expect("valid log").transitions;
    let starts = |t: &[Transition]| t.iter().map(|t| t.to.clone()).collect::<Vec<_>>();
    assert_eq!(starts(&got), [Some(Level(0))]);
    assert_eq!(starts(&model), [Some(Level(1))]);
}
