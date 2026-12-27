//! What a consumer is told when the store turns read-only (`spec.md` §3 Write or sync failure, §4 Timers; Q-13321,
//! Q-13322).

mod common;

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use common::block_on;
use common::world::{World, drain, gauge, num, ready};
use kvik::{
    Aggregate, Condition, Consumer, ConsumerError, Delivery, DeliveryKind, Fault, Funnel, Gate,
    Health, Input, Level, Operator, Select, SeriesId, Start, Store, WriteError,
};
use kvik_log::fs::FaultOp;

const LONG: Duration = Duration::from_secs(20);

#[derive(Default)]
struct Woken(AtomicUsize);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl Woken {
    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    fn past(&self, n: usize) {
        let t = Instant::now();
        while self.count() <= n {
            assert!(t.elapsed() < LONG, "not woken");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn poll<F: Future>(f: std::pin::Pin<&mut F>, woken: &Arc<Woken>) -> Poll<F::Output> {
    f.poll(&mut Context::from_waker(&Waker::from(woken.clone())))
}

fn world(name: &str) -> (World, Store, SeriesId) {
    let w = World::quiet(&format!("faults-{name}"));
    let s = w.open();
    let id = block_on(s.define_series(gauge("plant/a/power"))).unwrap();
    (w, s, id)
}

fn consumer(s: &Store, name: &str, funnel: Funnel) -> Consumer {
    let c = block_on(s.consumer(name, Start::Now, Select::None)).unwrap();
    block_on(c.route(funnel)).unwrap();
    c
}

fn facts(id: SeriesId) -> Funnel {
    Funnel::facts(Select::Ids(vec![id]))
}

fn when(id: SeriesId, condition: Condition) -> Funnel {
    Funnel {
        series: Select::Ids(vec![id]),
        operator: None,
        condition: Some(condition),
    }
}

fn silence(id: SeriesId) -> Funnel {
    when(id, Condition::stale_for(Duration::from_secs(60)))
}

/// Has the sync of one more reading fail: of the segment in use, as `kvik-maint` may still be creating the next one,
/// whose sync would take the fault once the reading is acknowledged.
fn fail_the_log(w: &World, s: &Store, id: SeriesId) {
    let paths = w.fs.paths().into_iter();
    let in_use = paths.filter(|p| p.extension().is_some_and(|e| e == "open"));
    let in_use = in_use.min().unwrap();
    let name = in_use.file_name().unwrap().to_str().unwrap();
    w.fs.fail_nth(FaultOp::Sync, name, 0, std::io::ErrorKind::Other);
    block_on(s.emit(&[num(id, 1_000, 1.0)])).unwrap_err();
}

/// The fault `try_next` ends with; what health names.
fn ended(s: &Store, c: &mut Consumer) -> Fault {
    let Err(ConsumerError::Write(WriteError::ReadOnly(f))) = c.try_next() else {
        panic!("not ended");
    };
    let Health::ReadOnly { cause, .. } = s.health() else {
        panic!("not read-only");
    };
    assert_eq!(f.to_string(), cause.to_string());
    assert!(block_on(c.next()).is_none());
    f
}

fn is_trigger(d: &Delivery) -> bool {
    matches!(d.kind, DeliveryKind::Trigger(_))
}

#[test]
fn a_log_fault_wakes_every_waiting_consumer_and_ends_those_with_nothing_owed() {
    let (w, s, id) = world("log");
    let mut a = consumer(&s, "a", facts(id));
    let mut b = consumer(&s, "b", when(id, Condition::above(1e9)));
    block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
    drain(&mut a);
    drain(&mut b);
    let woken = [Arc::<Woken>::default(), Arc::default()];
    {
        let (mut na, mut nb) = (pin!(a.next()), pin!(b.next()));
        assert!(poll(na.as_mut(), &woken[0]).is_pending());
        assert!(poll(nb.as_mut(), &woken[1]).is_pending());
        fail_the_log(&w, &s, id);
        for f in &woken {
            f.past(0);
        }
        assert!(matches!(poll(na, &woken[0]), Poll::Ready(None)));
        assert!(matches!(poll(nb, &woken[1]), Poll::Ready(None)));
    }
    let faults = [ended(&s, &mut a), ended(&s, &mut b)];
    assert_eq!(faults[0].to_string(), faults[1].to_string());
    let Fault::SyncFailed { path } = &faults[0] else {
        panic!("{:?}", faults[0]);
    };
    assert!(path.to_string_lossy().contains("log"), "{path:?}");
    drop((a, b));
    block_on(s.shutdown()).unwrap_err();
}

#[test]
fn what_is_ready_at_a_log_fault_is_delivered_before_the_end() {
    let (w, s, id) = world("ready");
    let mut c = consumer(&s, "c", facts(id));
    for i in 0..3 {
        block_on(s.emit(&[num(id, i, 1.0)])).unwrap();
    }
    fail_the_log(&w, &s, id);
    for _ in 0..3 {
        assert!(block_on(c.next()).is_some());
    }
    ended(&s, &mut c);
    drop(c);
    block_on(s.shutdown()).unwrap_err();
}

#[test]
fn a_stale_for_trigger_still_owed_after_a_log_fault_is_delivered_before_the_end() {
    let (w, s, id) = world("owed");
    let mut c = consumer(&s, "c", silence(id));
    block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
    drain(&mut c);
    let woken = Arc::<Woken>::default();
    {
        let mut next = pin!(c.next());
        assert!(poll(next.as_mut(), &woken).is_pending());
        fail_the_log(&w, &s, id);
        // Woken by the fault, it waits on: the trigger is owed.
        woken.past(0);
        assert!(poll(next.as_mut(), &woken).is_pending());
        let n = woken.count();
        // Past the series' staleness limit and the minute, and so past the bound: woken with no call made.
        w.clock.advance(Duration::from_secs(3_600));
        woken.past(n);
        let Poll::Ready(Some(d)) = poll(next, &woken) else {
            panic!("the trigger was not delivered");
        };
        assert!(is_trigger(&d), "{d:?}");
    }
    // It fired: nothing more is owed, however soon after the fault.
    ended(&s, &mut c);
    drop(c);
    block_on(s.shutdown()).unwrap_err();
}

#[test]
fn confirming_after_a_log_fault_does_not_end_a_consumer_still_owed_a_trigger() {
    let (w, s, id) = world("confirm");
    let mut c = consumer(&s, "c", silence(id));
    block_on(c.route(facts(id))).unwrap();
    block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
    let got = ready(&mut c);
    w.clock.advance(Duration::from_secs(2));
    // The mark is not synced past the fact, so the confirmation's cursor write needs the log.
    fail_the_log(&w, &s, id);
    let _ = block_on(c.confirm(got[0].id));
    assert!(c.try_next().unwrap().is_none());
    w.clock.advance(Duration::from_secs(3_600));
    assert!(is_trigger(&c.try_next().unwrap().expect("the trigger")));
    ended(&s, &mut c);
    drop(c);
    block_on(s.shutdown()).unwrap_err();
}

#[test]
fn a_fact_ahead_of_now_that_takes_effect_after_a_log_fault_is_judged_before_the_end() {
    let (w, s, id) = world("ahead");
    let mut c = consumer(&s, "c", when(id, Condition::above(10.0)));
    // Within the tolerance of future times.
    let later = {
        let mut r = num(id, 0, 20.0);
        r.t = kvik::Timestamp(s.now().0 + 30_000_000_000);
        r
    };
    block_on(s.emit(&[later])).unwrap();
    drain(&mut c);
    fail_the_log(&w, &s, id);
    assert!(c.try_next().unwrap().is_none());
    w.clock.advance(Duration::from_secs(29));
    assert!(c.try_next().unwrap().is_none());
    w.clock.advance(Duration::from_secs(1));
    assert!(is_trigger(&c.try_next().unwrap().expect("the trigger")));
    ended(&s, &mut c);
    drop(c);
    block_on(s.shutdown()).unwrap_err();
}

#[test]
fn a_windowed_funnel_ends_only_once_its_window_has_emptied() {
    let (w, s, id) = world("window");
    let mut c = consumer(
        &s,
        "c",
        Funnel {
            operator: Some(Operator::rolling(Aggregate::Avg, Duration::from_secs(60))),
            ..when(id, Condition::above(1e9))
        },
    );
    block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
    drain(&mut c);
    fail_the_log(&w, &s, id);
    assert!(c.try_next().unwrap().is_none());
    w.clock.advance(Duration::from_secs(59));
    assert!(c.try_next().unwrap().is_none());
    w.clock.advance(Duration::from_secs(600));
    ended(&s, &mut c);
    drop(c);
    block_on(s.shutdown()).unwrap_err();
}

#[test]
fn a_window_gate_due_at_every_cadence_ends_its_consumer_once_its_window_and_hold_have_passed() {
    let (w, s, id) = world("gate");
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let hold = Duration::from_secs(120);
    let gate = Gate::levels(
        Input::window(id, Duration::from_secs(60), Aggregate::Avg),
        [Level::above(10.0).hold_down(hold)],
    );
    block_on(c.watch("g", gate)).unwrap();
    block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
    drain(&mut c);
    let woken = Arc::<Woken>::default();
    fail_the_log(&w, &s, id);
    let t = Instant::now();
    let mut waited = Duration::ZERO;
    // Its transitions are handed out as they come, the end after them.
    loop {
        assert!(t.elapsed() < LONG, "it never ended");
        match poll(pin!(c.next()), &woken) {
            Poll::Ready(None) => break,
            Poll::Ready(Some(_)) => {}
            Poll::Pending => {
                w.clock.advance(Duration::from_secs(10));
                waited += Duration::from_secs(10);
            }
        }
    }
    assert!(waited >= hold + Duration::from_secs(60), "{waited:?}");
    ended(&s, &mut c);
    drop(c);
    block_on(s.shutdown()).unwrap_err();
}

#[test]
fn a_cursor_fault_wakes_every_consumer_and_ends_them_alike() {
    let (w, s, id) = world("cursor");
    let mut a = consumer(&s, "a", facts(id));
    let mut b = consumer(&s, "b", silence(id));
    block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
    let got = ready(&mut a);
    drain(&mut b);
    w.clock.advance(Duration::from_secs(2));
    let woken = Arc::<Woken>::default();
    {
        let mut next = pin!(b.next());
        assert!(poll(next.as_mut(), &woken).is_pending());
        w.fs.fail_nth(FaultOp::Sync, "cursors", 0, std::io::ErrorKind::Other);
        block_on(a.confirm(got[0].id)).unwrap_err();
        assert_eq!(woken.count(), 1, "woken before the confirmation returned");
        // A trigger is owed, and not delivered: Q-13322.
        assert!(matches!(poll(next, &woken), Poll::Ready(None)));
    }
    let faults = [ended(&s, &mut a), ended(&s, &mut b)];
    assert_eq!(faults[0].to_string(), faults[1].to_string());
    drop((a, b));
    block_on(s.shutdown()).unwrap_err();
}

#[test]
fn a_registry_file_fault_gives_the_same_answer() {
    let (w, s, id) = world("registry");
    let mut a = consumer(&s, "a", facts(id));
    let mut b = consumer(&s, "b", silence(id));
    block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
    drain(&mut a);
    drain(&mut b);
    let woken = [Arc::<Woken>::default(), Arc::default()];
    let d = block_on(s.consumer("d", Start::Now, Select::None)).unwrap();
    {
        let (mut na, mut nb) = (pin!(a.next()), pin!(b.next()));
        assert!(poll(na.as_mut(), &woken[0]).is_pending());
        assert!(poll(nb.as_mut(), &woken[1]).is_pending());
        w.fs.fail_nth(FaultOp::Sync, "/registry/", 0, std::io::ErrorKind::Other);
        block_on(d.route(facts(id))).unwrap_err();
        for f in &woken {
            f.past(0);
        }
        assert!(matches!(poll(na, &woken[0]), Poll::Ready(None)));
        assert!(poll(nb.as_mut(), &woken[1]).is_pending());
        w.clock.advance(Duration::from_secs(3_600));
        assert!(matches!(poll(nb, &woken[1]), Poll::Ready(Some(_))));
    }
    let faults = [ended(&s, &mut a), ended(&s, &mut b)];
    assert_eq!(faults[0].to_string(), faults[1].to_string());
    drop((a, b, d));
    block_on(s.shutdown()).unwrap_err();
}
