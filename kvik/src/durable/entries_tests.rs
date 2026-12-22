//! The entry in progress (Q-202).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use super::Writer;
use super::pause::{Call, Gate, Point};
use crate::config::StoreConfig;
use crate::env::{Env, ManualClock, MemFs};
use crate::error::Wait;
use crate::series::{Kind, SeriesSpec, ValueType};

fn gauge(name: &str) -> SeriesSpec {
    let kind = Kind::Gauge {
        value: ValueType::F64,
    };
    SeriesSpec::new(name, kind, "W")
}

fn open(name: &str) -> (Arc<Writer>, MemFs, PathBuf) {
    let fs = MemFs::new();
    let mut env = Env::test(ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap()));
    env.fs = Arc::new(fs.clone());
    env.background_timers = false;
    let dir = PathBuf::from(format!("durable-unit/{name}"));
    let config = StoreConfig::new(&dir, "UTC")
        .create_if_missing(true)
        .env(env);
    (Writer::open(&config).unwrap(), fs, dir)
}

/// Runs `call` while a definition whose sync fails is in progress, once it waits for the definition; it must end.
fn beside_a_failing_entry<T: Send + 'static>(
    name: &str,
    call: impl FnOnce(&Arc<Writer>) -> T + Send + 'static,
) -> (Arc<Writer>, T) {
    let (w, fs, dir) = open(name);
    let gate = Gate::new(&dir, Point::EntryQueued);
    fs.fail_syncs(true);
    let w2 = w.clone();
    let define = std::thread::spawn(move || w2.define(&gauge("plant/a/power")));
    gate.reached();
    let (tx, rx) = mpsc::channel();
    let w3 = w.clone();
    std::thread::spawn(move || tx.send(call(&w3)));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !w.waiting.now().reasons.contains(&Wait::EntryInProgress) {
        assert!(
            std::time::Instant::now() < deadline,
            "the call never waited"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    gate.release();
    assert!(define.join().unwrap().is_err());
    let out = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the waiting call was left behind");
    (w, out)
}

#[test]
fn an_entry_that_fails_to_commit_lets_later_calls_decide() {
    let (w, r) = beside_a_failing_entry("failed-entry", |w| w.define(&gauge("plant/b/power")));
    assert!(r.is_err(), "the store is read-only");
    assert!(w.try_decision().is_some());
    assert_eq!(w.waiting.now().calls, 0);
    assert!(w.try_decision().unwrap().registry.iter().next().is_none());
}

#[test]
fn an_entry_whose_caller_panics_lets_later_calls_decide() {
    let (w, _, dir) = open("panicked-entry");
    let armed = Call::new(&dir, Point::EntryQueued, || panic!("injected"));
    let w2 = w.clone();
    let define = std::thread::spawn(move || w2.define(&gauge("plant/a/power")));
    assert!(define.join().is_err());
    drop(armed);
    assert!(w.try_decision().is_some());
}
