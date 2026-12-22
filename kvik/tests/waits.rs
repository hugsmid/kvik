//! Calls that wait before they are queued (spec §3 Back-pressure): each wait is named and measured, and holds up no
//! call that does not wait.

mod common;

use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use common::world::{World, gauge, num};
use common::{Flag, at, block_on, poll_once, value_within};
use kvik::env::MemFs;
use kvik::{
    EmitError, Health, Pending, Reading, Reason, Select, SeriesId, Start, Store, Value, Wait,
};

const QUEUE: usize = 1_024;
const SOON: Duration = Duration::from_secs(1);
const LIMIT: Duration = Duration::from_secs(10);

/// Holds every sync of a path containing `part` until dropped.
struct Held {
    fs: Arc<MemFs>,
    /// Syncs met, and whether they are held.
    state: Arc<(Mutex<(u64, bool)>, Condvar)>,
}

impl Held {
    fn new(fs: &Arc<MemFs>, part: &'static str) -> Held {
        let state = Arc::new((Mutex::new((0, true)), Condvar::new()));
        let s = state.clone();
        fs.set_sync_hook(Some(Arc::new(move |p: &Path| {
            if p.to_string_lossy().contains(part) {
                let (m, cv) = &*s;
                let mut g = m.lock().unwrap();
                g.0 += 1;
                cv.notify_all();
                drop(cv.wait_while(g, |(_, on)| *on).unwrap());
            }
        })));
        Held {
            fs: fs.clone(),
            state,
        }
    }

    /// Waits until a sync is held.
    fn reached(&self) {
        let (m, cv) = &*self.state;
        let g = m.lock().unwrap();
        let (g, _) = cv.wait_timeout_while(g, LIMIT, |(n, _)| *n == 0).unwrap();
        assert!(g.0 > 0, "no sync was held");
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.fs.set_sync_hook(None);
        let (m, cv) = &*self.state;
        m.lock().unwrap().1 = false;
        cv.notify_all();
    }
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// `n` readings no earlier call holds.
fn readings(g: SeriesId, n: usize) -> Vec<Reading> {
    static NEXT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);
    let from = NEXT.fetch_add(n as i64, std::sync::atomic::Ordering::SeqCst);
    (from..from + n as i64)
        .map(|k| Reading::new(g, at(k), Value::F64(1.0)))
        .collect()
}

/// `try_emit` of one reading, which must return at once.
fn try_one(s: &Store, g: SeriesId) -> Result<(), Wait> {
    let s = s.clone();
    let r = value_within(SOON, move || s.try_emit(&readings(g, 1)).map(|_| ()));
    match r.expect("try_emit waited") {
        Ok(()) => Ok(()),
        Err(EmitError::Busy(w)) => Err(w),
        Err(e) => panic!("{e:?}"),
    }
}

fn open(w: &World) -> (Store, SeriesId) {
    let mut config = w.config();
    config.limits.ingest_queue = QUEUE;
    let s = block_on(Store::open(config)).unwrap();
    let g = block_on(s.define_series(gauge("plant/a/power"))).unwrap();
    block_on(s.emit(&readings(g, 1))).unwrap();
    (s, g)
}

/// Fills the queue behind a held sync of the log.
fn fill(s: &Store, g: SeriesId, held: &Held) -> Vec<Pending> {
    let mut out = vec![s.try_emit(&readings(g, 1)).unwrap()];
    held.reached();
    until("the first batch was never taken", || {
        s.stats().ingest.queue_depth == 0
    });
    for _ in 0..2 {
        out.push(s.try_emit(&readings(g, QUEUE / 2)).unwrap());
    }
    assert_eq!(try_one(s, g), Err(Wait::QueueFull));
    out
}

fn waiting_health(s: &Store) -> Vec<Wait> {
    let s = s.clone();
    let named = |r: &Reason| match r {
        Reason::IngestWaiting(w) => Some(*w),
        _ => None,
    };
    match value_within(SOON, move || s.health()).expect("health waited") {
        Health::Degraded { reasons } => reasons.iter().filter_map(named).collect(),
        Health::Ok => Vec::new(),
        h => panic!("{h:?}"),
    }
}

#[test]
fn an_emit_waiting_for_room_is_named_in_statistics_and_health() {
    let w = World::new("waits-named");
    let (s, g) = open(&w);
    let held = Held::new(&w.fs, ".open");
    let queued = fill(&s, g, &held);
    let before = s.stats().ingest;
    assert_eq!((before.waiting, before.waiting_calls), (None, 0));
    assert_eq!(waiting_health(&s), []);
    let s2 = s.clone();
    let emit = std::thread::spawn(move || block_on(s2.emit(&readings(g, 1))));
    until("the emit never waited", || {
        s.stats().ingest.waiting_calls == 1
    });
    let first = s.stats().ingest;
    assert_eq!(first.waiting, Some(Wait::QueueFull));
    assert_eq!(waiting_health(&s), [Wait::QueueFull]);
    std::thread::sleep(Duration::from_millis(50));
    let later = s.stats().ingest;
    assert!(later.waited >= first.waited + Duration::from_millis(50));
    let counted = |i: &kvik::IngestStats| i.waits.get(&Wait::QueueFull).copied().unwrap_or(0);
    assert_eq!(counted(&later), counted(&before) + 1);
    drop(held);
    assert_eq!(emit.join().unwrap().unwrap().recorded(), 1);
    let after = s.stats().ingest;
    assert_eq!((after.waiting, after.waiting_calls), (None, 0));
    assert!(after.waited >= later.waited);
    assert_eq!(counted(&after), counted(&later));
    assert!(matches!(s.health(), Health::Ok));
    for p in queued {
        block_on(p).unwrap();
    }
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_dropped_emit_no_longer_waits() {
    let w = World::new("waits-dropped");
    let (s, g) = open(&w);
    w.clock.set_synchronised(false);
    let host = [num(g, 1_000_000, 1.0).host_stamped()];
    {
        let mut emit = std::pin::pin!(s.emit(&host));
        for _ in 0..2 {
            assert!(poll_once(emit.as_mut(), &Arc::new(Flag::default())).is_pending());
            let st = s.stats().ingest;
            assert_eq!(st.waiting, Some(Wait::UnsyncedClock));
            assert_eq!(st.waiting_calls, 1);
            assert_eq!(st.waits[&Wait::UnsyncedClock], 1, "once a call");
        }
        assert_eq!(waiting_health(&s), [Wait::UnsyncedClock]);
    }
    let st = s.stats().ingest;
    assert_eq!((st.waiting, st.waiting_calls), (None, 0));
    assert!(st.waited > Duration::ZERO);
    assert!(matches!(s.health(), Health::Ok));
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_consumers_try_emit_counts_its_wait_as_the_stores_does() {
    let w = World::new("waits-consumer");
    let (s, g) = open(&w);
    let c = block_on(s.consumer("c", Start::Now, Select::Ids(vec![g]))).unwrap();
    let held = Held::new(&w.fs, ".open");
    let _queued = fill(&s, g, &held);
    let before = s.stats().ingest.waits[&Wait::QueueFull];
    assert!(matches!(
        c.try_emit(&readings(g, 1)),
        Err(EmitError::Busy(Wait::QueueFull))
    ));
    assert_eq!(s.stats().ingest.waits[&Wait::QueueFull], before + 1);
    drop(held);
    drop(c);
    block_on(s.shutdown()).unwrap();
}
