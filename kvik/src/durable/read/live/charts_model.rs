//! Live `Buckets`, `Calendar` and rolling `Window` against the static reads at each batch's cut and `now`, and against the model
//! backend's session, which computes each batch again from its head (I6), over gauge, counter, interval and scheduled
//! series with in-order, late, future and repeated facts, `now` moving across bucket and period edges, restarts and
//! reader-process polls.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

use super::tests::{Held, S, T0, TICK, World, apply, gauge};
use crate::config::{Backend, StoreConfig};
use crate::durable::tests::block_on;
use crate::env::Env;
use crate::read::{
    Aggregate, CalendarPeriod, ChartData, LiveEvent, LiveId, LiveOptions, Query, ReadAnswer,
    Resolution, Updated, Window,
};
use crate::series::{IntervalLength, Kind, SeriesSpec, Timing, ValueType};
use crate::time::{LocalDate, TimeRange, Timestamp, ZoneName};
use crate::types::{Quality, Reading, SeriesId, Value};
use crate::{LiveSession, Reader, Store};

/// The interval series' length, in seconds.
const D: i64 = 10;

#[derive(Clone, Debug)]
pub(super) enum Step {
    /// Readings (series drawn, seconds from now, value code, quality code).
    Emit(Vec<(u8, i64, u8, u8)>),
    /// A reading again at the time of the k-th reading emitted, with a new value.
    Again(u8, u8),
    Advance(u64),
    Restart,
    Poll,
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let reading = (
        any::<u8>(),
        prop_oneof![3 => prop::sample::select(vec![-150i64, -40, -1, 0, 25, 70]), 1 => -400i64..200],
        any::<u8>(),
        any::<u8>(),
    );
    let step = prop_oneof![
        8 => prop::collection::vec(reading, 1..5).prop_map(Step::Emit),
        3 => (any::<u8>(), any::<u8>()).prop_map(|(k, v)| Step::Again(k, v)),
        4 => prop_oneof![Just(0u64), 1u64..20, 25u64..90].prop_map(Step::Advance),
        1 => Just(Step::Restart),
        4 => Just(Step::Poll),
    ];
    prop::collection::vec(step, 1..24)
}

/// A gauge, a counter, an interval series and a scheduled gauge.
fn specs() -> Vec<SeriesSpec> {
    let f64v = ValueType::F64;
    vec![
        gauge("h/d0/power"),
        SeriesSpec::new("h/d1/energy", Kind::Counter { value: f64v }, "Wh"),
        SeriesSpec::new(
            "h/d2/rain",
            Kind::Interval {
                value: f64v,
                length: IntervalLength::Fixed {
                    d: Duration::from_secs(D as u64),
                    phase: Duration::ZERO,
                },
            },
            "mm",
        ),
        gauge("h/d3/price").timing(Timing::Scheduled),
    ]
}

fn day() -> CalendarPeriod {
    CalendarPeriod::Day(LocalDate::new(2026, 1, 1))
}

/// Per series: a fixed-step chart and an automatic one, both ending ahead of the start, and its day so far in the
/// site zone and in a named one (Q-10693).
pub(super) fn queries(ids: &[SeriesId]) -> Vec<Query> {
    let aggs = [
        Aggregate::Avg,
        Aggregate::Increase,
        Aggregate::Sum,
        Aggregate::Max,
    ];
    let mut out = Vec::new();
    for (id, agg) in ids.iter().zip(aggs) {
        out.push(Query::Buckets {
            series: *id,
            range: TimeRange::new(Timestamp(T0 - 125 * S), Timestamp(T0 + 185 * S)),
            resolution: Resolution::Step(Duration::from_secs(30)),
        });
        out.push(Query::Buckets {
            series: *id,
            range: TimeRange::new(Timestamp(T0 - 60 * S), Timestamp(T0 + 120 * S)),
            resolution: Resolution::Auto { max_points: 6 },
        });
        out.push(Query::Calendar {
            series: *id,
            period: day(),
            zone: None,
            aggregate: agg.clone(),
        });
        out.push(Query::Calendar {
            series: *id,
            period: CalendarPeriod::Day(LocalDate::new(2025, 12, 31)),
            zone: Some(ZoneName::new("Etc/GMT+1")),
            aggregate: agg.clone(),
        });
        for secs in [45, 150] {
            out.push(Query::Window {
                series: *id,
                window: Window::rolling(Duration::from_secs(secs)),
                aggregate: agg.clone(),
            });
        }
    }
    out
}

/// Event kinds the sessions sent, counted so the property is known to reach each.
const KINDS: [&str; 3] = ["buckets", "chart", "window"];
static SEEN: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

fn count(b: &crate::read::UpdateBatch) {
    for (_, e) in &b.events {
        let k = match e {
            LiveEvent::Updated(Updated::Buckets { .. }) => 0,
            LiveEvent::Updated(Updated::Chart { .. }) => 1,
            LiveEvent::Updated(Updated::Window { .. }) => 2,
            _ => continue,
        };
        SEEN[k].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Whether what `held` holds of `q` is the static read at the snapshot's cut and `now`; on a difference, names the
/// first bucket that differs rather than the whole chart.
pub(super) fn chart_is_static(snap: &crate::Snapshot, q: &Query, held: &Held) {
    match snap.read(q).unwrap() {
        ReadAnswer::Buckets(c) => {
            let got = held.chart.as_ref().expect("opened");
            if let (ChartData::Buckets { buckets: g, .. }, ChartData::Buckets { buckets: want, .. }) =
                (got, &c)
                && g.len() == want.len()
            {
                for (a, b) in g.iter().zip(want) {
                    assert_eq!(a, b, "{q:?} at now {:?}", snap.now());
                }
            }
            assert!(
                got == &c,
                "{q:?} at now {:?}: form or length differs",
                snap.now()
            );
        }
        ReadAnswer::Calendar(w) | ReadAnswer::Window(w) => {
            assert_eq!(held.window.as_ref().expect("opened"), &w, "{q:?}")
        }
        a => unreachable!("{a:?}"),
    }
}

pub(super) struct Watched {
    pub(super) session: LiveSession,
    pub(super) reads: Vec<(LiveId, Query)>,
    pub(super) held: BTreeMap<LiveId, Held>,
}

impl Watched {
    pub(super) fn new(r: &Reader, qs: &[Query]) -> Self {
        let mut session = r.session();
        let reads = qs
            .iter()
            .map(|q| {
                (
                    session.open(q.clone(), LiveOptions::default()).unwrap(),
                    q.clone(),
                )
            })
            .collect();
        Watched {
            session,
            reads,
            held: BTreeMap::new(),
        }
    }

    /// Every batch until a call brings none or the cut stops moving (an open bucket moves with `now`, so batches
    /// need not end), each checked against the static reads of `check` at its cut and `now`, and of `model`, which
    /// holds the same facts, at that `now`.
    pub(super) fn drain(&mut self, w: &World, check: Option<&Reader>, model: Option<&Reader>) {
        let mut last = None;
        for _ in 0..200 {
            w.clock.advance(TICK);
            let Some(b) = self.session.next(Duration::ZERO).unwrap() else {
                return;
            };
            let again = last.replace(b.durable) == Some(b.durable);
            count(&b);
            apply(&mut self.held, &b);
            if let Some(r) = check {
                let snap = r.snapshot().unwrap();
                assert_eq!((snap.state().durable, snap.now()), (b.durable, b.now));
                self.check(&snap);
            }
            if let Some(m) = model {
                let snap = m.snapshot().unwrap();
                assert_eq!(snap.now(), b.now);
                self.check(&snap);
            }
            if again {
                return;
            }
        }
        panic!("no end of batches");
    }

    pub(super) fn check(&self, snap: &crate::Snapshot) {
        for (id, q) in &self.reads {
            if let Some(h) = self.held.get(id) {
                chart_is_static(snap, q, h);
            }
        }
    }
}

struct Rig {
    w: World,
    store: Option<Store>,
    model: Store,
    ids: Vec<SeriesId>,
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
        let w = World::new(&format!("charts-model-{}", next()));
        let store = w.open();
        let model = block_on(Store::open(
            StoreConfig::new(PathBuf::from(format!("charts-model/{}", next())), "Etc/UTC")
                .create_if_missing(true)
                .backend(Backend::Model)
                .env(Env::test(w.clock.clone())),
        ))
        .unwrap();
        let mut ids = Vec::new();
        for spec in specs() {
            let d = block_on(store.define_series(spec.clone())).unwrap();
            assert_eq!(block_on(model.define_series(spec)).unwrap(), d);
            ids.push(d);
        }
        let qs = queries(&ids);
        let r = w.reader();
        let far = Watched::new(&r, &qs);
        let own = Some(Watched::new(&store.reader(), &qs));
        let mine = Watched::new(&model.reader(), &qs);
        Rig {
            w,
            store: Some(store),
            model,
            ids,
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
        match s {
            Step::Emit(rs) => {
                let now = self.w.clock.wall().0;
                let readings = rs
                    .iter()
                    .map(|&(i, secs, v, q)| {
                        let k = usize::from(i) % self.ids.len();
                        let mut t = now + secs * S;
                        // An interval reading lies on its grid (spec §6b).
                        if k == 2 {
                            t = t.div_euclid(D * S) * D * S;
                        }
                        let quality =
                            [Quality::Good, Quality::Good, Quality::Suspect, Quality::Bad]
                                [usize::from(q % 4)];
                        Reading::new(self.ids[k], Timestamp(t), Value::F64(f64::from(v % 9)))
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
                        Value::F64(f64::from(*v % 9) + 0.5),
                    )])?;
                }
            }
            Step::Advance(secs) => self.w.clock.advance(Duration::from_secs(*secs)),
            Step::Restart => {
                self.own = None;
                let s = self.store.take().expect("open");
                block_on(s.shutdown()).unwrap();
                let s = self.w.open();
                self.own = Some(Watched::new(&s.reader(), &queries(&self.ids)));
                self.store = Some(s);
            }
            Step::Poll => self.poll(),
        }
        Ok(())
    }

    /// Brings every session to the head, each batch checked against the static reads at its cut and `now`: the
    /// durable sessions' against both backends. Sessions drained in turn are judged at different `now`s, so their
    /// states are compared through the static reads, not with each other.
    fn poll(&mut self) {
        let m = self.model.reader();
        let (r, far) = &mut self.far;
        far.drain(&self.w, Some(r), Some(&m));
        if let Some(own) = &mut self.own {
            own.drain(&self.w, Some(r), Some(&m));
        }
        self.mine.drain(&self.w, Some(&m), None);
    }
}

pub(super) fn run(steps: &[Step]) -> Result<(), TestCaseError> {
    let mut rig = Rig::new();
    rig.poll();
    for s in steps {
        rig.step(s)?;
    }
    rig.poll();
    Ok(())
}

#[test]
fn live_buckets_calendar_and_rolling_window_equal_the_static_reads_at_every_cut_and_now_and_the_model_after_every_step()
 {
    // Each case opens two stores, two readers and three sessions of sixteen reads: a quarter of the cases.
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
