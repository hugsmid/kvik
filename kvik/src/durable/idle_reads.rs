//! With no consumer the `kvik-deliver` thread reads acknowledged batches back at a seal or the idle interval, never on
//! each emit (Q-1490). Timers are off and the idle interval is far away, so every read-back here is counted against
//! the one trigger the test makes: no count depends on how long the emits take.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::Writer;
use super::deliver::IDLE_READ_AT_OPEN;
use super::pause::{Count, Point};
use super::tests::wait;
use super::{Emitted, LOG_SKEW};
use crate::config::{LogConfig, StoreConfig};
use crate::env::{Env, ManualClock, MemFs};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::time::Timestamp;
use crate::types::{Intent, Reading, SeriesId, Value};

const SEAL: Duration = Duration::from_secs(86_400);

struct Rig {
    w: Arc<Writer>,
    id: SeriesId,
    dir: PathBuf,
    t: Timestamp,
    skew: Arc<AtomicU64>,
}

fn open(name: &str) -> Rig {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(MemFs::new());
    env.background_timers = false;
    let log = LogConfig {
        min_sync_interval: Duration::ZERO,
        seal_interval: SEAL,
        ..LogConfig::default()
    };
    let dir = PathBuf::from(format!("durable-unit/idle-reads/{name}"));
    let config = StoreConfig::new(&dir, "Etc/UTC")
        .create_if_missing(true)
        .env(env)
        .log(log);
    let skew = Arc::new(AtomicU64::new(0));
    LOG_SKEW.set(Some(skew.clone()));
    IDLE_READ_AT_OPEN.set(Some(Duration::from_secs(86_400)));
    let w = Writer::open(&config);
    IDLE_READ_AT_OPEN.set(None);
    LOG_SKEW.set(None);
    let w = w.unwrap();
    let spec = SeriesSpec::new(
        "a/b/c",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    );
    let id = w.define(&spec).unwrap();
    Rig {
        w,
        id,
        dir,
        t: clock.wall(),
        skew,
    }
}

fn emit(r: &Rig, secs: i64) {
    let t = Timestamp(r.t.0 + secs * 1_000_000_000);
    match r.w.emit(
        &[Reading::new(r.id, t, Value::F64(1.0))],
        Intent::Normal,
        true,
    ) {
        Ok(Emitted::Queued(q)) => drop(wait(q).unwrap()),
        Ok(Emitted::Ready(_)) => {}
        Err(e) => panic!("{e:?}"),
    }
}

fn sealed(r: &Rig) -> u64 {
    r.w.log().as_ref().unwrap().stats().sealed_segments
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn with_no_consumer_the_delivery_thread_reads_no_batch_back_on_any_of_50_emits() {
    let r = open("burst");
    let reads = Count::new(&r.dir, Point::DeliverRead);
    for i in 0..50 {
        emit(&r, i);
    }
    assert_eq!(reads.get(), 0, "read-backs for 50 emits");
    drop(reads);
    r.w.shutdown().unwrap();
}

#[test]
fn with_no_consumer_the_delivery_thread_reads_once_at_a_seal_and_not_on_each_emit_after_it() {
    let r = open("seal");
    emit(&r, -1);
    let reads = Count::new(&r.dir, Point::DeliverRead);
    r.skew.store(
        u64::try_from((SEAL + Duration::from_secs(1)).as_nanos()).unwrap(),
        Ordering::SeqCst,
    );
    // An emit steps the writer at the skewed time, past the segment's seal time.
    emit(&r, 0);
    until("the segment was never sealed", || sealed(&r) == 1);
    until("the seal was never read back", || reads.get() >= 1);
    for i in 1..=50 {
        emit(&r, i);
    }
    assert_eq!(sealed(&r), 1);
    assert_eq!(reads.get(), 1, "read-backs for one seal and 50 emits");
    drop(reads);
    r.w.shutdown().unwrap();
}
