use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use crate::config::StoreConfig;
use crate::consume::{Funnel, Select, Start};
use crate::durable::{Emitted, Writer};
use crate::env::{Env, ManualClock, MemFs};
use crate::error::Refusal;
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Intent, Outcome, Reading, SeriesId, Value};

fn open(name: &str) -> (Arc<Writer>, ManualClock) {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(MemFs::new());
    env.background_timers = false;
    let config = StoreConfig::new(
        PathBuf::from(format!("durable-unit/published/{name}")),
        "UTC",
    )
    .create_if_missing(true)
    .env(env);
    (Writer::open(&config).unwrap(), clock)
}

fn gauge(name: &str) -> SeriesSpec {
    let kind = Kind::Gauge {
        value: ValueType::F64,
    };
    SeriesSpec::new(name, kind, "W")
}

/// Whether consumer `c` may emit a reading on `id`.
fn may(w: &Arc<Writer>, clock: &ManualClock, id: SeriesId) -> bool {
    clock.advance(Duration::from_millis(1));
    let r = Reading::new(id, clock.wall(), Value::F64(1.0));
    match w.consumer_emit("c", &[r]).unwrap() {
        Emitted::Queued(_) => true,
        Emitted::Ready(a) => {
            assert_eq!(a.outcomes, vec![Outcome::Refused(Refusal::NotDeclared)]);
            false
        }
    }
}

#[test]
fn a_consumer_s_own_emits_follow_each_routing_change_definition_and_alias_at_once() {
    let (w, clock) = open("emits");
    let a = w.define(&gauge("plant/a/power")).unwrap();
    let other = w.define(&gauge("tank/a/level")).unwrap();
    let take = |emits: &Select| w.take_consumer("c", Start::Now, emits).unwrap();
    take(&Select::Names("plant/*/power".into()));
    assert!(may(&w, &clock, a));
    assert!(!may(&w, &clock, other));
    let b = w.define(&gauge("plant/b/power")).unwrap();
    assert!(may(&w, &clock, b), "defined after the take");
    w.alias(other, "plant/c/power").unwrap();
    assert!(may(&w, &clock, other), "by an alias");
    w.release("c");
    assert!(
        w.consumer_emit("c", &[]).is_err(),
        "a handle dropped emits nothing"
    );
    take(&Select::Ids(vec![b]));
    assert!(!may(&w, &clock, a));
    assert!(may(&w, &clock, b));
    w.release("c");
    take(&Select::All);
    assert!(may(&w, &clock, a));
    w.release("c");
    take(&Select::None);
    assert!(!may(&w, &clock, a));
    w.shutdown().unwrap();
}

#[test]
fn consumer_statistics_are_as_of_the_last_call_that_changed_them() {
    let (w, clock) = open("stats");
    let id = w.define(&gauge("plant/a/power")).unwrap();
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    let f = w.route("c", &Funnel::facts(Select::All)).unwrap();
    let before = w.consumer_stats("c").unwrap();
    assert_eq!((before.funnels, before.unconfirmed), (1, 0));
    let r = Reading::new(id, clock.wall(), Value::F64(1.0));
    match w.emit(&[r], Intent::Normal, true).unwrap() {
        Emitted::Queued(q) => drop(crate::durable::tests::wait(q).unwrap()),
        Emitted::Ready(a) => panic!("{a:?}"),
    }
    let d = w.poll_delivery("c", None).unwrap().unwrap();
    assert_eq!(w.consumer_stats("c").unwrap().unconfirmed, 1);
    w.confirm("c", d.id).unwrap();
    let after = w.consumer_stats("c").unwrap();
    assert_eq!((after.cursor, after.unconfirmed), (d.position, 0));
    w.unroute("c", f).unwrap();
    assert_eq!(w.consumer_stats("c").unwrap().funnels, 0);
    assert!(w.consumer_stats("d").is_none());
    w.shutdown().unwrap();
}

/// A seed, a gate's history or a take's replay is read in the deliverer's turn (Q-13316).
#[test]
fn emits_health_and_statistics_answer_while_the_deliverer_is_held() {
    let (w, clock) = open("held");
    let id = w.define(&gauge("plant/a/power")).unwrap();
    w.take_consumer("c", Start::Now, &Select::All).unwrap();
    let held = w.hub().unwrap().hold();
    let (tx, rx) = mpsc::channel();
    let w2 = w.clone();
    let asker = std::thread::spawn(move || {
        let r = Reading::new(id, clock.wall(), Value::F64(1.0));
        w2.emit(&[r], Intent::Normal, false).unwrap();
        assert!(may(&w2, &clock, id));
        w2.health();
        w2.stats();
        tx.send(w2.consumer_stats("c").is_some()).unwrap();
    });
    let got = rx.recv_timeout(Duration::from_secs(10));
    drop(held);
    asker.join().unwrap();
    assert_eq!(got, Ok(true));
    w.shutdown().unwrap();
}
