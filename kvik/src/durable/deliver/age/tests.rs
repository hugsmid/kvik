use std::sync::Arc;
use std::time::Duration;

use crate::config::{LogConfig, StoreConfig};
use crate::consume::{Funnel, Select, Start};
use crate::durable::pause::{Gate, Point};
use crate::durable::{Emitted, Writer, tests::wait};
use crate::env::{Env, ManualClock};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Intent, Reading, Value};

#[test]
fn a_batch_acknowledged_and_not_yet_taken_counts_from_its_commit() {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(kvik_log::fs::MemFs::new());
    let config = StoreConfig::new("durable-unit/cursor-age", "Etc/UTC")
        .create_if_missing(true)
        .env(env)
        .log(LogConfig {
            min_sync_interval: Duration::ZERO,
            ..LogConfig::default()
        });
    let w = Writer::open(&config).unwrap();
    let kind = Kind::Gauge {
        value: ValueType::F64,
    };
    let g = w.define(&SeriesSpec::new("a/b/c", kind, "W")).unwrap();
    let emit = |v: f64| {
        let r = Reading::new(g, clock.wall(), Value::F64(v));
        if let Emitted::Queued(q) = w.emit(&[r], Intent::Normal, true).unwrap() {
            wait(q).unwrap();
        }
    };
    let drain = || {
        while let Some(d) = w.poll_delivery("c", None).unwrap() {
            w.confirm("c", d.id).unwrap();
        }
    };
    let age = || w.consumer_stats("c").unwrap().cursor_age;
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    w.route("c", &Funnel::facts(Select::Ids(vec![g]))).unwrap();
    emit(1.0);
    drain();
    let gate = Gate::new(w.dir(), Point::DeliverRead);
    clock.advance(Duration::from_secs(5));
    assert_eq!(age(), Some(Duration::ZERO));
    emit(2.0);
    assert_eq!(age(), Some(Duration::ZERO), "committed now");
    clock.advance(Duration::from_secs(3));
    emit(3.0);
    assert_eq!(age(), Some(Duration::from_secs(3)), "the first of the two");
    gate.release();
    drain();
    assert_eq!(age(), Some(Duration::ZERO));
    w.shutdown().unwrap();
}
