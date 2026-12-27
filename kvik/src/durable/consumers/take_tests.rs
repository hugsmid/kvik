//! Takes and routing changes that race, and what is decided while one reads.

use std::path::PathBuf;
use std::sync::Arc;

use std::sync::mpsc;
use std::time::Duration;

use super::super::Writer;
use super::super::pause::{Gate, Point};
use crate::backend::Error;
use crate::config::StoreConfig;
use crate::consume::{Funnel, Select, Start};
use crate::env::{Env, ManualClock, MemFs};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Intent, Reading, SeriesId, Value};

#[test]
fn two_takes_racing_for_the_last_slot_leave_one_refused_with_nothing_committed() {
    let mut env = Env::test(ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap()));
    env.fs = Arc::new(MemFs::new());
    env.background_timers = false;
    let dir = PathBuf::from("durable-unit/racing-takes");
    let mut config = StoreConfig::new(&dir, "UTC")
        .create_if_missing(true)
        .env(env);
    config.limits.max_consumers = 1;
    let w = Writer::open(&config).unwrap();
    let gauge = Kind::Gauge {
        value: ValueType::F64,
    };
    let id = w
        .define(&SeriesSpec::new("plant/a/power", gauge, "W"))
        .unwrap();
    let emits = Select::Ids(vec![id]);

    let paused = Gate::new(&dir, Point::TakeCommitted);
    let (w2, e2) = (w.clone(), emits.clone());
    let first = std::thread::spawn(move || w2.take_consumer("b", Start::Now, &e2));
    paused.reached();
    let committed = w.stats().log.durable;
    let second = w.take_consumer("c", Start::Now, &emits);
    assert!(
        matches!(second, Err(Error::TooManyConsumers(1))),
        "{second:?}"
    );
    let same = w.take_consumer("b", Start::Now, &emits);
    assert!(matches!(same, Err(Error::ConsumerInUse(_))), "{same:?}");
    assert_eq!(w.stats().log.durable, committed);
    paused.release();
    first.join().unwrap().unwrap();
    assert!(w.consumer_stats("c").is_none());
    w.release("b");
    w.take_consumer("b", Start::Now, &emits).unwrap();
    w.shutdown().unwrap();
}

#[test]
fn a_take_whose_change_fails_to_commit_gives_up_its_name_and_slot() {
    for next in ["b", "c"] {
        let mut env = Env::test(ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap()));
        let fs = MemFs::new();
        env.fs = Arc::new(fs.clone());
        env.background_timers = false;
        let dir = PathBuf::from(format!("durable-unit/failed-take-{next}"));
        let mut config = StoreConfig::new(dir, "UTC")
            .create_if_missing(true)
            .env(env);
        config.limits.max_consumers = 1;
        let w = Writer::open(&config).unwrap();
        fs.fail_syncs(true);
        let r = w.take_consumer("b", Start::Now, &Select::All);
        assert!(r.is_err());
        fs.fail_syncs(false);
        // With no change to commit a take needs no write to the log.
        let r = w.take_consumer(next, Start::Now, &Select::None);
        assert!(
            !matches!(r, Err(Error::TooManyConsumers(_) | Error::ConsumerInUse(_))),
            "{next}: {r:?}"
        );
    }
}

fn open(name: &str) -> (Arc<Writer>, PathBuf, ManualClock, [SeriesId; 2]) {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(MemFs::new());
    env.background_timers = false;
    let dir = PathBuf::from(format!("durable-unit/{name}"));
    let config = StoreConfig::new(&dir, "UTC")
        .create_if_missing(true)
        .env(env);
    let w = Writer::open(&config).unwrap();
    let ids = ["plant/a/power", "plant/b/power"].map(|n| {
        let gauge = Kind::Gauge {
            value: ValueType::F64,
        };
        w.define(&SeriesSpec::new(n, gauge, "W")).unwrap()
    });
    (w, dir, clock, ids)
}

#[test]
fn a_take_reads_its_start_point_with_the_decision_lock_free() {
    let (w, dir, clock, [id, _]) = open("start-read");
    let reading = Gate::new(&dir, Point::StartRead);
    let (w2, from) = (w.clone(), clock.wall());
    let taker = std::thread::spawn(move || {
        w2.take_consumer("c", Start::Time(from), &Select::Ids(vec![id]))
    });
    reading.reached();
    let (tx, rx) = mpsc::channel();
    let (w2, t) = (w.clone(), clock.wall());
    let emitter = std::thread::spawn(move || {
        let r = Reading::new(id, t, Value::F64(1.0));
        let queued = w2.emit(&[r], Intent::Normal, false).map(|_| ());
        tx.send(queued).unwrap();
    });
    let got = rx.recv_timeout(Duration::from_secs(10));
    reading.release();
    emitter.join().unwrap();
    taker.join().unwrap().unwrap();
    got.expect("the emit waited for the start point").unwrap();
    w.shutdown().unwrap();
}

#[test]
fn a_routing_change_decided_beside_another_is_decided_again() {
    // Whether the consumers may emit what the other takes: `a`'s funnel then closes a cycle with `b`'s.
    for cycle in [false, true] {
        let (w, dir, _, [x, y]) = open(&format!("decided-again-{cycle}"));
        let of = |id| Funnel::facts(Select::Ids(vec![id]));
        let emits = |id| match cycle {
            true => Select::Ids(vec![id]),
            false => Select::None,
        };
        w.take_consumer("a", Start::Now, &emits(y)).unwrap();
        w.take_consumer("b", Start::Now, &emits(x)).unwrap();
        let decided = Gate::new(&dir, Point::EntryPrepared);
        let (w2, f) = (w.clone(), of(x));
        let first = std::thread::spawn(move || w2.route("a", &f));
        decided.reached();
        let second = w.route(if cycle { "b" } else { "a" }, &of(y)).unwrap();
        decided.release();
        let first = first.join().unwrap();
        if cycle {
            assert!(matches!(first, Err(Error::RouteCycle(_))), "{first:?}");
        } else {
            assert_ne!(first.unwrap(), second);
            assert_eq!(w.routes("a").unwrap().len(), 2);
        }
        w.shutdown().unwrap();
    }
}
