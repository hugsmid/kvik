//! A cursor file on a disk that does not answer (`spec.md` §4 Consumer state): what still answers, what waits, and
//! what is written once it does (Q-13316, Q-13318, Q-13320).

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use common::block_on;
use common::world::{World, gauge, num, ready};
use kvik::{
    Condition, Consumer, Delivery, DeliveryKind, Funnel, Health, Select, SeriesId, Start, Store,
};
use kvik_log::fs::FaultOp;

const LONG: Duration = Duration::from_secs(20);

/// Stops one sync of a cursor file, after `skip` others, until released or dropped.
struct Held {
    entered: mpsc::Receiver<()>,
    release: Option<mpsc::Sender<()>>,
    syncs: Arc<AtomicUsize>,
}

fn hold(w: &World, part: &'static str, skip: usize) -> Held {
    let (entered_tx, entered) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let (entered_tx, release_rx) = (Mutex::new(entered_tx), Mutex::new(release_rx));
    let syncs = Arc::new(AtomicUsize::new(0));
    let n = syncs.clone();
    w.fs.set_sync_hook(Some(Arc::new(move |p: &Path| {
        let p = p.to_string_lossy().replace('\\', "/");
        if p.contains(part) && n.fetch_add(1, Ordering::SeqCst) == skip {
            entered_tx.lock().unwrap().send(()).unwrap();
            let _ = release_rx.lock().unwrap().recv();
        }
    })));
    Held {
        entered,
        release: Some(release),
        syncs,
    }
}

impl Held {
    fn reached(&self) {
        self.entered
            .recv_timeout(LONG)
            .expect("no cursor file was synced");
    }

    fn release(&mut self) {
        self.release = None;
    }
}

fn on_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(f()));
    rx
}

/// Consumer `name` taking every reading of `id`.
fn facts(s: &Store, name: &str, id: SeriesId) -> Consumer {
    let c = block_on(s.consumer(name, Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![id])))).unwrap();
    c
}

/// A store whose own timers do not run, so that only the calls below write cursor files, but for a pass after a commit.
fn world(name: &str) -> (World, Store, SeriesId) {
    let w = World::quiet(name);
    let s = w.open();
    let id = block_on(s.define_series(gauge("plant/a/power"))).unwrap();
    (w, s, id)
}

fn emit(s: &Store, id: SeriesId, i: i64) {
    block_on(s.emit(&[num(id, i, i as f64)])).unwrap();
}

/// Confirms on a thread, which gives the consumer back.
fn confirm(c: Consumer, d: &Delivery) -> mpsc::Receiver<Consumer> {
    let id = d.id;
    on_thread(move || {
        block_on(c.confirm(id)).unwrap();
        c
    })
}

/// The best of a few calls: a loaded machine delays some, a call that waits for the disk delays all.
fn best<T>(mut f: impl FnMut() -> T) -> Duration {
    let one = |_| {
        let t = Instant::now();
        let _ = f();
        t.elapsed()
    };
    (0..5).map(one).min().unwrap()
}

fn cursor_reason(h: &Health) -> Option<String> {
    let Health::Degraded { reasons } = h else {
        return None;
    };
    let mut named = reasons.iter().filter(|r| r.needs_attention());
    named
        .find(|r| r.to_string().contains("cursor file of c"))
        .map(ToString::to_string)
}

#[test]
fn with_a_cursor_sync_held_try_emit_health_and_stats_answer_within_10_ms() {
    let (w, s, id) = world("answers");
    let mut c = facts(&s, "c", id);
    let own = block_on(s.define_series(gauge("plant/b/power"))).unwrap();
    let other = block_on(s.consumer("d", Start::Now, Select::Ids(vec![own]))).unwrap();
    emit(&s, id, 0);
    let d = ready(&mut c).remove(0);
    w.clock.advance(Duration::from_secs(2));
    let mut held = hold(&w, "/cursors/", 0);
    let confirmed = confirm(c, &d);
    held.reached();
    let s2 = s.clone();
    let asked = on_thread(move || {
        let mut i = 10;
        let mut next = |id| {
            i += 1;
            num(id, i, 1.0)
        };
        let calls = [
            ("try_emit", best(|| s2.try_emit(&[next(id)]).unwrap())),
            (
                "consumer.try_emit",
                best(|| other.try_emit(&[next(own)]).unwrap()),
            ),
            ("health", best(|| s2.health())),
            ("stats", best(|| s2.stats())),
            ("consumer_stats", best(|| s2.consumer_stats("c").unwrap())),
        ];
        (calls, other)
    });
    let (calls, other) = asked
        .recv_timeout(LONG)
        .expect("a call waited for the cursor file");
    assert!(confirmed.try_recv().is_err(), "the sync was not held");
    for (call, took) in calls {
        assert!(took < Duration::from_millis(10), "{call} took {took:?}");
    }
    held.release();
    drop((confirmed.recv_timeout(LONG).unwrap(), other));
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_hung_cursor_disk_is_named_in_health_until_it_answers() {
    let (w, s, id) = world("named");
    let mut c = facts(&s, "c", id);
    emit(&s, id, 0);
    let d = ready(&mut c).remove(0);
    w.clock.advance(Duration::from_secs(2));
    let mut held = hold(&w, "/cursors/", 0);
    let confirmed = confirm(c, &d);
    held.reached();
    let t = Instant::now();
    let named = loop {
        let h = s.health();
        if let Some(r) = cursor_reason(&h) {
            break r;
        }
        assert!(t.elapsed() < LONG, "{h:?}");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(named.contains("for 1 s"), "{named}");
    held.release();
    let c = confirmed.recv_timeout(LONG).unwrap();
    assert_eq!(cursor_reason(&s.health()), None);
    drop(c);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn another_consumer_polls_and_confirms_while_one_cursor_sync_is_held() {
    let (w, s, id) = world("another");
    let mut c = facts(&s, "c", id);
    let mut o = facts(&s, "d", id);
    emit(&s, id, 0);
    let d = ready(&mut c).remove(0);
    ready(&mut o);
    w.clock.advance(Duration::from_secs(2));
    let mut held = hold(&w, "/cursors/c.cur", 0);
    let confirmed = confirm(c, &d);
    held.reached();
    let s2 = s.clone();
    let done = on_thread(move || {
        emit(&s2, id, 1);
        let d = ready(&mut o).remove(0);
        block_on(o.confirm(d.id)).unwrap();
        (o, d.position)
    });
    let (o, position) = done.recv_timeout(LONG).expect("it waited for the other");
    assert!(confirmed.try_recv().is_err(), "the sync was not held");
    assert_eq!(s.consumer_stats("d").unwrap().cursor, position);
    held.release();
    drop((confirmed.recv_timeout(LONG).unwrap(), o));
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_confirmation_made_while_the_file_is_written_is_written_next() {
    let (mut w, s, id) = world("next");
    let mut c = facts(&s, "c", id);
    emit(&s, id, 0);
    emit(&s, id, 1);
    let got = ready(&mut c);
    w.clock.advance(Duration::from_secs(2));
    let mut held = hold(&w, "/cursors/", 0);
    let c = Arc::new(c);
    let (c2, first) = (c.clone(), got[0].id);
    let confirmed = on_thread(move || block_on(c2.confirm(first)).unwrap());
    held.reached();
    let (c2, last) = (c.clone(), got[1].id);
    let second = on_thread(move || block_on(c2.confirm(last)).unwrap());
    // As within a second of a write, it is answered unwritten (Q-13320).
    second
        .recv_timeout(LONG)
        .expect("a timed confirmation waited for the write");
    assert!(confirmed.try_recv().is_err(), "the sync was not held");
    held.release();
    confirmed.recv_timeout(LONG).unwrap();
    w.clock.advance(Duration::from_secs(2));
    s.tick().unwrap();
    let c = Arc::into_inner(c).expect("the threads are done with it");
    w.crash(s, vec![c], true);
    let s = w.open();
    assert_eq!(s.consumer_stats("c").unwrap().cursor, got[1].position);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_latch_confirmation_returns_only_after_a_sync_that_covers_it() {
    let (mut w, s, id) = world("latch");
    let mut c = facts(&s, "c", id);
    let above = Funnel {
        series: Select::Ids(vec![id]),
        operator: None,
        condition: Some(Condition::above(10.0)),
    };
    block_on(c.route(above)).unwrap();
    emit(&s, id, 0);
    w.clock.advance(Duration::from_secs(20));
    emit(&s, id, 20);
    let got = ready(&mut c);
    let trigger = got.last().unwrap().clone();
    assert!(matches!(trigger.kind, DeliveryKind::Trigger(_)), "{got:?}");
    w.clock.advance(Duration::from_secs(2));
    let mut held = hold(&w, "/cursors/", 0);
    let c = Arc::new(c);
    let (c2, first) = (c.clone(), got[0].id);
    let timed = on_thread(move || block_on(c2.confirm(first)).unwrap());
    held.reached();
    let syncs = held.syncs.clone();
    let c2 = c.clone();
    let latched = on_thread(move || {
        block_on(c2.confirm(trigger.id)).unwrap();
        syncs.load(Ordering::SeqCst)
    });
    let early = latched.recv_timeout(Duration::from_millis(200));
    held.release();
    assert!(
        early.is_err(),
        "it returned with only the older state on its way"
    );
    assert_eq!(latched.recv_timeout(LONG).unwrap(), 2);
    timed.recv_timeout(LONG).unwrap();
    let c = Arc::into_inner(c).expect("the threads are done with it");
    w.crash(s, vec![c], true);
    let s = w.open();
    assert_eq!(s.consumer_stats("c").unwrap().cursor, trigger.position);
    block_on(s.shutdown()).unwrap();
}

/// The failures are met by the first read and two retries, so the retries' pace shows in how long the facts take.
#[test]
fn a_failed_catch_up_read_is_retried_on_an_idle_store() {
    let (w, s, id) = world("retried");
    let c = facts(&s, "c", id);
    for i in 0..3 {
        emit(&s, id, i);
    }
    block_on(s.shutdown()).unwrap();
    drop((c, s));
    let s = w.open();
    // Behind at the open: its records are read again, with a reader whose lease cannot be created.
    for _ in 0..3 {
        w.fs.fail_nth(FaultOp::Create, "leases", 0, std::io::ErrorKind::Other);
    }
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let t = Instant::now();
    let got = on_thread(move || {
        let d = block_on(c.next()).unwrap();
        (c, d, t.elapsed())
    });
    let (c, d, took) = got.recv_timeout(LONG).expect("it was not read again");
    assert!(matches!(d.kind, DeliveryKind::Fact(_)), "{d:?}");
    let failed = s.stats().delivery.refresh_errors;
    assert!((1..=3).contains(&failed), "{failed}");
    assert!(took >= Duration::from_secs(failed), "{failed} in {took:?}");
    drop(c);
    block_on(s.shutdown()).unwrap();
}
