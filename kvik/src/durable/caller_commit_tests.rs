//! `log.commit_on_caller` through `Writer::emit` (spec §3 Threads, Q-3207): a shutdown waits for the turn a caller
//! is in, and that caller's call is acknowledged.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use crate::config::{LogConfig, StoreConfig};
use crate::durable::Writer;
use crate::durable::completion::{Emitted, Queued};
use crate::env::{Env, ManualClock, MemFs};
use crate::error::EmitError;
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Ack, Intent, Reading, Value};

fn wait(mut q: Queued) -> Result<Ack, EmitError> {
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(r) = q.poll(&mut cx) {
            return q.finish(r);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_shutdown_waits_for_the_turn_a_caller_is_in_and_its_call_is_acknowledged() {
    let fs = MemFs::new();
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(fs.clone());
    let config = StoreConfig::new(PathBuf::from("caller/shutdown"), "Etc/UTC")
        .create_if_missing(true)
        .log(LogConfig {
            commit_on_caller: true,
            ..LogConfig::default()
        })
        .env(env);
    let w = Writer::open(&config).unwrap();
    let spec = SeriesSpec::new(
        "a/b/c",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    );
    let id = w.define(&spec).unwrap();
    let reading = |k: i64| {
        let now = clock.wall();
        Reading::new(
            id,
            crate::time::Timestamp(now.0 - 1_000_000_000 + k),
            Value::F64(k as f64),
        )
    };
    clock.advance(Duration::from_millis(50));
    let Emitted::Queued(q) = w.emit(&[reading(1)], Intent::Normal, true).unwrap() else {
        panic!("a new reading is queued");
    };
    wait(q).unwrap();

    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let gate = Arc::new(Mutex::new(Some((entered_tx, release_rx))));
    let caller = Arc::new(Mutex::new(None));
    let c = caller.clone();
    fs.set_sync_hook(Some(Arc::new(move |p: &Path| {
        let mine = *c.lock().unwrap() == Some(std::thread::current().id());
        if mine
            && p.to_string_lossy().ends_with(".open")
            && let Some((entered, release)) = gate.lock().unwrap().take()
        {
            entered.send(()).unwrap();
            release.recv().unwrap();
        }
    })));
    clock.advance(Duration::from_millis(50));
    let r = reading(2);
    let emitter = {
        let w = w.clone();
        std::thread::spawn(move || {
            *caller.lock().unwrap() = Some(std::thread::current().id());
            match w.emit(&[r], Intent::Normal, true).unwrap() {
                Emitted::Queued(q) => wait(q),
                Emitted::Ready(a) => Ok(a),
            }
        })
    };
    entered_rx.recv().unwrap();
    let (done_tx, done_rx) = mpsc::channel();
    let stopper = {
        let w = w.clone();
        std::thread::spawn(move || {
            let r = w.shutdown();
            done_tx.send(()).unwrap();
            r
        })
    };
    assert!(
        done_rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "the shutdown waits for the caller's turn"
    );
    release_tx.send(()).unwrap();
    let ack = emitter.join().unwrap();
    assert!(ack.is_ok(), "{ack:?}");
    stopper.join().unwrap().unwrap();
}
