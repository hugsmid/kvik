//! Live `Facts` and `At` against the static reads at each batch's cut and against the model backend's session, which
//! computes each batch again from its head (I6), over interleavings of in-order, late and repeated facts, entries,
//! restarts and reader-process polls.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

use super::rows_cases::{at_is_static, facts_are_static, facts_q};
use super::tests::{Held, S, T0, TICK, World, apply, gauge};
use crate::config::{Backend, StoreConfig};
use crate::durable::tests::block_on;
use crate::env::Env;
use crate::read::{LiveId, LiveOptions, Query, Selection, View};
use crate::time::{TimeRange, Timestamp};
use crate::types::{Quality, Reading, SeriesId, Value};
use crate::{LiveSession, Reader, Select, Store};

#[derive(Clone, Debug)]
enum Step {
    /// Readings (series drawn, seconds from now, value code, quality code).
    Emit(Vec<(u8, i64, u8, u8)>),
    /// A reading again at the time of the k-th fact emitted, with a new value.
    Again(u8, u8),
    Define(u8),
    Alias(u8),
    Retire(u8),
    Advance(u64),
    Restart,
    Poll,
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let reading = (
        any::<u8>(),
        prop_oneof![3 => prop::sample::select(vec![-90i64, -30, -1, 0, 20]), 1 => -400i64..60],
        any::<u8>(),
        any::<u8>(),
    );
    let step = prop_oneof![
        8 => prop::collection::vec(reading, 1..5).prop_map(Step::Emit),
        3 => (any::<u8>(), any::<u8>()).prop_map(|(k, v)| Step::Again(k, v)),
        2 => any::<u8>().prop_map(Step::Define),
        1 => any::<u8>().prop_map(Step::Alias),
        2 => any::<u8>().prop_map(Step::Retire),
        2 => prop_oneof![Just(0u64), 1u64..40].prop_map(Step::Advance),
        1 => Just(Step::Restart),
        4 => Just(Step::Poll),
    ];
    prop::collection::vec(step, 1..20)
}

/// The live reads every session opens: `Facts` in both views with small row limits, over a selection that entries
/// change and over a range ending near the start, and `At`s before the start and ahead of every fact.
fn queries(ids: &[SeriesId]) -> Vec<(Query, LiveOptions)> {
    let few = LiveOptions::default().max_rows(2);
    vec![
        (facts_q(Selection::all(), View::Current), few),
        (
            facts_q(
                Selection::new([Select::Names("h/*/*".into()), Select::Names("x/*/*".into())]),
                View::History,
            ),
            LiveOptions::default().max_rows(3),
        ),
        (
            Query::Facts {
                sel: Select::Ids(vec![ids[0], ids[1]]).into(),
                range: TimeRange::new(Timestamp(T0 - 120 * S), Timestamp(T0 + 10 * S)),
                view: View::Current,
            },
            few,
        ),
        (
            Query::At {
                series: ids[0],
                t: Timestamp(T0 - 20 * S),
                view: View::Current,
            },
            few,
        ),
        (
            Query::At {
                series: ids[1],
                t: Timestamp(i64::MAX),
                view: View::History,
            },
            few,
        ),
    ]
}

/// Event kinds the sessions sent, counted so the property is known to reach each.
const KINDS: [&str; 4] = ["corrected", "joined", "left", "appended"];
static SEEN: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

struct Watched {
    session: LiveSession,
    reads: Vec<(LiveId, Query)>,
    held: BTreeMap<LiveId, Held>,
}

impl Watched {
    fn new(r: &Reader, ids: &[SeriesId]) -> Self {
        let mut session = r.session();
        let reads = queries(ids)
            .into_iter()
            .map(|(q, o)| (session.open(q.clone(), o).unwrap(), q))
            .collect();
        Watched {
            session,
            reads,
            held: BTreeMap::new(),
        }
    }

    /// Every batch until a call brings none, each checked against the static reads of `check` at its cut: `At`
    /// exactly, `Facts` up to its last row; and every `Facts` whole at the end.
    fn drain(&mut self, w: &World, check: Option<&Reader>) {
        let mut cut = None;
        for _ in 0..200 {
            w.clock.advance(TICK);
            let Some(b) = self.session.next(Duration::ZERO).unwrap() else {
                if let (Some(r), Some(c)) = (check, cut) {
                    self.check(r, c, true);
                }
                return;
            };
            apply(&mut self.held, &b);
            for k in super::tests::kinds(&b) {
                if let Some(i) = KINDS.iter().position(|x| *x == k) {
                    SEEN[i].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
            cut = Some(b.durable);
            if let Some(r) = check {
                self.check(r, b.durable, false);
            }
        }
        panic!("no end of batches");
    }

    fn check(&self, r: &Reader, cut: crate::Position, whole: bool) {
        for (id, q) in &self.reads {
            let Some(h) = self.held.get(id) else { continue };
            match q {
                Query::At { .. } => at_is_static(r, q, cut, h),
                _ => facts_are_static(r, q, cut, h, whole),
            }
        }
    }

    fn state(&self) -> Vec<Held> {
        self.reads
            .iter()
            .map(|(id, _)| {
                let h = &self.held[id];
                Held {
                    facts: h.facts.clone(),
                    at: h.at.clone(),
                    ..Held::default()
                }
            })
            .collect()
    }
}

struct Rig {
    w: World,
    store: Option<Store>,
    model: Store,
    ids: Vec<SeriesId>,
    names: usize,
    /// Each reading emitted, for `Again`.
    emitted: Vec<(SeriesId, Timestamp)>,
    far: (Reader, Watched),
    own: Option<Watched>,
    mine: Watched,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.own = None;
        if let Some(s) = self.store.take() {
            let _ = block_on(s.shutdown());
        }
    }
}

fn next() -> u64 {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

impl Rig {
    fn new() -> Self {
        let w = World::new(&format!("rows-model-{}", next()));
        let store = w.open();
        let model = block_on(Store::open(
            StoreConfig::new(PathBuf::from(format!("rows-model/{}", next())), "Etc/UTC")
                .create_if_missing(true)
                .backend(Backend::Model)
                .env(Env::test(w.clock.clone())),
        ))
        .unwrap();
        let mut ids = Vec::new();
        for k in 0..2 {
            let spec = gauge(&format!("h/d{k}/power"));
            let d = block_on(store.define_series(spec.clone())).unwrap();
            assert_eq!(block_on(model.define_series(spec)).unwrap(), d);
            ids.push(d);
        }
        let r = w.reader();
        let far = Watched::new(&r, &ids);
        let own = Some(Watched::new(&store.reader(), &ids));
        let mine = Watched::new(&model.reader(), &ids);
        Rig {
            w,
            store: Some(store),
            model,
            ids,
            names: 2,
            emitted: Vec::new(),
            far: (r, far),
            own,
            mine,
        }
    }

    fn store(&self) -> &Store {
        self.store.as_ref().expect("open")
    }

    fn emit(&mut self, readings: Vec<Reading>) -> Result<(), TestCaseError> {
        let d = block_on(self.store().emit(&readings));
        let m = block_on(self.model.emit(&readings));
        prop_assert_eq!(d.is_ok(), m.is_ok(), "{:?} {:?}", d, m);
        if d.is_ok() {
            self.emitted
                .extend(readings.iter().map(|r| (r.series, r.t)));
        }
        Ok(())
    }

    fn step(&mut self, s: &Step) -> Result<(), TestCaseError> {
        let pick = |ids: &[SeriesId], k: u8| ids[usize::from(k) % ids.len()];
        match s {
            Step::Emit(rs) => {
                let now = self.w.clock.wall().0;
                let readings = rs
                    .iter()
                    .map(|&(i, secs, v, q)| {
                        let quality =
                            [Quality::Good, Quality::Good, Quality::Suspect, Quality::Bad]
                                [usize::from(q % 4)];
                        Reading::new(
                            pick(&self.ids, i),
                            Timestamp(now + secs * S),
                            Value::F64(f64::from(v % 7)),
                        )
                        .with_quality(quality)
                    })
                    .collect();
                self.emit(readings)?;
            }
            Step::Again(k, v) => {
                if !self.emitted.is_empty() {
                    let (id, t) = self.emitted[usize::from(*k) % self.emitted.len()];
                    self.emit(vec![Reading::new(
                        id,
                        t,
                        Value::F64(f64::from(*v % 7) + 0.5),
                    )])?;
                }
            }
            Step::Define(k) => {
                let spec = gauge(&format!(
                    "{}/n{}/power",
                    ["h", "x", "y"][usize::from(k % 3)],
                    self.names
                ));
                self.names += 1;
                let d = block_on(self.store().define_series(spec.clone()));
                let m = block_on(self.model.define_series(spec));
                prop_assert_eq!(d.is_ok(), m.is_ok());
                if let (Ok(d), Ok(m)) = (d, m) {
                    prop_assert_eq!(d, m);
                    self.ids.push(d);
                }
            }
            Step::Alias(i) => {
                let id = pick(&self.ids, *i);
                let n = format!("x/a{}/power", self.names);
                self.names += 1;
                let d = block_on(self.store().alias(id, &n));
                let m = block_on(self.model.alias(id, &n));
                prop_assert_eq!(d.is_ok(), m.is_ok(), "{:?} {:?}", d, m);
            }
            Step::Retire(i) => {
                // The two the `At`s and the id selection read stay.
                if self.ids.len() > 2 {
                    let id = self.ids[2 + usize::from(*i) % (self.ids.len() - 2)];
                    let at = self.w.clock.wall();
                    let d = block_on(self.store().retire(id, at));
                    let m = block_on(self.model.retire(id, at));
                    prop_assert_eq!(d.is_ok(), m.is_ok(), "{:?} {:?}", d, m);
                }
            }
            Step::Advance(secs) => self.w.clock.advance(Duration::from_secs(*secs)),
            Step::Restart => {
                self.own = None;
                let s = self.store.take().expect("open");
                block_on(s.shutdown()).unwrap();
                let s = self.w.open();
                self.own = Some(Watched::new(&s.reader(), &self.ids[..2]));
                self.store = Some(s);
            }
            Step::Poll => self.poll(),
        }
        Ok(())
    }

    /// Brings every session to the head: the durable ones checked against the static reads at each cut, then all
    /// three against each other.
    fn poll(&mut self) {
        let (r, far) = &mut self.far;
        far.drain(&self.w, Some(r));
        if let Some(own) = &mut self.own {
            own.drain(&self.w, Some(r));
        }
        self.mine.drain(&self.w, None);
        let snap = self.model.reader().snapshot().unwrap();
        self.mine
            .check(&self.model.reader(), snap.state().durable, true);
        assert_eq!(self.far.1.state(), self.mine.state());
        if let Some(own) = &self.own {
            assert_eq!(own.state(), self.mine.state());
        }
    }
}

fn run(steps: &[Step]) -> Result<(), TestCaseError> {
    let mut rig = Rig::new();
    rig.poll();
    for s in steps {
        rig.step(s)?;
    }
    rig.poll();
    Ok(())
}

#[test]
fn live_facts_and_at_equal_the_static_reads_at_every_cut_and_the_model_after_every_step() {
    // Each case opens two stores, two readers and three sessions: a quarter of the configured cases.
    let cases = (ProptestConfig::default().cases / 4).max(16);
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner.run(&steps(), |s| run(&s)).unwrap();
    for (k, what) in SEEN.iter().zip(KINDS) {
        assert!(
            k.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "no {what} event was generated"
        );
    }
}

#[test]
fn a_late_fact_after_a_restart_and_a_series_defined_then_retired_reach_both_sessions_as_the_model_has_them()
 {
    run(&[
        Step::Emit(vec![(0, 0, 1, 0), (1, -30, 2, 0)]),
        Step::Poll,
        Step::Restart,
        Step::Emit(vec![(0, -90, 3, 0), (1, 20, 4, 3)]),
        Step::Again(0, 5),
        Step::Poll,
        Step::Define(0),
        Step::Emit(vec![(2, -1, 1, 0)]),
        Step::Poll,
        Step::Retire(0),
        Step::Poll,
    ])
    .unwrap();
}
