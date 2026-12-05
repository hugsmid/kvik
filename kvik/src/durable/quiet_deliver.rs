//! The `kvik-deliver` thread with no consumer known (Q-3270): D-1, it wakes for seals, a consumer taken and its
//! timer, never for a commit; D-2, a consumer taken sees every batch acknowledged after the take, once. Timers are off
//! and the idle read a day away unless a test says otherwise, so a missed signal shows as a hang, not a late wake.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::deliver::{Hub, IDLE_READ_AT_OPEN};
use super::pause::{Count, Point};
use super::tests::wait;
use super::{Emitted, LOG_SKEW, Writer};
use crate::config::{LogConfig, StoreConfig};
use crate::consume::{DeliveryKind, Funnel, Select, Start};
use crate::env::{Env, ManualClock, MemFs};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::time::Timestamp;
use crate::types::{Intent, Outcome, Reading, SeriesId, Value};

const SEAL: Duration = Duration::from_secs(86_400);
const DAY: Duration = Duration::from_secs(86_400);

struct Rig {
    w: Arc<Writer>,
    hub: Weak<Hub>,
    id: SeriesId,
    dir: PathBuf,
    t: Timestamp,
    next: i64,
    skew: Arc<AtomicU64>,
}

fn open(name: &str, timers: bool, idle_read: Duration) -> Rig {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(MemFs::new());
    env.background_timers = timers;
    let log = LogConfig {
        min_sync_interval: Duration::ZERO,
        seal_interval: SEAL,
        // The smallest segment allowed: an open or seal zero-fills one, most of a D-2 case's time.
        segment_size: 16 << 20,
        ..LogConfig::default()
    };
    let dir = PathBuf::from(format!("durable-unit/quiet-deliver/{name}"));
    let config = StoreConfig::new(&dir, "Etc/UTC")
        .create_if_missing(true)
        .env(env)
        .log(log);
    let skew = Arc::new(AtomicU64::new(0));
    LOG_SKEW.set(Some(skew.clone()));
    IDLE_READ_AT_OPEN.set(Some(idle_read));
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
    let hub = Arc::downgrade(w.hub.as_ref().unwrap());
    Rig {
        w,
        hub,
        id,
        dir,
        t: clock.wall(),
        next: 0,
        skew,
    }
}

impl Rig {
    /// One acknowledged single-reading emit: its position, or `None` if the store refused it.
    fn commit(&mut self) -> Option<u64> {
        self.next += 1;
        let t = Timestamp(self.t.0 + self.next * 1_000_000);
        let ack = match self.w.emit(
            &[Reading::new(self.id, t, Value::F64(1.0))],
            Intent::Normal,
            true,
        ) {
            Ok(Emitted::Queued(q)) => wait(q).ok()?,
            Ok(Emitted::Ready(a)) => a,
            Err(_) => return None,
        };
        match ack.outcomes[0] {
            Outcome::Recorded { position, .. } => Some(position.sequence),
            ref o => panic!("{o:?}"),
        }
    }

    /// Moves the writer's clock past the open segment's seal time; the next commit seals it.
    fn seal_due(&self) {
        let step = u64::try_from((SEAL + Duration::from_secs(1)).as_nanos()).unwrap();
        self.skew.fetch_add(step, Ordering::SeqCst);
    }

    fn sealed(&self) -> u64 {
        self.w.log().as_ref().unwrap().stats().sealed_segments
    }

    fn try_take(&self) -> Result<(), crate::backend::Error> {
        self.w.take_consumer("c", Start::Now, &Select::None)?;
        self.w.route("c", &Funnel::facts(Select::All)).map(|_| ())
    }

    fn notified(&self) -> u64 {
        self.hub.upgrade().unwrap().signal_notified()
    }

    /// Shuts the store down and waits for the `kvik-deliver` thread to end: it holds the hub until then.
    fn shutdown_and_join(self, within: Duration) {
        let _ = self.w.shutdown();
        until("the delivery thread never stopped", within, || {
            self.hub.strong_count() == 1
        });
    }
}

fn until(what: &str, within: Duration, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Waits until nothing reaches the delivery thread's loop for `quiet`.
fn settle(rounds: &Count, quiet: Duration) {
    let mut last = rounds.get();
    loop {
        std::thread::sleep(quiet);
        let now = rounds.get();
        if now == last {
            return;
        }
        last = now;
    }
}

#[test]
fn d1_with_no_consumer_the_delivery_thread_wakes_for_none_of_1000_commits() {
    let mut r = open("thousand", false, DAY);
    let rounds = Count::new(&r.dir, Point::DeliverThread);
    let before = r.w.log().as_ref().unwrap().watch().wakes();
    for _ in 0..1000 {
        r.commit().unwrap();
    }
    settle(&rounds, Duration::from_millis(100));
    let after = r.w.log().as_ref().unwrap().watch().wakes();
    assert_eq!(rounds.get(), 0, "delivery thread rounds for 1000 commits");
    assert_eq!(r.notified(), 0);
    assert_eq!(after.changed - before.changed, 0, "change wakes");
    drop(rounds);
    r.shutdown_and_join(Duration::from_secs(5));
}

#[test]
fn d1_with_no_consumer_the_delivery_thread_wakes_once_for_each_seal_and_not_for_the_commits_between()
 {
    let mut r = open("seals", false, DAY);
    r.commit().unwrap();
    let rounds = Count::new(&r.dir, Point::DeliverThread);
    for s in 1..=3 {
        r.seal_due();
        r.commit().unwrap();
        until(
            "the segment was never sealed",
            Duration::from_secs(30),
            || r.sealed() == s,
        );
        until(
            "the seal never woke the thread",
            Duration::from_secs(30),
            || rounds.get() == s,
        );
        for _ in 0..50 {
            r.commit().unwrap();
        }
        settle(&rounds, Duration::from_millis(100));
        assert_eq!(
            rounds.get(),
            s,
            "rounds after {s} seals and {} commits",
            51 * s
        );
    }
    drop(rounds);
    r.shutdown_and_join(Duration::from_secs(5));
}

#[test]
fn d1_a_consumer_taken_signals_the_waiting_delivery_thread_before_the_take_returns() {
    let mut r = open("take", false, DAY);
    r.commit().unwrap();
    let rounds = Count::new(&r.dir, Point::DeliverThread);
    settle(&rounds, Duration::from_millis(100));
    assert_eq!(r.notified(), 0);
    r.w.take_consumer("c", Start::Now, &Select::None).unwrap();
    assert_eq!(r.notified(), 1, "notified by the take");
    until(
        "the take never woke the thread",
        Duration::from_secs(5),
        || rounds.get() >= 1,
    );
    drop(rounds);
    r.shutdown_and_join(Duration::from_secs(5));
}

#[test]
fn d1_with_timers_on_the_delivery_thread_wakes_at_most_once_a_second_whatever_the_commit_rate() {
    let mut r = open("timer", true, Duration::from_secs(1));
    let rounds = Count::new(&r.dir, Point::DeliverThread);
    let start = Instant::now();
    for _ in 0..200 {
        r.commit().unwrap();
    }
    let secs = start.elapsed().as_secs() + 1;
    assert!(
        rounds.get() <= secs,
        "{} rounds in under {secs} s of 200 commits",
        rounds.get()
    );
    drop(rounds);
    r.shutdown_and_join(Duration::from_secs(5));
}

#[test]
fn shutdown_stops_the_idle_delivery_thread_at_once() {
    let mut r = open("shutdown", false, DAY);
    r.commit().unwrap();
    r.shutdown_and_join(Duration::from_secs(2));
}

#[test]
fn dropping_the_store_stops_the_idle_delivery_thread_at_once() {
    let mut r = open("drop", false, DAY);
    r.commit().unwrap();
    let hub = r.hub.clone();
    drop(r);
    until(
        "the delivery thread never stopped",
        Duration::from_secs(2),
        || hub.strong_count() == 0,
    );
}

#[test]
fn a_cursor_fault_wakes_the_idle_delivery_thread() {
    let mut r = open("fault", false, DAY);
    r.commit().unwrap();
    let rounds = Count::new(&r.dir, Point::DeliverThread);
    settle(&rounds, Duration::from_millis(100));
    r.hub
        .upgrade()
        .unwrap()
        .failed(&std::io::Error::other("injected"));
    until(
        "the fault never woke the thread",
        Duration::from_secs(5),
        || rounds.get() == 1,
    );
    drop(rounds);
    r.shutdown_and_join(Duration::from_secs(2));
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Commit,
    Take,
    /// A take on another thread while this one commits.
    TakeDuringCommit,
    Seal,
    Fault,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        6 => Just(Op::Commit),
        1 => Just(Op::Take),
        1 => Just(Op::TakeDuringCommit),
        1 => Just(Op::Seal),
        1 => Just(Op::Fault),
    ]
}

fn delivered(w: &Writer, into: &mut Vec<u64>) -> bool {
    loop {
        match w.poll_delivery("c", None) {
            Ok(Some(d)) => match d.kind {
                DeliveryKind::Fact(_) => into.push(d.position.sequence),
                k => panic!("{k:?}"),
            },
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
}

/// Aborts the process, naming the case, if `d2` has not returned within `within`: a blocking call that never returns
/// fails the run loudly instead of holding it until the job is cancelled.
struct Watchdog(Option<mpsc::Sender<()>>);

impl Watchdog {
    fn arm(name: &str, ops: &[Op], within: Duration) -> Watchdog {
        let (tx, rx) = mpsc::channel::<()>();
        let what = format!("D-2 case {name} {ops:?} still running after {within:?}");
        std::thread::spawn(move || {
            if rx.recv_timeout(within) == Err(mpsc::RecvTimeoutError::Timeout) {
                eprintln!("{what}");
                std::process::abort();
            }
        });
        Watchdog(Some(tx))
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        drop(self.0.take());
    }
}

/// D-2 on one history: every batch acknowledged after the take returned is delivered, once, and nothing acknowledged
/// before the take began is. The deliverer must take every such batch with no call from the consumer (no poll pumps
/// before it has), so the property checks the `kvik-deliver` thread's own wake on progress (Q-3270).
fn d2(ops: &[Op], name: &str) {
    let _watchdog = Watchdog::arm(name, ops, Duration::from_secs(120));
    let mut r = open(name, false, DAY);
    // Acknowledged batches, each with whether the take had begun and whether it had returned when it was.
    let mut acked: Vec<(u64, bool, bool)> = Vec::new();
    let (mut began, mut taken, mut faulted) = (false, false, false);
    for op in ops {
        match op {
            Op::Commit => {
                if let Some(p) = r.commit() {
                    acked.push((p, began, taken));
                }
            }
            Op::Seal => {
                r.seal_due();
                if let Some(p) = r.commit() {
                    acked.push((p, began, taken));
                }
            }
            Op::Take if !began => {
                began = true;
                taken = r.try_take().is_ok();
                assert!(taken || faulted, "a take refused with no fault");
            }
            Op::TakeDuringCommit if !began => {
                began = true;
                let w = r.w.clone();
                let taker = std::thread::spawn(move || {
                    w.take_consumer("c", Start::Now, &Select::None)?;
                    w.route("c", &Funnel::facts(Select::All)).map(|_| ())
                });
                if let Some(p) = r.commit() {
                    acked.push((p, true, false));
                }
                taken = taker.join().unwrap().is_ok();
                assert!(taken || faulted, "a take refused with no fault");
            }
            Op::Take | Op::TakeDuringCommit => {}
            Op::Fault => {
                faulted = true;
                r.hub
                    .upgrade()
                    .unwrap()
                    .failed(&std::io::Error::other("injected"));
            }
        }
    }
    if taken && !faulted {
        let must: BTreeSet<u64> = acked.iter().filter(|a| a.2).map(|a| a.0).collect();
        let may: BTreeSet<u64> = acked.iter().filter(|a| a.1).map(|a| a.0).collect();
        let last = must.last().copied().unwrap_or(0);
        until(
            "the delivery thread never took a batch acknowledged after the take",
            Duration::from_secs(10),
            || r.hub.upgrade().unwrap().hold().head().sequence >= last,
        );
        let mut got = Vec::new();
        until(
            "a batch acknowledged after the take was never delivered",
            Duration::from_secs(10),
            || {
                assert!(delivered(&r.w, &mut got), "delivery refused");
                must.iter().all(|p| got.contains(p))
            },
        );
        let unique: BTreeSet<u64> = got.iter().copied().collect();
        assert_eq!(unique.len(), got.len(), "delivered twice: {got:?}");
        assert!(
            unique.is_subset(&may),
            "delivered {got:?}, acknowledged after the take began {may:?}"
        );
    }
    r.shutdown_and_join(Duration::from_secs(5));
}

/// An eighth of `PROPTEST_CASES`, at most 1,000: the deep job's 30-minute limit. Set on an explicit runner, since the
/// `proptest!` macro lets `PROPTEST_CASES` override its config (Q-3480).
fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(16, |n: u32| (n / 8).clamp(8, 1_000))
}

#[test]
fn d2_a_consumer_taken_sees_every_batch_acknowledged_after_the_take_once() {
    let mut runner = TestRunner::new(ProptestConfig {
        cases: cases(),
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    let case = AtomicU64::new(0);
    let run = runner.run(&proptest::collection::vec(op(), 1..16), |ops| {
        d2(
            &ops,
            &format!("d2-{}", case.fetch_add(1, Ordering::Relaxed)),
        );
        Ok(())
    });
    if let Err(e) = run {
        panic!("{e}");
    }
}

#[test]
fn d2_a_take_with_no_commit_before_it_still_sees_the_batches_after_it() {
    d2(&[Op::Take, Op::Commit, Op::Commit], "d2-take-first");
}

#[test]
fn d2_a_take_after_a_seal_sees_the_batches_after_it() {
    d2(
        &[
            Op::Commit,
            Op::Seal,
            Op::Take,
            Op::Commit,
            Op::Seal,
            Op::Commit,
        ],
        "d2-seal",
    );
}
