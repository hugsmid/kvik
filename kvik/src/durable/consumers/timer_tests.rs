//! Which calls count as a run of the timers, which the `kvik-deliver` thread then leaves alone for a second.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use super::super::Writer;
use crate::config::StoreConfig;
use crate::consume::{Select, Start};
use crate::env::{Env, ManualClock, MemFs};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Intent, Reading, Value};

#[test]
fn a_tick_and_an_emit_count_as_a_run_of_the_timers() {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let t = clock.wall();
    let mut env = Env::test(clock);
    env.fs = Arc::new(MemFs::new());
    // Only the calls below run them.
    env.background_timers = false;
    let config = StoreConfig::new(PathBuf::from("durable-unit/timers-counted"), "UTC")
        .create_if_missing(true)
        .env(env);
    let w = Writer::open(&config).unwrap();
    let gauge = Kind::Gauge {
        value: ValueType::F64,
    };
    let id = w
        .define(&SeriesSpec::new("plant/a/power", gauge, "W"))
        .unwrap();
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    let hub = w.hub().unwrap();

    let before = Instant::now();
    w.tick();
    assert!(hub.last_tick() >= before, "a tick");
    let before = Instant::now();
    w.emit(
        &[Reading::new(id, t, Value::F64(1.0))],
        Intent::Normal,
        true,
    )
    .unwrap();
    // An emit owes a run, which whoever takes the batches next makes.
    hub.run(|d, c| d.pump(c));
    assert!(hub.last_tick() >= before, "an emit");
    w.shutdown().unwrap();
}
