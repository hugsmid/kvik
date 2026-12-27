use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::*;
use crate::config::StoreConfig;
use crate::consume::{Condition, DeliveryKind, Funnel, Select, Start};
use crate::durable::pause::{Call, Hold, Point};
use crate::durable::tests::wait;
use crate::durable::{Emitted, Writer};
use crate::env::{Env, ManualClock, MemFs};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Intent, Outcome, Reading, SeriesId, Value};

fn p(sequence: u64) -> LogPos {
    LogPos {
        generation: 1,
        sequence,
    }
}

fn at(now: i64) -> Stamp {
    Stamp {
        now,
        wall: now,
        mono: now,
    }
}

fn all(mut o: Owed) -> Vec<Stamp> {
    std::iter::from_fn(|| o.next(|_| true)).collect()
}

#[test]
fn runs_owed_are_kept_by_position_and_an_exact_repeat_once() {
    let mut o = Owed::default();
    for (upto, now) in [(5, 10), (7, 30), (5, 20), (5, 20), (7, 30)] {
        o.note(p(upto), at(now));
    }
    assert_eq!(o.next(|q| q < p(5)), None);
    assert_eq!(all(o), [at(10), at(20), at(30)]);
}

#[test]
fn at_the_bound_the_newest_run_replaces_the_last() {
    let n = i64::try_from(OWED).unwrap();
    let mut o = Owed::default();
    for i in 0..n + 3 {
        o.note(p(5), at(i));
    }
    let kept = all(o);
    assert_eq!(kept.len(), OWED);
    assert_eq!(kept[OWED - 2..], [at(n - 2), at(n + 2)]);
}

struct Rig {
    w: Arc<Writer>,
    id: SeriesId,
    dir: PathBuf,
    clock: ManualClock,
}

/// A store whose consumer `c` takes every fact of a series and is told when it is stale for a second.
fn rig(name: &str) -> Rig {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(MemFs::new());
    env.background_timers = false;
    let dir = PathBuf::from(format!("durable-unit/owed/{name}"));
    let config = StoreConfig::new(&dir, "UTC")
        .create_if_missing(true)
        .env(env);
    let w = Writer::open(&config).unwrap();
    let kind = Kind::Gauge {
        value: ValueType::F64,
    };
    let spec = SeriesSpec::new("a/b/timed", kind, "W").expected_interval(Duration::from_secs(1));
    let id = w.define(&spec).unwrap();
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    let stale = Funnel {
        series: Select::Ids(vec![id]),
        operator: None,
        condition: Some(Condition::stale_for(Duration::from_secs(1))),
    };
    w.route("c", &stale).unwrap();
    w.route("c", &Funnel::facts(Select::Ids(vec![id]))).unwrap();
    Rig { w, id, dir, clock }
}

impl Rig {
    fn emit(&self) -> u64 {
        let r = Reading::new(self.id, self.clock.wall(), Value::F64(1.0));
        let Emitted::Queued(q) = self.w.emit(&[r], Intent::Normal, true).unwrap() else {
            panic!("nothing queued");
        };
        match wait(q).unwrap().outcomes[0] {
            Outcome::Recorded { position, .. } => position.sequence,
            ref o => panic!("{o:?}"),
        }
    }
}

#[test]
fn a_timer_due_between_batches_not_yet_taken_fires_after_the_one_before_it() {
    let r = rig("between");
    let held = Hold::new(&r.dir, Point::DeliverThread);
    let mut want = Vec::new();
    for _ in 0..3 {
        let at = r.emit();
        want.extend([("fact", at), ("trigger", at)]);
        r.clock.advance(Duration::from_secs(60));
    }
    let mut got = Vec::new();
    while let Some(d) = r.w.poll_delivery("c", None).unwrap() {
        match d.kind {
            DeliveryKind::Fact(_) => got.push(("fact", d.position.sequence)),
            DeliveryKind::Trigger(t) if t.state == crate::consume::ConditionState::True => {
                got.push(("trigger", d.position.sequence));
            }
            DeliveryKind::Trigger(_) => {}
            k => panic!("{k:?}"),
        }
    }
    assert_eq!(got, want);
    drop(held);
    r.w.shutdown().unwrap();
}

#[test]
fn a_run_owed_since_before_the_last_batch_s_instant_is_made_as_of_that_instant() {
    let r = rig("instants");
    let held = Hold::new(&r.dir, Point::DeliverThread);
    r.clock.advance(Duration::from_secs(5));
    r.emit();
    let hub = r.w.hub().unwrap();
    let (stamped, evaluated) = hub.run_quiet(|d, c| {
        d.pump(c);
        d.owed.note(d.head, at(1));
        d.pump(c);
        let last = d.consumers["c"].evaluated.values().copied().max();
        (d.stamped, last)
    });
    assert_eq!(evaluated, Some(stamped.now));
    drop(held);
    r.w.shutdown().unwrap();
}

#[test]
fn a_run_owed_since_before_the_last_run_of_the_timers_is_made_as_of_that_run() {
    let r = rig("after-a-run");
    let held = Hold::new(&r.dir, Point::DeliverThread);
    r.emit();
    let hub = r.w.hub().unwrap();
    let owed = hub.run_quiet(|d, c| {
        d.pump(c);
        c.stamp()
    });
    r.clock.advance(Duration::from_secs(60));
    let (ran, evaluated) = hub.run_quiet(|d, c| {
        d.tick(c);
        d.owed.note(d.head, owed);
        d.pump(c);
        let last = d.consumers["c"].evaluated.values().copied().max();
        (c.now, last)
    });
    assert_eq!(evaluated, Some(ran));
    drop(held);
    r.w.shutdown().unwrap();
}

/// Taken as of the turn's clocks, read before the commit, its fact would lie in the future and fire later, by the timer
/// (`spec.md` §4 Future facts).
#[test]
fn a_batch_committed_while_a_turn_runs_is_taken_as_of_its_own_acknowledgement() {
    let r = rig("mid-turn");
    let held = Hold::new(&r.dir, Point::DeliverThread);
    let above = Funnel {
        series: Select::Ids(vec![r.id]),
        operator: None,
        condition: Some(Condition::above(0.5)),
    };
    let above = r.w.route("c", &above).unwrap();
    r.w.hub().unwrap().run_quiet(|d, c| {
        r.clock.advance(Duration::from_secs(1));
        r.emit();
        d.pump(c);
    });
    let mut causes = Vec::new();
    while let Some(d) = r.w.poll_delivery("c", None).unwrap() {
        if let DeliveryKind::Trigger(t) = d.kind
            && t.funnel == above
        {
            causes.push(t.cause);
        }
    }
    assert_eq!(causes, [crate::consume::TriggerCause::Fact]);
    drop(held);
    r.w.shutdown().unwrap();
}

/// The batch ends a silence a millisecond before it would be reported, and the clocks are read after that.
#[test]
fn a_batch_acknowledged_before_the_turn_s_clocks_are_read_is_taken_before_its_timers_run() {
    const MS: Duration = Duration::from_millis(1);
    let r = Arc::new(rig("before-clocks"));
    let held = Hold::new(&r.dir, Point::DeliverThread);
    r.emit();
    let drain = || {
        let (mut facts, mut stale) = (0, 0);
        while let Some(d) = r.w.poll_delivery("c", None).unwrap() {
            match d.kind {
                DeliveryKind::Fact(_) => facts += 1,
                DeliveryKind::Trigger(_) => stale += 1,
                k => panic!("{k:?}"),
            }
        }
        (facts, stale)
    };
    assert_eq!(drain(), (1, 0));
    let staleness = r.w.hub().unwrap().run_quiet(|d, _| {
        let s = d.view.registry.get(r.id.0).unwrap();
        u64::try_from(s.def.staleness.unwrap()).unwrap()
    });
    let limit = Duration::from_nanos(staleness) + Duration::from_secs(1);
    r.clock.advance(limit - MS);
    let once = AtomicBool::new(false);
    let rig = r.clone();
    let hook = Call::new(&r.dir, Point::TurnClocks, move || {
        if !once.swap(true, Ordering::SeqCst) {
            rig.emit();
            rig.clock.advance(2 * MS);
        }
    });
    assert_eq!(drain(), (1, 0), "a silence that had ended was reported");
    drop(hook);
    r.clock.advance(limit);
    assert_eq!(drain(), (0, 1));
    drop(held);
    r.w.shutdown().unwrap();
}
