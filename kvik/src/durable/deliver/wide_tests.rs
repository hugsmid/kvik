//! Funnels over windows wider than a day, on a store whose summary tree only the test steps: what a deferred evaluation
//! does and does not do (Q-12926, Q-12928, Q-12929), and the deliveries beside the reference model's.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use super::{Deliverer, IDLE_READ_AT_OPEN};
use crate::config::{LogConfig, StoreConfig, TreeConfig};
use crate::consume::{
    Condition, ConditionState, Delivery, DeliveryKind, Funnel, FunnelId, Operator, ResyncPart,
    Select, Start, Trigger, TriggerCause,
};
use crate::durable::tests::block_on;
use crate::durable::tree::Job;
use crate::durable::tree::dirty::{BOUNDS_AT_OPEN, DAYS_MAX, KEYS_MAX, WORK_MAX};
use crate::durable::tree::job::{HAND_STEPPED_AT_OPEN, INTERVAL};
use crate::durable::tree::tests::later;
use crate::env::{Env, ManualClock, MemFs};
use crate::health::{DeliveryStats, Health, Reason};
use crate::read::Aggregate;
use crate::series::{Kind, SeriesSpec, StateValues, Timing, ValueType};
use crate::time::Timestamp;
use crate::types::{Intent, Reading, SeriesId, Value};
use crate::{Backend, Consumer, Store};

mod generated;
mod lasting;
mod loss_generated;
mod losses;
mod measure;

const S: i64 = 1_000_000_000;
const HOUR: i64 = 3_600 * S;
const DAY: i64 = 24 * HOUR;
const QUARTER: i64 = HOUR / 4;

const GAUGE: usize = 0;
const SWITCH: usize = 2;

type Bounds = (usize, usize, usize);
const WIDE: Bounds = (KEYS_MAX, DAYS_MAX, WORK_MAX);

fn secs(ns: i64) -> Duration {
    Duration::from_nanos(u64::try_from(ns).unwrap())
}

/// A store of either backend with one consumer. The durable one's timers and tree run only when the test calls them.
struct Side {
    config: StoreConfig,
    fs: MemFs,
    clock: ManualClock,
    bounds: Bounds,
    s: Option<Store>,
    c: Option<Consumer>,
    ids: Vec<SeriesId>,
}

impl Drop for Side {
    fn drop(&mut self) {
        self.close();
    }
}

impl Side {
    fn new(name: &str) -> Side {
        Side::of(Backend::Durable, name, WIDE)
    }

    fn of(backend: Backend, name: &str, bounds: Bounds) -> Side {
        let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
        let mut env = Env::test(clock.clone());
        let fs = MemFs::new();
        env.fs = Arc::new(fs.clone());
        env.background_timers = false;
        let config = StoreConfig::new(format!("wide-funnels/{name}"), "Etc/UTC")
            .create_if_missing(true)
            .backend(backend)
            .log(LogConfig {
                segment_size: 16 << 20,
                ..LogConfig::default()
            })
            .env(env);
        let mut side = Side {
            config,
            fs,
            clock,
            bounds,
            s: None,
            c: None,
            ids: Vec::new(),
        };
        side.open_store();
        side.scan();
        let value = ValueType::F64;
        let bool = StateValues::Bool;
        let specs = [
            ("a/b/g", Kind::Gauge { value }, 1_000),
            ("a/b/c", Kind::Counter { value }, 1_000),
            ("a/b/s", Kind::State { values: bool }, 4_000),
        ];
        for (name, kind, stale) in specs {
            let spec = SeriesSpec::new(name, kind, "")
                .expected_interval(Duration::from_secs(30))
                .staleness(Duration::from_secs(stale));
            let id = block_on(side.store().define_series(spec)).unwrap();
            side.ids.push(id);
        }
        side.take();
        side
    }

    fn open_store(&mut self) {
        IDLE_READ_AT_OPEN.set(Some(Duration::from_secs(86_400)));
        BOUNDS_AT_OPEN.set(Some(self.bounds));
        HAND_STEPPED_AT_OPEN.set(true);
        let s = block_on(Store::open(self.config.clone()));
        HAND_STEPPED_AT_OPEN.set(false);
        BOUNDS_AT_OPEN.set(None);
        IDLE_READ_AT_OPEN.set(None);
        self.s = Some(s.unwrap());
    }

    fn take(&mut self) {
        let c = block_on(self.store().consumer("w", Start::Now, Select::None));
        self.c = Some(c.unwrap());
    }

    fn close(&mut self) {
        self.c = None;
        if let Some(s) = self.s.take() {
            let _ = block_on(s.shutdown());
        }
    }

    /// A clean restart; `scan`: the tree's start has read the log above its root before the consumer is taken.
    fn restart(&mut self, scan: bool) {
        self.close();
        self.open_store();
        if scan {
            self.scan();
        }
        self.take();
    }

    fn store(&self) -> &Store {
        self.s.as_ref().unwrap()
    }

    fn consumer(&mut self) -> &mut Consumer {
        self.c.as_mut().unwrap()
    }

    fn now(&self) -> i64 {
        self.clock.wall().0
    }

    fn advance(&self, d: i64) {
        self.clock.advance(secs(d));
    }

    fn job(&self) -> Option<Arc<Job>> {
        self.store()
            .writer()
            .map(|w| w.tree.clone().expect("a tree"))
    }

    fn step(&self, by: Duration) {
        if let Some(job) = self.job() {
            job.step(self.synced(), later(by), false);
        }
    }

    fn synced(&self) -> kvik_log::writer::Position {
        let w = self.store().writer().unwrap();
        w.log().as_ref().unwrap().sync_mark().unwrap()
    }

    /// The job's first step after an open: the files started and the log above K scanned.
    fn scan(&self) {
        self.step(Duration::ZERO);
    }

    fn checkpoint(&self) {
        if let Some(w) = self.store().writer() {
            w.reader().unwrap();
            self.step(2 * INTERVAL);
        }
    }

    /// Emits, and has the deliverer take the batch as the tree is now.
    fn emit(&self, k: usize, intent: Intent, readings: &[(i64, u8)]) {
        let (now, id) = (self.now(), self.ids[k]);
        let rs: Vec<Reading> = readings
            .iter()
            .map(|&(ago, code)| {
                let v = match k {
                    SWITCH => Value::Bool(code.is_multiple_of(2)),
                    _ => Value::F64(f64::from(code) / 4.0),
                };
                Reading::new(id, Timestamp(now - ago), v)
            })
            .collect();
        block_on(self.store().emit_with(&rs, intent)).unwrap();
        if self.store().writer().is_some() {
            // The first batch of a segment is delivered once the mark covers it (Q-630).
            self.synced();
            self.on(|_| ());
        }
    }

    /// A reading in every `every`th quarter-hour of the last `days` days, a call a day, oldest first.
    fn late(&self, k: usize, days: i64, every: usize, code: u8) {
        for d in (1..=days).rev() {
            let rs: Vec<(i64, u8)> = (1..=96i64)
                .rev()
                .step_by(every)
                .map(|i| ((d - 1) * DAY + i * QUARTER - 7 * S, code ^ (i % 16) as u8))
                .collect();
            self.emit(k, Intent::Normal, &rs);
        }
    }

    fn on<R>(&self, f: impl FnOnce(&mut Deliverer) -> R) -> R {
        let w = self.store().writer().unwrap();
        w.hub.as_ref().unwrap().run(|d, c| {
            d.pump(c);
            f(d)
        })
    }

    fn tick(&self) {
        self.store().tick().unwrap();
    }

    fn drain(&mut self) -> Vec<Delivery> {
        let c = self.consumer();
        let mut out = Vec::new();
        while let Some(d) = c.try_next().unwrap() {
            block_on(c.confirm(d.id)).unwrap();
            out.push(d);
        }
        out
    }

    fn route(&self, k: usize, aggregate: Aggregate, width: i64, c: Condition) -> FunnelId {
        let f = Funnel {
            series: Select::Ids(vec![self.ids[k]]),
            operator: Some(Operator::rolling(aggregate, secs(width))),
            condition: Some(c),
        };
        block_on(self.c.as_ref().unwrap().route(f)).unwrap()
    }

    fn stats(&self) -> DeliveryStats {
        self.store().stats().delivery
    }

    fn unreadable(&self) -> Option<(u64, u64)> {
        let reasons = match self.store().health() {
            Health::Degraded { reasons } | Health::ReadOnly { reasons, .. } => reasons,
            _ => Vec::new(),
        };
        reasons.iter().find_map(|r| match r {
            Reason::LocalDataUnreadable {
                deliveries,
                evaluations,
                ..
            } => Some((*deliveries, *evaluations)),
            _ => None,
        })
    }

    /// Nodes the source of the funnels' folds was asked for.
    fn asked(&self) -> u64 {
        self.on(|d| d.tree_seat().unwrap().asked.load(Relaxed))
    }
}

fn triggers(ds: &[Delivery]) -> Vec<(Trigger, bool)> {
    ds.iter()
        .filter_map(|d| match &d.kind {
            DeliveryKind::Trigger(t) => Some((t.clone(), d.flags.unchecked)),
            _ => None,
        })
        .collect()
}

fn resync(ds: &[Delivery]) -> (ResyncPart, bool) {
    let mut found = ds.iter().filter_map(|d| match &d.kind {
        DeliveryKind::Resync(r) => Some((r.clone(), d.flags.unchecked)),
        _ => None,
    });
    let one = found.next().expect("a resync");
    assert!(found.next().is_none());
    one
}

/// Four days of readings in the tree, and three funnels over three days of them that have delivered.
fn three_funnels(name: &str) -> (Side, [FunnelId; 3]) {
    let mut r = Side::new(name);
    r.late(GAUGE, 4, 1, 64);
    r.checkpoint();
    let wide = 3 * DAY;
    let level = Condition::above(10.0).clear_below(5.0);
    let ids = [
        r.route(GAUGE, Aggregate::Max, wide, level),
        r.route(GAUGE, Aggregate::Max, wide, Condition::on_change(0.0)),
        r.route(
            GAUGE,
            Aggregate::Max,
            wide,
            Condition::stale_for(Duration::from_secs(60)),
        ),
    ];
    let mut got = triggers(&r.drain());
    r.emit(GAUGE, Intent::Normal, &[(S, 80)]);
    got.extend(triggers(&r.drain()));
    let states: Vec<_> = got.iter().map(|(t, u)| (t.state.clone(), *u)).collect();
    assert_eq!(
        states,
        [
            (ConditionState::True, false),
            (ConditionState::Value(Some(19.75)), false),
            (ConditionState::Value(Some(20.0)), false)
        ]
    );
    assert_eq!(r.stats().window_deferred, 0);
    (r, ids)
}

#[test]
fn a_deferred_evaluation_changes_no_condition_and_recovers_once_the_tree_is_back() {
    let (mut r, [_, _, stale]) = three_funnels("deferred");
    // A start whose scan has not run: the tree answers nothing.
    r.restart(false);
    assert!(resync(&r.drain()).1);
    let before = r.stats();
    assert_eq!(before.window_deferred, before.evaluations_unchecked);
    // Would fire on change.
    r.emit(GAUGE, Intent::Normal, &[(S, 200)]);
    r.advance(S);
    r.tick();
    assert_eq!(triggers(&r.drain()), []);
    let after = r.stats();
    assert!(
        after.window_deferred - before.window_deferred >= 6,
        "three funnels, on the fact and the tick"
    );
    assert_eq!(after.window_deferred, after.evaluations_unchecked);
    assert_eq!(after.window_reopens, before.window_reopens, "nothing read");
    // Stale for rests on arrivals, not on the value: it fires, flagged, without one.
    r.advance(1_100 * S);
    r.tick();
    let got = triggers(&r.drain());
    assert_eq!(got.len(), 1, "{got:?}");
    let (t, unchecked) = &got[0];
    assert_eq!(
        (t.funnel, &t.state, t.value, *unchecked),
        (stale, &ConditionState::True, None, true)
    );
    assert_eq!(r.stats().unchecked, 2, "the resync and this one");
    assert_eq!(r.unreadable(), None);

    r.scan();
    let deferred = r.stats().window_deferred;
    r.tick();
    let got = triggers(&r.drain());
    assert_eq!(got.len(), 1, "{got:?}");
    let (t, unchecked) = &got[0];
    assert_eq!(t.state, ConditionState::Value(Some(50.0)));
    assert_eq!((t.value, *unchecked), (Some(50.0), false));
    assert_eq!(r.stats().window_deferred, deferred);
    assert_eq!(r.unreadable(), None);
}

#[test]
fn a_deferred_resync_keeps_a_threshold_and_an_on_change_latch() {
    let (mut r, ids) = three_funnels("latch");
    for scan in [false, true, false] {
        r.restart(scan);
        let (part, unchecked) = resync(&r.drain());
        assert_eq!(unchecked, !scan);
        let got: Vec<_> = part
            .funnels
            .iter()
            .map(|f| (f.funnel, f.condition.clone().unwrap(), f.transition))
            .collect();
        assert_eq!(got[0], (ids[0], ConditionState::True, false));
        assert_eq!(
            got[1],
            (ids[1], ConditionState::Value(Some(20.0)), false),
            "no transition to no value"
        );
        r.scan();
        r.tick();
        assert_eq!(triggers(&r.drain()), [], "nor back to the value it had");
        assert_eq!(r.unreadable(), None);
    }
    // Routed and never delivered, there is no latch to go on from.
    r.route(GAUGE, Aggregate::Min, 3 * DAY, Condition::on_change(0.0));
    r.restart(false);
    let (part, unchecked) = resync(&r.drain());
    let f = part.funnels.last().unwrap();
    assert_eq!(f.condition, Some(ConditionState::Value(None)));
    assert!(f.transition && unchecked);
    r.scan();
    r.tick();
    assert_eq!(triggers(&r.drain()).len(), 1);
}

/// The empty window has a count, a deferred one has not: taken for it, it would clear the condition and fire again.
#[test]
fn a_deferred_count_does_not_clear_a_condition() {
    let mut r = Side::new("count");
    r.late(GAUGE, 4, 1, 64);
    r.checkpoint();
    r.route(GAUGE, Aggregate::Count, 3 * DAY, Condition::above(100.0));
    r.tick();
    assert_eq!(triggers(&r.drain()).len(), 1);
    r.restart(false);
    let (part, _) = resync(&r.drain());
    assert_eq!(part.funnels[0].condition, Some(ConditionState::True));
    r.tick();
    r.scan();
    r.tick();
    assert_eq!(triggers(&r.drain()), []);
}

/// Q-12928: only what a deferral alone made unchecked is left out.
#[test]
fn real_damage_under_a_wide_window_still_degrades_health() {
    let mut r = Side::new("damage");
    r.late(GAUGE, 4, 1, 64);
    r.checkpoint();
    r.route(GAUGE, Aggregate::Max, 3 * DAY, Condition::above(10.0));
    let spec = SeriesSpec::new(
        "a/b/plan",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "",
    )
    .timing(Timing::Scheduled)
    .expected_interval(Duration::from_secs(30))
    .staleness(Duration::from_secs(1_000));
    let plan = block_on(r.store().define_series(spec)).unwrap();
    r.ids.push(plan);
    r.emit(3, Intent::Normal, &[(2 * HOUR, 9)]);
    // Without a value: the live fact is the one before, which the deliverer keeps in the log only.
    let none = Reading::new(plan, Timestamp(r.now() - S), Value::F64(f64::NAN));
    block_on(r.store().emit(&[none])).unwrap();
    r.drain();
    let take = |r: &Side| r.on(|d| d.reader.borrow_mut().take()).expect("a reader");
    let give = |r: &Side, log| r.on(|d| *d.reader.borrow_mut() = Some(log));

    // The window's own edge cannot be read, though its nodes are there.
    r.on(|d| d.drop_folds());
    let log = take(&r);
    r.tick();
    give(&r, log);
    let s = r.stats();
    assert_eq!((s.window_deferred, s.evaluations_unchecked), (0, 1));
    assert_eq!(r.unreadable(), Some((0, 1)));

    // A deferral and a read that fails, in one evaluation: the live fact of the scheduled series.
    r.route(
        3,
        Aggregate::Max,
        3 * DAY,
        Condition::stale_for(Duration::from_secs(60)),
    );
    r.restart(false);
    r.drain();
    assert_eq!(r.unreadable(), None);
    r.on(|_| ());
    let log = take(&r);
    let before = r.stats();
    r.tick();
    give(&r, log);
    let s = r.stats();
    assert_eq!(s.window_deferred - before.window_deferred, 2);
    assert_eq!(s.evaluations_unchecked - before.evaluations_unchecked, 2);
    assert_eq!(r.unreadable(), Some((0, 1)), "of the two, one");
}

/// Q-12928: with no stored node to wait for, a deferral does not pass by itself.
#[test]
fn a_deferral_that_no_tree_can_end_degrades_health() {
    let (mut r, _) = three_funnels("tree-off");
    let with_tree = r.config.clone();
    r.config = with_tree.clone().tree(TreeConfig::default().enabled(false));
    r.restart(false);
    assert!(resync(&r.drain()).1);
    let resynced = r.stats();
    r.tick();
    let s = r.stats();
    assert_eq!(s.window_deferred - resynced.window_deferred, 3);
    assert_eq!(s.window_deferred, s.evaluations_unchecked);
    assert_eq!(r.unreadable(), Some((1, s.evaluations_unchecked)));
    r.config = with_tree;
    r.restart(true);
    assert!(!resync(&r.drain()).1);
    r.tick();
    assert_eq!(r.unreadable(), None);
}

/// Q-12928, Q-12927: nor over a series that stores no quarter-hours, whatever the tree does.
#[test]
fn a_deferral_over_a_series_without_quarter_hours_does_not_pass_but_one_before_the_scan_does() {
    let mut r = Side::new("no-quarter-hours");
    let value = ValueType::F64;
    let sparse = SeriesSpec::new("a/b/sparse", Kind::Gauge { value }, "")
        .expected_interval(Duration::from_secs(300));
    let sparse = block_on(r.store().define_series(sparse)).unwrap();
    r.restart(false);
    let doubt = |id: SeriesId| {
        let op = kvik_log::entries::RouteOperator {
            aggregate: 1,
            state: None,
            width: 3 * DAY,
        };
        let now = r.now();
        r.on(|d| {
            d.take_doubt();
            d.window_value(id.0, &op, now);
            d.take_doubt()
        })
    };
    let (sparse, gauge) = (doubt(sparse), doubt(r.ids[GAUGE]));
    assert_eq!((sparse.deferred, sparse.incomplete), (true, true));
    assert_eq!((gauge.deferred, gauge.incomplete), (true, false));
}

#[test]
fn a_reattach_trigger_sent_while_its_window_is_deferred_is_flagged_and_has_no_value() {
    let mut r = Side::new("reattach");
    r.config.limits.consumer_queue = 4;
    r.restart(true);
    r.late(GAUGE, 4, 1, 64);
    r.checkpoint();
    let facts = Funnel::facts(Select::Ids(vec![r.ids[SWITCH]]));
    block_on(r.c.as_ref().unwrap().route(facts)).unwrap();
    r.route(GAUGE, Aggregate::Max, 3 * DAY, Condition::above(30.0));
    r.drain();
    // The queue is full when the condition fires, so its trigger waits for the re-attach.
    for i in 0..4 {
        r.advance(S);
        r.emit(SWITCH, Intent::Normal, &[(0, i)]);
    }
    r.advance(S);
    r.emit(GAUGE, Intent::Normal, &[(1, 200)]);
    let (id, at) = (r.ids[GAUGE].0, r.synced());
    let dirty = &r.store().writer().unwrap().dirty;
    dirty.rebuild(id);
    dirty.settle_rebuild(id, Ok(Some(at)));
    r.on(|d| d.drop_folds());
    let got = triggers(&r.drain());
    assert_eq!(got.len(), 1, "{got:?}");
    let (t, unchecked) = &got[0];
    assert_eq!(
        (t.cause, &t.state, t.value, *unchecked),
        (TriggerCause::Reattach, &ConditionState::True, None, true)
    );
    assert!(r.stats().window_deferred > 0);
}

/// Q-8116: a fold shed for memory costs nodes at each evaluation, not a read of its width.
#[test]
fn a_shed_wide_fold_reads_nodes_and_sends_the_same_triggers() {
    let run = |shed: bool| {
        let mut r = Side::new(if shed { "shed" } else { "held" });
        r.late(GAUGE, 8, 1, 64);
        r.checkpoint();
        let wide = 7 * DAY;
        r.route(GAUGE, Aggregate::Avg, wide, Condition::on_change(0.0));
        r.route(GAUGE, Aggregate::Max, wide, Condition::above(30.0));
        r.tick();
        if shed {
            assert!(r.on(|d| d.shed_largest()));
        }
        let mut out = triggers(&r.drain());
        for i in 0..5 {
            r.advance(40 * S);
            let before = (r.asked(), r.stats().window_reopens);
            r.emit(GAUGE, Intent::Normal, &[(0, 100 + 10 * i), (30 * HOUR, i)]);
            out.extend(triggers(&r.drain()));
            if shed {
                assert_eq!(r.stats().window_folds, 0);
                let asked = r.asked() - before.0;
                assert!(asked >= 4 * 160, "a week's hours at each evaluation");
                assert!((r.stats().window_reopens - before.1) * 20 < asked);
            }
        }
        assert_eq!(r.stats().window_deferred, 0);
        assert_eq!(r.stats().window_shed, u64::from(shed));
        out
    };
    let held = run(false);
    assert!(held.len() > 5);
    assert_eq!(run(true), held);
}
