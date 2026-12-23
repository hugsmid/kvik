use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use super::super::intake::Catch;
use super::super::{Rec, before};
use super::*;
use crate::consume::{DeliveryKind, Funnel, Select, Start};
use crate::durable::pause::{Count, Gate, Point};
use crate::env::ManualClock;
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::time::Timestamp;
use crate::types::{Reading, SeriesId, Value};
use crate::{Consumer, Store, StoreConfig};

const T0: i64 = 1_767_225_600_000_000_000;
const S: i64 = 1_000_000_000;
const LONG: Duration = Duration::from_secs(20);
/// Records the deliverer keeps, a quarter of them for a read.
const RECORDS: usize = 40;
const QUEUE: usize = 4;

struct Unpark(std::thread::Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::park();
    }
}

fn on_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(f()));
    rx
}

struct Rig {
    s: Store,
    dir: PathBuf,
}

impl Rig {
    /// A store of two series whose timers run only when it is called.
    fn new(name: &str) -> Rig {
        let mut env = Env::test(ManualClock::new(Timestamp(T0 + 86_400 * S)));
        env.background_timers = false;
        env.delivery_records = Some(RECORDS);
        let dir = PathBuf::from(format!("catch-read/{name}"));
        let mut c = StoreConfig::new(&dir, "Etc/UTC")
            .create_if_missing(true)
            .env(env);
        c.log.min_sync_interval = Duration::ZERO;
        c.limits.consumer_queue = QUEUE;
        let s = block_on(Store::open(c)).unwrap();
        for name in ["a/b/one", "a/b/two"] {
            let value = ValueType::F64;
            let spec = SeriesSpec::new(name, Kind::Gauge { value }, "W");
            block_on(s.define_series(spec)).unwrap();
        }
        Rig { s, dir }
    }

    fn consumer(&self, name: &str, series: u32) -> Consumer {
        let c = block_on(self.s.consumer(name, Start::Now, Select::None)).unwrap();
        block_on(c.route(Funnel::facts(Select::Ids(vec![SeriesId(series)])))).unwrap();
        c
    }

    fn emit(&self, series: u32, ks: std::ops::Range<i64>) {
        let one = |k| Reading::new(SeriesId(series), Timestamp(T0 + k * S), Value::F64(0.0));
        let all: Vec<Reading> = ks.map(one).collect();
        for some in all.chunks(10) {
            block_on(self.s.emit(some)).unwrap();
        }
    }

    fn hub(&self) -> Arc<Hub> {
        self.s.writer().unwrap().hub.clone().unwrap()
    }

    fn reads(&self) -> u64 {
        self.hub().run_quiet(|d, _| d.slow.get())
    }
}

/// The next delivery ready, confirmed: a fact by the number it was emitted with.
fn next_ready(c: &mut Consumer) -> Option<Option<i64>> {
    let d = c.try_next().unwrap()?;
    block_on(c.confirm(d.id)).unwrap();
    let DeliveryKind::Fact(f) = &d.kind else {
        return Some(None);
    };
    Some(Some((f.t.0 - T0) / S))
}

fn one(c: &mut Consumer) -> Option<i64> {
    next_ready(c).flatten()
}

/// Every fact ready.
fn drain(c: &mut Consumer) -> Vec<i64> {
    std::iter::from_fn(|| next_ready(c)).flatten().collect()
}

/// The best of a few calls: a loaded machine delays some, a call that waits for the read delays all.
fn best<T>(mut f: impl FnMut() -> T) -> Duration {
    let one = |_| {
        let t = Instant::now();
        let _ = f();
        t.elapsed()
    };
    (0..5).map(one).min().unwrap()
}

#[test]
fn with_a_catch_up_read_held_another_consumer_polls_and_confirms() {
    let r = Rig::new("another");
    let mut far = r.consumer("far", 1);
    r.emit(1, 0..200);
    let mut live = r.consumer("live", 2);
    assert_eq!(drain(&mut live), []);
    let gate = Gate::new(&r.dir, Point::CatchUpRead);
    let caught = on_thread(move || drain(&mut far));
    gate.reached();
    let s = r.s.clone();
    let asked = on_thread(move || {
        let reading = |k| Reading::new(SeriesId(2), Timestamp(T0 + k * S), Value::F64(0.0));
        block_on(s.emit(&[reading(0)])).unwrap();
        let got = drain(&mut live);
        let mut k = 0;
        let calls = [
            (
                "try_emit",
                best(|| {
                    k += 1;
                    s.try_emit(&[reading(k)]).unwrap()
                }),
            ),
            ("health", best(|| s.health())),
            ("stats", best(|| s.stats())),
            ("try_next", best(|| live.try_next().unwrap())),
        ];
        (got, calls)
    });
    let (got, calls) = asked
        .recv_timeout(LONG)
        .expect("a call waited for the read");
    assert!(caught.try_recv().is_err(), "the read was not held");
    assert_eq!(got, [0]);
    for (call, took) in calls {
        assert!(took < Duration::from_millis(10), "{call} took {took:?}");
    }
    gate.release();
    let all: Vec<i64> = (0..200).collect();
    assert_eq!(caught.recv_timeout(LONG).unwrap(), all);
    block_on(r.s.shutdown()).unwrap();
}

#[test]
fn a_rewrite_during_a_catch_up_read_discards_it() {
    let r = Rig::new("rewrite");
    let mut c = r.consumer("c", 1);
    r.emit(1, 0..200);
    let gate = Gate::new(&r.dir, Point::CatchUpRead);
    let held = Arc::new(AtomicBool::new(false));
    let last = held.clone();
    let caught = on_thread(move || {
        let mut got = Vec::new();
        while !last.load(Ordering::SeqCst) {
            got.extend(one(&mut c));
        }
        (c, got)
    });
    gate.reached();
    held.store(true, Ordering::SeqCst);
    let reads = r.reads();
    r.hub().run_quiet(|d, _| d.void(before(d.head)));
    gate.release();
    let (mut c, mut got) = caught.recv_timeout(LONG).unwrap();
    assert_eq!(r.reads() - reads, 2, "read again after the rewrite");
    // Past the bound, so that all of it is read from the log, which holds what the deliverer dropped.
    r.emit(1, 200..300);
    got.extend(drain(&mut c));
    assert_eq!(got, (0..300).collect::<Vec<_>>());
    drop(c);
    block_on(r.s.shutdown()).unwrap();
}

#[test]
fn facts_committed_during_a_catch_up_read_come_once_in_order() {
    let r = Rig::new("committed");
    let mut c = r.consumer("c", 1);
    r.emit(1, 0..60);
    let gate = Gate::new(&r.dir, Point::CatchUpRead);
    let caught = on_thread(move || {
        let got = drain(&mut c);
        (c, got)
    });
    gate.reached();
    r.emit(1, 60..90);
    gate.release();
    let (mut c, mut got) = caught.recv_timeout(LONG).unwrap();
    r.emit(1, 90..95);
    got.extend(drain(&mut c));
    assert_eq!(got, (0..95).collect::<Vec<_>>());
    drop(c);
    block_on(r.s.shutdown()).unwrap();
}

#[test]
fn what_a_read_met_above_the_last_position_taken_is_not_used() {
    let r = Rig::new("head");
    let c = r.consumer("c", 1);
    r.emit(1, 0..100);
    let hub = r.hub();
    let mut job = hub.run(|d, c| {
        d.pump(c);
        d.read_job(LogPos::default(), d.head, false)
    });
    let head = LogPos {
        sequence: job.end.sequence - 50,
        ..job.end
    };
    job.head = head;
    let (side, last) = hub.read_back(job, |d, read, _| {
        let (facts, after) = read.got.unwrap();
        assert!(facts.iter().any(|(f, ..)| f.position > head));
        match d.install(&read.job, facts, after) {
            Catch::Side(s) => s,
            _ => panic!("not beside the records kept"),
        }
    });
    assert_eq!(last, head);
    let facts = side.iter().filter(|(_, r)| matches!(r, Rec::Fact(_)));
    assert_eq!(facts.map(|(p, _)| *p).max(), Some(head));
    drop(c);
    block_on(r.s.shutdown()).unwrap();
}

/// Two consumers far behind never hold two reads at once (Q-12516).
#[test]
fn one_catch_up_read_is_made_at_a_time() {
    let r = Rig::new("one");
    let [mut a, mut b] = ["a", "b"].map(|n| r.consumer(n, 1));
    r.emit(1, 0..200);
    let gate = Gate::new(&r.dir, Point::CatchUpRead);
    let first = on_thread(move || drain(&mut a));
    gate.reached();
    let second = on_thread(move || drain(&mut b));
    let early = second.recv_timeout(Duration::from_millis(500));
    gate.release();
    assert!(early.is_err(), "it read beside the other");
    for got in [first, second] {
        let got = got.recv_timeout(LONG).unwrap();
        assert_eq!(got, (0..200).collect::<Vec<_>>());
    }
    block_on(r.s.shutdown()).unwrap();
}

#[test]
fn a_consumer_waiting_after_a_failed_read_reads_again_once_a_second_however_often_batches_commit() {
    let r = Rig::new("paced");
    let c = r.consumer("c", 1);
    r.emit(1, 0..200);
    // Taken again it starts with a read.
    drop(c);
    let mut c = r.consumer("c", 1);
    let t = Instant::now();
    // As if a read had failed.
    r.hub()
        .run_quiet(|d, _| d.consumers.get_mut("c").unwrap().read_failed = Some(Instant::now()));
    let count = Count::new(&r.dir, Point::CatchUpRead);
    let next = on_thread(move || {
        block_on(c.next()).unwrap();
        t.elapsed()
    });
    let mut k = 200;
    while t.elapsed() < Duration::from_millis(700) {
        r.emit(1, k..k + 1);
        k += 1;
    }
    assert_eq!(count.get(), 0);
    let took = next.recv_timeout(LONG).unwrap();
    assert!(took >= RETRY, "{took:?}");
    block_on(r.s.shutdown()).unwrap();
}
