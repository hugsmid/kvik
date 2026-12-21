//! Helpers shared by the SQL tests: an executor, a store holding every value type with a revision, and rendering.

#![allow(dead_code)]

use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use kvik::env::{Env, ManualClock};
use kvik::{
    Backend, Kind, LogConfig, Position, Reader, Reading, SeriesId, SeriesSpec, StateValues, Store,
    StoreConfig, Timestamp, Value, ValueType,
};
use kvik_sql::datafusion::arrow::record_batch::RecordBatch;
use kvik_sql::datafusion::arrow::util::pretty::pretty_format_batches;
use kvik_sql::{Sql, SqlOptions};

struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Runs a future to completion on this thread; panics after ten seconds.
pub fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "the future did not complete");
        thread::park_timeout(left);
    }
}

/// Noon UTC on a Monday in January.
pub fn start() -> Timestamp {
    "2026-01-05T12:00:00Z".parse().unwrap()
}

/// `start() + secs`.
pub fn at(secs: i64) -> Timestamp {
    Timestamp(start().0 + secs * 1_000_000_000)
}

/// `at(secs)` as a SQL timestamp literal.
pub fn lit(secs: i64) -> String {
    format!(
        "TIMESTAMP '{}'",
        jiff::Timestamp::from_nanosecond(at(secs).0.into()).unwrap()
    )
}

/// Both backends.
pub const BACKENDS: [Backend; 2] = [Backend::Model, Backend::Durable];

/// A store of a series per value type, named states included (no backend defines a decimal series yet), one retired series, and a second batch
/// revising the first.
pub struct Fixture {
    pub store: Store,
    pub clock: ManualClock,
    pub env: Env,
    pub dir: String,
    pub power: SeriesId,
    pub energy: SeriesId,
    pub door: SeriesId,
    pub note: SeriesId,
    /// Named states `off`, `eco`, `boost`.
    pub mode: SeriesId,
    /// Retired after the second batch: never a member of a table (Q-11164).
    pub old: SeriesId,
    /// The last position of the first batch.
    pub first: Position,
    /// A wall time between the two batches' commits.
    pub between: Timestamp,
}

fn spec(name: &str, kind: Kind, unit: &str) -> SeriesSpec {
    SeriesSpec::new(name, kind, unit).expected_interval(Duration::from_secs(5))
}

/// The fixture on `backend`, with `slots` query slots.
pub fn fixture_with(backend: Backend, name: &str, slots: u32) -> Fixture {
    let clock = ManualClock::new(start());
    let env = Env::test(clock.clone());
    let dir = match backend {
        Backend::Model => format!("kvik-sql-test/{name}"),
        _ => format!("kvik-sql-test/durable/{name}"),
    };
    let mut log = LogConfig::default();
    log.segment_size = 16 << 20;
    let config = StoreConfig::new(dir.clone(), "Etc/UTC")
        .create_if_missing(true)
        .backend(backend)
        .env(env.clone())
        .log(log)
        .query_slots(slots);
    let store = block_on(Store::open(config)).unwrap();
    let define = |s: SeriesSpec| block_on(store.define_series(s)).unwrap();
    let power = define(spec(
        "site/a/power",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    ));
    let energy = define(spec(
        "site/a/energy",
        Kind::Counter {
            value: ValueType::F64,
        },
        "kWh",
    ));
    let door = define(spec(
        "site/b/door",
        Kind::State {
            values: StateValues::Bool,
        },
        "",
    ));
    let note = define(spec("site/b/note", Kind::Text, ""));
    let mode = define(spec(
        "site/b/mode",
        Kind::State {
            values: StateValues::Named(vec!["off".into(), "eco".into(), "boost".into()]),
        },
        "",
    ));
    let old = define(spec(
        "site/c/old",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    ));
    clock.advance(Duration::from_secs(120));
    let mut first = Vec::new();
    for i in 0..12 {
        first.push(Reading::new(
            power,
            at(i * 5),
            Value::F64(100.0 + i as f64 * 2.5),
        ));
    }
    for i in 0..6 {
        first.push(Reading::new(
            energy,
            at(i * 10),
            Value::F64(10.0 + i as f64 * 0.25),
        ));
    }
    for (i, b) in [false, true, false].into_iter().enumerate() {
        first.push(Reading::new(door, at(i as i64 * 20), Value::Bool(b)));
    }
    first.push(Reading::new(note, at(0), Value::Text("start".into())));
    for (i, s) in [0u16, 2, 1, 2].into_iter().enumerate() {
        first.push(Reading::new(mode, at(i as i64 * 15), Value::State(s)));
    }
    for i in 0..3 {
        first.push(Reading::new(old, at(i * 10), Value::F64(7.0)));
    }
    first.push(Reading::new(note, at(30), Value::Text("half".into())));
    let ack = block_on(store.emit(&first)).unwrap();
    assert_eq!(ack.recorded(), first.len(), "{ack:?}");
    let first = ack.last().unwrap();
    clock.advance(Duration::from_secs(5));
    let between = clock.wall();
    clock.advance(Duration::from_secs(5));
    let second = [
        Reading::new(power, at(0), Value::F64(99.5)),
        Reading::new(power, at(65), Value::F64(130.0)),
    ];
    let ack = block_on(store.emit(&second)).unwrap();
    assert_eq!(ack.recorded(), second.len(), "{ack:?}");
    block_on(store.retire(old, at(100))).unwrap();
    Fixture {
        store,
        clock,
        env,
        dir,
        power,
        energy,
        door,
        note,
        mode,
        old,
        first,
        between,
    }
}

/// The fixture with the default slots.
pub fn fixture(backend: Backend, name: &str) -> Fixture {
    fixture_with(backend, name, 4)
}

/// A runner with small batches, so a stream yields several.
pub fn sql() -> Sql {
    let mut o = SqlOptions::default();
    o.batch_rows = 4;
    Sql::new(o).unwrap()
}

/// The statement's rows as a table.
pub fn render(r: &Reader, q: &str) -> String {
    let a = sql().query(r, q).unwrap_or_else(|e| panic!("{q}: {e}"));
    table(&a.batches)
}

/// Batches as a table.
pub fn table(b: &[RecordBatch]) -> String {
    pretty_format_batches(b).unwrap().to_string()
}
