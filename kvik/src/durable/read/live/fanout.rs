//! Selective fan-out (Q-1118) against the path it replaced and the model backend: random sessions with random
//! selections, each polled only when its bell rang, a `Latest` fell due or its last call gave a batch, receive exactly
//! what a session rung by every round receives polled every time, and at the end what the model's session holds; a
//! session not owed a look has no batch to give, unless something that wakes the fan-out thread happened after its
//! last pass (Q-4190). A round may end inside a session's turn, between its view and its advance, and the writer may
//! publish between the thread's pass and a session's turn.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

use super::tests::{Held, TICK, World, apply};
use crate::config::{Backend, ReaderConfig, StoreConfig};
use crate::durable::read::fanout;
use crate::durable::reader::DurableReader;
use crate::durable::tests::block_on;
use crate::env::Env;
use crate::read::{Answer, LiveEvent, LiveId, LiveOptions, Query, Selection};
use crate::time::Timestamp;
use crate::types::{Fact, Position, Reading, SeriesId, Value};
use crate::{LiveSession, Select, Store};

const S: i64 = 1_000_000_000;
const NAMES: [&str; 6] = [
    "h/a/power",
    "h/b/power",
    "h/a/energy",
    "x/c/power",
    "x/d/temp",
    "h/e/temp",
];

#[derive(Clone, Debug)]
enum Step {
    /// Readings: (series drawn, seconds from now, value).
    Emit(Vec<(u8, i64, u8)>),
    /// The next series of `NAMES` defined, if any is left.
    Define,
    Advance(u64),
    /// Another read opened in subscriber `k`: (subscriber, kind, selection).
    Open(u8, u8, u8),
    Poll,
    /// A poll in which subscriber `k`'s fan-out session's turn has readings emitted and a round ended between its
    /// view and its advance.
    Race(u8, Vec<(u8, i64, u8)>),
    /// Readings the writer publishes after the fan-out thread's pass, then a poll before its next pass.
    Unpassed(Vec<(u8, i64, u8)>),
}

/// A subscriber: (reads: 0 `Latest`, 1 `Tail`, 2 both; selection; a `Tail` with small limits).
type Spec = (u8, u8, bool);

fn histories() -> impl Strategy<Value = (Vec<Spec>, Vec<Step>)> {
    let spec = (0u8..3, any::<u8>(), prop::bool::weighted(0.3));
    let reading = (
        any::<u8>(),
        prop_oneof![Just(0i64), -30i64..30],
        any::<u8>(),
    );
    let step = prop_oneof![
        8 => prop::collection::vec(reading.clone(), 1..6).prop_map(Step::Emit),
        1 => Just(Step::Define),
        // A spell past the cut's age closes every subscribed session as idle.
        2 => prop_oneof![3 => Just(0u64), 3 => 1u64..20, 3 => Just(400), 1 => Just(1900)]
            .prop_map(Step::Advance),
        1 => (any::<u8>(), 0u8..2, any::<u8>()).prop_map(|(k, q, s)| Step::Open(k, q, s)),
        6 => Just(Step::Poll),
        2 => (any::<u8>(), prop::collection::vec(reading.clone(), 1..4))
            .prop_map(|(k, rs)| Step::Race(k, rs)),
        1 => prop::collection::vec(reading.clone(), 1..3).prop_map(Step::Unpassed),
    ];
    (
        prop::collection::vec(spec, 1..7),
        prop::collection::vec(step, 1..30),
    )
}

fn selection(k: u8) -> Selection {
    match k % 7 {
        0 => Selection::all(),
        1 => Select::Names("h/*/*".into()).into(),
        2 => Select::Names("*/*/power".into()).into(),
        3 => Select::Ids(vec![SeriesId(2)]).into(),
        4 => Select::Ids(vec![SeriesId(1), SeriesId(4), SeriesId(6)]).into(),
        5 => Select::Names("x/*/*".into()).into(),
        _ => Select::None.into(),
    }
}

fn query(kind: u8, sel: u8) -> Query {
    if kind == 0 {
        Query::Latest(selection(sel))
    } else {
        Query::Tail {
            sel: selection(sel),
        }
    }
}

fn small() -> LiveOptions {
    LiveOptions::default().max_rows(2).max_backlog(6, 1 << 20)
}

/// Batches a session gave unrung because the thread's wake sources moved, in polls that did and did not pass first.
static RELAXED_PASSED: AtomicU64 = AtomicU64::new(0);
static RELAXED_UNPASSED: AtomicU64 = AtomicU64::new(0);

/// The wake sources at the thread's last pass and now.
type Wakes = ((u64, u64), (u64, u64));

fn next_id() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::SeqCst)
}

/// One subscriber's three sessions and what each consumer holds.
struct Sub {
    fan: LiveSession,
    every: LiveSession,
    model: LiveSession,
    small: bool,
    held: [BTreeMap<LiveId, Held>; 3],
    /// The cut each `Tail` opened at in the fan-out and every-round sessions.
    opened: [BTreeMap<LiveId, Position>; 2],
    /// The fan-out session's bell before its last call, and whether that call gave a batch or a read was opened since.
    seen: Option<u64>,
    owed: bool,
    /// The reads open in all three sessions; whether any was open at the last poll, so that the durable sessions hold
    /// the subscription a spell unpolled past the cut's age closes.
    ids: Vec<LiveId>,
    subscribed: bool,
}

impl Sub {
    fn open(&mut self, kind: u8, sel: u8) {
        let o = if kind == 1 && self.small {
            small()
        } else {
            LiveOptions::default()
        };
        let a = self.fan.open(query(kind, sel), o).unwrap();
        let b = self.every.open(query(kind, sel), o).unwrap();
        let c = self.model.open(query(kind, sel), o).unwrap();
        assert!(a == b && b == c);
        self.ids.push(a);
        self.owed = true;
    }

    /// One call of each session's `next`, the fan-out session's last with `fan_last`. Returns whether any gave a
    /// batch.
    fn poll(
        &mut self,
        fan_last: bool,
        pass: bool,
        woken: &dyn Fn() -> Wakes,
    ) -> Result<bool, TestCaseError> {
        let others = fan_last.then(|| {
            (
                self.every.next(std::time::Duration::ZERO).unwrap(),
                self.model.next(std::time::Duration::ZERO).unwrap(),
            )
        });
        let owed = {
            let s = self.fan.durable_mut();
            let rung = s.as_ref().and_then(|s| s.rung());
            self.owed || rung.is_none() || rung != self.seen || s.is_some_and(|s| s.due_now())
        };
        self.seen = self.fan.durable_mut().and_then(|s| s.rung());
        let mut any = false;
        let fan = self.fan.next(std::time::Duration::ZERO).unwrap();
        // A wake the fan-out thread answers that lands after the rig's pass (a writer turn, a staleness refresh): its
        // ring is still to come, and the session's own turn may serve it first (Q-1118, Q-4190).
        let (passed, now) = woken();
        let late = passed != now;
        if fan.is_some() && !owed && late {
            let n = if pass {
                &RELAXED_PASSED
            } else {
                &RELAXED_UNPASSED
            };
            n.fetch_add(1, Ordering::Relaxed);
        }
        let owed = owed || late;
        prop_assert!(
            fan.is_none() || owed,
            "a session whose bell did not ring had a batch: {:?} passed={:?} wakes={:?} pass={} relaxed in passing polls={}",
            fan,
            passed,
            now,
            pass,
            RELAXED_PASSED.load(Ordering::Relaxed)
        );
        self.owed = fan.is_some();
        let (every, model) = match others {
            Some(o) => o,
            None => (
                self.every.next(std::time::Duration::ZERO).unwrap(),
                self.model.next(std::time::Duration::ZERO).unwrap(),
            ),
        };
        for (k, b) in [fan, every, model].into_iter().enumerate() {
            if let Some(b) = b {
                apply(&mut self.held[k], &b);
                if let Some(o) = self.opened.get_mut(k) {
                    for (id, e) in &b.events {
                        if matches!(e, LiveEvent::Opened(Answer::Tail)) {
                            o.entry(*id).or_insert(b.durable);
                        }
                    }
                }
                any = true;
            }
        }
        Ok(any)
    }
}

struct Rig {
    w: World,
    store: Store,
    model: Store,
    reader: std::sync::Arc<DurableReader>,
    ids: Vec<SeriesId>,
    subs: Vec<Sub>,
    /// The reader's monotonic time at the last poll.
    polled: Option<std::time::Duration>,
    /// What wakes the fan-out thread, as its last pass found it.
    passed: (u64, u64),
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.subs.clear();
        let _ = block_on(self.store.shutdown());
    }
}

impl Rig {
    fn new(specs: &[Spec]) -> Self {
        let w = World::new(&format!("fanout-{}", next_id()));
        let store = w.open();
        let mdir = PathBuf::from(format!("live-model/fanout-{}", next_id()));
        let model = block_on(Store::open(
            StoreConfig::new(&mdir, "Etc/UTC")
                .create_if_missing(true)
                .backend(Backend::Model)
                .env(Env::test(w.clock.clone())),
        ))
        .unwrap();
        let own = store.reader();
        let reader = own.durable().unwrap().unwrap();
        reader.fanout.store(true, Ordering::SeqCst);
        let mut rig = Rig {
            reader,
            ids: Vec::new(),
            subs: Vec::new(),
            polled: None,
            passed: (0, 0),
            w,
            store,
            model,
        };
        for _ in 0..3 {
            rig.define();
        }
        for &(kind, sel, small) in specs {
            let mut every = own.session();
            every.every_round();
            let mut s = Sub {
                fan: own.session(),
                every,
                model: rig.model.reader().session(),
                small,
                held: Default::default(),
                opened: Default::default(),
                seen: None,
                owed: true,
                ids: Vec::new(),
                subscribed: false,
            };
            if kind != 1 {
                s.open(0, sel);
            }
            if kind != 0 {
                s.open(1, sel.wrapping_add(kind));
            }
            rig.subs.push(s);
        }
        rig
    }

    fn define(&mut self) {
        let Some(n) = NAMES.get(self.ids.len()) else {
            return;
        };
        let spec = super::tests::gauge(n);
        let d = block_on(self.store.define_series(spec.clone())).unwrap();
        assert_eq!(block_on(self.model.define_series(spec)).unwrap(), d);
        self.ids.push(d);
    }

    fn readings(&self, rs: &[(u8, i64, u8)]) -> Vec<Reading> {
        let now = self.w.clock.wall().0;
        rs.iter()
            .map(|&(i, secs, v)| {
                let id = self.ids[usize::from(i) % self.ids.len()];
                Reading::new(id, Timestamp(now + secs * S), Value::F64(f64::from(v % 9)))
            })
            .collect()
    }

    fn step(&mut self, s: &Step) -> Result<(), TestCaseError> {
        match s {
            Step::Emit(rs) => {
                let readings = self.readings(rs);
                let d = block_on(self.store.emit(&readings));
                let m = block_on(self.model.emit(&readings));
                prop_assert_eq!(d.is_ok(), m.is_ok(), "{:?} {:?}", d, m);
            }
            Step::Race(k, rs) => {
                let readings = self.readings(rs);
                let (store, model, reader) =
                    (self.store.clone(), self.model.clone(), self.reader.clone());
                let n = self.subs.len();
                let fan = self.subs[usize::from(*k) % n].fan.durable_mut();
                fan.expect("a durable session").before_advance.0 = Some(Box::new(move || {
                    let d = block_on(store.emit(&readings));
                    let m = block_on(model.emit(&readings));
                    assert_eq!(d.is_ok(), m.is_ok(), "{d:?} {m:?}");
                    fanout::pass(&reader);
                }));
                self.poll_at(Some(usize::from(*k) % n), true)?;
                // A turn that computed no batch leaves the hook unfired; nothing was emitted then.
                if let Some(fan) = self.subs[usize::from(*k) % n].fan.durable_mut() {
                    fan.before_advance.0 = None;
                }
            }
            Step::Unpassed(rs) => {
                let readings = self.readings(rs);
                let d = block_on(self.store.emit(&readings));
                let m = block_on(self.model.emit(&readings));
                prop_assert_eq!(d.is_ok(), m.is_ok(), "{:?} {:?}", d, m);
                self.poll_at(None, false)?;
            }
            Step::Define => self.define(),
            Step::Advance(secs) => self.w.clock.advance(std::time::Duration::from_secs(*secs)),
            Step::Open(k, kind, sel) => {
                let n = self.subs.len();
                self.subs[usize::from(*k) % n].open(*kind, *sel);
            }
            Step::Poll => {
                self.poll()?;
            }
        }
        Ok(())
    }

    /// A tick of the clock, the fan-out thread's pass, then one call of every session; the fan-out session holds what
    /// the session rung by every round holds.
    fn poll(&mut self) -> Result<bool, TestCaseError> {
        self.poll_at(None, true)
    }

    /// A session whose `next` was not called for `cut_max_age` is closed (`docs/api.md`, live reads); the model has no
    /// such rule, so its reads are cancelled before the call the durable sessions answer with `Closed(Idle)`.
    /// Subscriber `racing`'s fan-out session is called after its other two; the thread's pass is skipped unless `pass`.
    fn poll_at(&mut self, racing: Option<usize>, pass: bool) -> Result<bool, TestCaseError> {
        self.w.clock.advance(TICK);
        let now = self.reader.monotonic();
        let idle = self
            .polled
            .is_some_and(|t| now - t > ReaderConfig::new("").cut_max_age);
        self.polled = Some(now);
        // The thread passes at least once in `QUIET`, so a spell past the cut's age always holds a pass.
        let pass = pass || idle;
        // Sampled before the pass: a turn between sample and pass is over-allowed, never under (Q-4190).
        if pass {
            self.passed = wakes(&self.reader);
            fanout::pass(&self.reader);
        }
        let (reader, passed) = (self.reader.clone(), self.passed);
        let woken = move || (passed, wakes(&reader));
        let mut any = false;
        for (k, s) in self.subs.iter_mut().enumerate() {
            let shut = if idle && s.subscribed {
                std::mem::take(&mut s.ids)
            } else {
                Vec::new()
            };
            for id in &shut {
                s.model.cancel(*id);
                s.held[2].entry(*id).or_default().closed = true;
            }
            // The close falls due by time, as a `Latest` does: no bell rings for it.
            s.owed |= !shut.is_empty();
            any |= s.poll(racing == Some(k), pass, &woken)?;
            for id in &shut {
                prop_assert!(
                    s.held[..2]
                        .iter()
                        .all(|h| h.get(id).is_some_and(|h| h.closed)),
                    "read {id:?} unpolled past the cut's age not closed"
                );
            }
            for id in &s.ids {
                prop_assert!(
                    !s.held.iter().any(|h| h.get(id).is_some_and(|h| h.closed)),
                    "read {id:?} closed early"
                );
            }
            s.subscribed = !s.ids.is_empty();
            if s.small {
                let same_cut = !stopped(&mut s.fan) && !stopped(&mut s.every);
                passed_over(&s.held[0], &s.held[1], &s.opened[1], same_cut)?;
            } else {
                prop_assert_eq!(&s.held[0], &s.held[1]);
            }
        }
        Ok(any)
    }

    /// Polled until no session has anything more: the fan-out session then holds what the model's holds.
    fn settle(&mut self) -> Result<(), TestCaseError> {
        for _ in 0..64 {
            if !self.poll()? {
                break;
            }
        }
        for s in &mut self.subs {
            if s.small {
                // A session closed as idle keeps the stop its last batch left, with nothing open to take the rest.
                prop_assert!(s.ids.is_empty() || !stopped(&mut s.fan) && !stopped(&mut s.every));
                passed_over(&s.held[0], &s.held[1], &s.opened[1], true)?;
            } else {
                prop_assert_eq!(plain(&s.held[0]), plain(&s.held[2]));
            }
        }
        Ok(())
    }
}

/// Whether the session's last batch stopped at a row limit inside its rounds (Q-1014): its `Latest`s then stand at that
/// cut.
fn stopped(s: &mut LiveSession) -> bool {
    s.durable_mut().is_some_and(|d| d.rest)
}

/// The writer's published turns and the staleness refreshes: what wakes the fan-out thread (Q-1118).
fn wakes(r: &DurableReader) -> (u64, u64) {
    let turns = r
        .writer()
        .map_or(0, |w| w.wait_progress(u64::MAX, std::time::Duration::ZERO));
    (turns, r.clocks().refreshes())
}

/// A small backlog counted every row before Q-1118, so the old path also lagged over rounds holding nothing the
/// session selects: the fan-out session holds facts the old one lacks only inside a range the old one was told it
/// lagged over. A session that does not lag may stop at a row limit where the old one lagged past, and lag later over
/// facts the old one then delivers, so once neither has stopped short of the view the fan-out session holds every fact
/// the old one does or was told it lagged over it, and its `Latest`s are the same. A `Tail` opens at its batch's cut,
/// so one the old session opened in a batch that lagged past the fan-out session's stop was never owed the facts at or
/// below that cut which the fan-out session delivers (Q-9050).
fn passed_over(
    fan: &BTreeMap<LiveId, Held>,
    old: &BTreeMap<LiveId, Held>,
    old_opened: &BTreeMap<LiveId, Position>,
    same_cut: bool,
) -> Result<(), TestCaseError> {
    prop_assert_eq!(
        fan.keys().collect::<Vec<_>>(),
        old.keys().collect::<Vec<_>>()
    );
    for (id, f) in fan {
        let o = &old[id];
        let within = |h: &Held, x: &Fact| {
            h.lagged
                .iter()
                .any(|(a, b)| *a <= x.position && x.position <= *b)
        };
        if same_cut {
            prop_assert_eq!(&f.latest, &o.latest);
            for x in o.tail.iter().filter(|x| !f.tail.contains(x)) {
                prop_assert!(within(f, x), "{:?} {:?}", f, o);
            }
        }
        let before_open = |x: &Fact| old_opened.get(id).is_some_and(|c| x.position <= *c);
        for x in f.tail.iter().filter(|x| !o.tail.contains(x)) {
            prop_assert!(within(o, x) || before_open(x), "{:?} {:?}", f, o);
        }
        prop_assert!(f.lagged.len() <= o.lagged.len(), "{:?} {:?}", f, o);
    }
    Ok(())
}

/// What both backends agree on: facts without positions, staleness set aside (Q-16).
fn plain(held: &BTreeMap<LiveId, Held>) -> Vec<(LiveId, String)> {
    held.iter()
        .map(|(id, h)| {
            let latest = h.latest.as_ref().map(|v| {
                v.iter()
                    .map(|(k, l)| match l {
                        crate::read::Live::Value(v) => (*k, Some((v.fact.t, v.fact.value.clone()))),
                        _ => (*k, None),
                    })
                    .collect::<Vec<_>>()
            });
            let tail: Vec<_> = h
                .tail
                .iter()
                .map(|f| (f.series, f.t, f.value.clone()))
                .collect();
            (*id, format!("{latest:?} {tail:?}"))
        })
        .collect()
}

fn run((specs, steps): (Vec<Spec>, Vec<Step>)) -> Result<(), TestCaseError> {
    let mut rig = Rig::new(&specs);
    rig.poll()?;
    for s in &steps {
        rig.step(s)?;
    }
    rig.settle()
}

#[test]
fn sessions_polled_when_rung_or_after_a_wake_the_pass_missed_receive_what_every_round_sessions_and_the_model_do()
 {
    let cases = (ProptestConfig::default().cases / 4).max(16);
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    let r = runner.run(&histories(), run);
    eprintln!(
        "relaxed in passing polls: {}, in unpassed polls: {}",
        RELAXED_PASSED.load(Ordering::Relaxed),
        RELAXED_UNPASSED.load(Ordering::Relaxed)
    );
    r.unwrap();
}

#[test]
fn a_polled_session_after_an_unpassed_round_holds_the_fact_the_every_round_session_holds_past_its_lag()
 {
    let r = run((
        vec![
            (0, 0, false),
            (1, 206, true),
            (0, 0, false),
            (0, 0, false),
            (0, 0, false),
        ],
        vec![
            Step::Emit(vec![(0, 0, 0)]),
            Step::Race(2, vec![(13, 0, 0)]),
            Step::Open(211, 1, 0),
            Step::Emit(vec![(0, 0, 115), (0, 0, 8), (0, -1, 0), (0, -1, 1)]),
            Step::Unpassed(vec![(31, 0, 0), (0, 0, 0)]),
            Step::Emit(vec![(0, 0, 0)]),
        ],
    ));
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn a_small_tail_selecting_nothing_passes_over_other_series_rows_where_the_old_path_lagged() {
    let r = run((
        vec![(1, 158, true), (0, 0, false)],
        vec![
            Step::Emit(vec![(0, 0, 0), (0, 0, 1), (0, 0, 2), (0, 0, 3)]),
            Step::Emit(vec![(0, -1, 0), (0, 0, 13), (0, 1, 0)]),
        ],
    ));
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn a_round_ending_inside_the_turn_that_opens_a_tail_is_delivered_to_it() {
    let r = run((
        vec![(1, 3, false)],
        vec![
            Step::Emit(vec![(1, 0, 1)]),
            Step::Poll,
            Step::Poll,
            Step::Open(0, 1, 3),
            Step::Race(0, vec![(1, 0, 5)]),
        ],
    ));
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn a_small_session_raced_after_a_late_open_holds_the_old_paths_latest() {
    let r = run((
        vec![
            (0, 0, false),
            (0, 81, true),
            (2, 14, false),
            (0, 0, false),
            (0, 0, false),
            (0, 0, false),
        ],
        vec![
            Step::Emit(vec![(0, 0, 0)]),
            Step::Advance(0),
            Step::Open(253, 1, 46),
            Step::Race(2, vec![(1, 0, 0)]),
            Step::Emit(vec![(0, 0, 16), (0, 0, 14), (20, 0, 0)]),
            Step::Emit(vec![(141, 0, 8), (0, 0, 0), (0, 0, 28)]),
        ],
    ));
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn a_latest_opened_while_a_small_tail_stops_at_its_row_limit_holds_the_old_paths_latest_once_caught_up()
 {
    let r = run((
        vec![(1, 8, true), (0, 0, false)],
        vec![
            Step::Emit(vec![(0, 0, 0)]),
            Step::Race(7, vec![(80, 0, 11), (29, 0, 3)]),
            Step::Emit(vec![(0, 0, 0), (0, 0, 1), (0, 0, 2), (31, 0, 0), (0, 1, 0)]),
            Step::Open(14, 0, 35),
            Step::Define,
        ],
    ));
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn a_small_tail_that_stops_where_the_old_path_lagged_may_lag_later_over_a_fact_the_old_path_delivers()
 {
    let r = run((
        vec![(2, 20, true), (0, 0, false), (0, 0, false), (0, 0, false)],
        vec![
            Step::Define,
            Step::Emit(vec![(0, 0, 0)]),
            Step::Race(1, vec![(179, 0, 0)]),
            Step::Emit(vec![(0, 0, 0), (0, 0, 1), (0, 0, 38)]),
            Step::Emit(vec![(0, 0, 3), (0, 0, 4), (0, 0, 59)]),
            Step::Poll,
            Step::Emit(vec![(97, 0, 253)]),
            Step::Poll,
        ],
    ));
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn a_race_between_two_rounds_of_one_series_delivers_the_later_value() {
    let r = run((
        vec![(2, 149, true), (0, 0, false)],
        vec![
            Step::Emit(vec![(42, 0, 249)]),
            Step::Race(29, vec![(95, 0, 0)]),
            Step::Emit(vec![(129, 0, 0)]),
            Step::Emit(vec![(0, 1, 0), (0, 0, 1), (0, 1, 1), (0, 0, 38), (0, 0, 3)]),
            Step::Advance(0),
        ],
    ));
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn a_small_tail_raced_after_two_late_defines_holds_what_the_old_path_and_the_model_hold() {
    let r = run((
        vec![(1, 22, true), (0, 0, false), (0, 0, false), (0, 0, false)],
        vec![
            Step::Define,
            Step::Define,
            Step::Race(9, vec![(127, 0, 0)]),
            Step::Emit(vec![(0, 0, 1), (0, -1, 0), (0, 0, 2)]),
            Step::Emit(vec![(0, 0, 48), (1, 0, 0), (0, 0, 130)]),
            Step::Race(0, vec![(35, 0, 149)]),
        ],
    ));
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn a_latest_opened_before_a_long_quiet_spell_holds_the_value_emitted_after_it() {
    let r = run((
        vec![(0, 0, false)],
        vec![
            Step::Advance(400),
            Step::Advance(400),
            Step::Advance(400),
            Step::Advance(400),
            Step::Advance(400),
            Step::Emit(vec![(0, 0, 0)]),
        ],
    ));
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn a_session_polled_after_a_writer_turn_the_fan_out_thread_has_not_passed_may_have_its_batch_unrung()
 {
    let r = run((
        vec![(0, 0, false), (1, 0, false)],
        vec![
            Step::Unpassed(vec![(0, 0, 1)]),
            Step::Poll,
            Step::Unpassed(vec![(1, 0, 2), (2, 0, 3)]),
        ],
    ));
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn a_writer_turn_after_a_spell_past_the_cut_age_still_has_the_idle_close_delivered_by_the_thread_pass()
 {
    let r = run((
        vec![(0, 0, false)],
        vec![Step::Advance(1900), Step::Unpassed(vec![(0, 0, 0)])],
    ));
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn a_session_left_unpolled_over_a_writer_turn_is_rung_by_the_next_thread_pass() {
    let mut rig = Rig::new(&[(0, 0, false)]);
    rig.step(&Step::Open(0, 1, 0)).unwrap();
    rig.poll().unwrap();
    let rung = |rig: &mut Rig| rig.subs[0].fan.durable_mut().and_then(|s| s.rung());
    let before = rung(&mut rig);
    let readings = rig.readings(&[(0, 0, 1)]);
    block_on(rig.store.emit(&readings)).unwrap();
    fanout::pass(&rig.reader);
    assert_ne!(
        rung(&mut rig),
        before,
        "the pass after a writer turn did not ring"
    );
}
