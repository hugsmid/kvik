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
    Consumer, ConsumerError, DefineError, EmitError, Funnel, Gate, Health, Input, Level, Pending,
    Reading, Reason, Select, SeriesId, Start, Store, Value, Wait, WriteError,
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

/// A store on a disk below its critical mark, once the log has seen it.
fn open_critical(w: &World) -> (Store, SeriesId) {
    let (s, g) = open(w);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let mut config = w.config();
    config.limits.ingest_queue = QUEUE;
    config.limits.disk_critical = 2 << 40;
    let s = block_on(Store::open(config)).unwrap();
    until("the free space was never checked", || {
        try_one(&s, g) == Err(Wait::DiskFull)
    });
    (s, g)
}

fn thread<T: Send + 'static>(
    s: &Store,
    f: impl FnOnce(Store) -> T + Send + 'static,
) -> std::thread::JoinHandle<T> {
    let s = s.clone();
    std::thread::spawn(move || f(s))
}

/// The thread's value, which must come within the limit.
fn ended<T: Send + 'static>(what: &str, t: std::thread::JoinHandle<T>) -> T {
    value_within(LIMIT, move || t.join().unwrap()).unwrap_or_else(|| panic!("{what} never ended"))
}

fn shut_down(s: Store) {
    value_within(LIMIT, move || block_on(s.shutdown()).unwrap()).expect("the shutdown returned");
}

fn consumer(s: &Store, name: &str) -> Consumer {
    block_on(s.consumer(name, Start::Now, Select::None)).unwrap()
}

fn level(g: SeriesId) -> Gate {
    Gate::levels(Input::value(g), [Level::above(10.0).clear(5.0)])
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

#[test]
fn try_emit_is_busy_at_once_while_a_definition_waits_on_a_critical_disk() {
    let w = World::new("waits-critical");
    let (s, g) = open_critical(&w);
    let define = thread(&s, |s| block_on(s.define_series(gauge("plant/b/power"))));
    until("the definition was never queued", || {
        try_one(&s, g) == Err(Wait::EntryInProgress)
    });
    let waits = s.stats().ingest.waits;
    assert_eq!(try_one(&s, g), Err(Wait::EntryInProgress));
    assert_eq!(
        s.stats().ingest.waits[&Wait::EntryInProgress],
        waits[&Wait::EntryInProgress] + 1
    );
    assert_eq!(waiting_health(&s), [Wait::DiskFull]);
    // An emit that waits for the definition is named beside the log's own reason.
    let emit = thread(&s, move |s| block_on(s.emit(&readings(g, 1))));
    until("the emit never waited", || {
        s.stats().ingest.waiting_calls == 1
    });
    assert_eq!(s.stats().ingest.waiting, Some(Wait::DiskFull));
    assert_eq!(waiting_health(&s), [Wait::DiskFull, Wait::EntryInProgress]);
    shut_down(s);
    assert!(matches!(
        ended("the definition", define),
        Err(DefineError::Write(WriteError::Closed))
    ));
    assert!(matches!(ended("the emit", emit), Err(EmitError::Closed)));
}

#[test]
fn health_names_what_the_log_waits_for_and_not_the_full_queue_behind_it() {
    let w = World::new("waits-named-once");
    let (s, g) = open_critical(&w);
    let fill = readings(g, QUEUE - s.stats().ingest.queue_depth);
    let mut filling = std::pin::pin!(s.emit(&fill));
    assert!(poll_once(filling.as_mut(), &Arc::new(Flag::default())).is_pending());
    let emit = thread(&s, move |s| block_on(s.emit(&readings(g, 1))));
    until("the emit never waited", || {
        s.stats().ingest.waiting_calls == 1
    });
    assert_eq!(s.stats().ingest.waits.get(&Wait::QueueFull), Some(&1));
    assert_eq!(waiting_health(&s), [Wait::DiskFull]);
    shut_down(s.clone());
    assert!(matches!(ended("the emit", emit), Err(EmitError::Closed)));
}

#[test]
fn try_emit_is_busy_while_a_routing_change_is_committed() {
    let w = World::new("waits-routing");
    let (s, g) = open(&w);
    // Its log sync, then the registry file it is in when the call returns (Q-130).
    for (part, name) in [(".open", "a"), (".reg", "b")] {
        let c = consumer(&s, name);
        let held = Held::new(&w.fs, part);
        let route = std::thread::spawn(move || {
            let r = block_on(c.route(Funnel::facts(Select::All)));
            (r, c)
        });
        held.reached();
        until("the change was never in progress", || {
            try_one(&s, g) == Err(Wait::EntryInProgress)
        });
        assert!(!route.is_finished(), "{part}");
        drop(held);
        ended("the change", route).0.unwrap();
        assert_eq!(try_one(&s, g), Ok(()));
    }
    shut_down(s);
}

#[test]
fn a_routing_change_waits_for_room_without_holding_up_other_calls() {
    let w = World::new("waits-routing-room");
    let (s, g) = open(&w);
    let h = block_on(s.define_series(gauge("plant/b/power"))).unwrap();
    let [a, b, c, d] = ["a", "b", "c", "d"].map(|n| consumer(&s, n));
    let funnel = block_on(b.route(Funnel::facts(Select::All))).unwrap();
    block_on(d.watch("level", level(g))).unwrap();
    let held = Held::new(&w.fs, ".open");
    let queued = fill(&s, g, &held);
    let calls: Vec<std::thread::JoinHandle<Result<Consumer, ConsumerError>>> = vec![
        std::thread::spawn(move || block_on(a.route(Funnel::facts(Select::All))).map(|_| a)),
        std::thread::spawn(move || block_on(b.unroute(funnel)).map(|()| b)),
        std::thread::spawn(move || block_on(c.watch("level", level(g))).map(|_| c)),
        std::thread::spawn(move || block_on(d.unwatch("level")).map(|()| d)),
        thread(&s, move |s| {
            block_on(s.consumer("e", Start::Now, Select::Ids(vec![h])))
        }),
    ];
    until("the changes never waited", || {
        s.stats().ingest.waiting_calls == calls.len()
    });
    assert_eq!(try_one(&s, g), Err(Wait::QueueFull));
    let s2 = s.clone();
    assert!(value_within(SOON, move || s2.series_stats(g).unwrap()).is_some());
    assert_eq!(waiting_health(&s), [Wait::QueueFull]);
    drop(held);
    let done: Vec<Consumer> = calls
        .into_iter()
        .map(|t| ended("a change", t).unwrap())
        .collect();
    let counts: Vec<(usize, usize)> = done
        .iter()
        .map(|c| (c.routes().unwrap().len(), c.gates().unwrap().len()))
        .collect();
    assert_eq!(counts, [(1, 0), (0, 0), (0, 1), (0, 0), (0, 0)]);
    for p in queued {
        block_on(p).unwrap();
    }
    drop(done);
    shut_down(s);
}

#[test]
fn shutdown_returns_with_the_queue_full_and_the_disk_critical() {
    let w = World::new("waits-shutdown");
    {
        let (s, _) = open(&w);
        consumer(&s, "c");
        shut_down(s);
    }
    let (s, g) = open_critical(&w);
    let c = consumer(&s, "c");
    let room = QUEUE - s.stats().ingest.queue_depth;
    let fill = readings(g, room);
    let mut filling = std::pin::pin!(s.emit(&fill));
    assert!(poll_once(filling.as_mut(), &Arc::new(Flag::default())).is_pending());
    assert_eq!(s.stats().ingest.queue_depth, QUEUE);
    let route = std::thread::spawn(move || block_on(c.route(Funnel::facts(Select::All))));
    let define = thread(&s, |s| block_on(s.define_series(gauge("plant/b/power"))));
    let emit = thread(&s, move |s| block_on(s.emit(&readings(g, 1))));
    until("the calls never waited", || {
        s.stats().ingest.waiting_calls == 3
    });
    shut_down(s.clone());
    assert!(matches!(
        ended("the change", route),
        Err(ConsumerError::Closed)
    ));
    assert!(matches!(
        ended("the definition", define),
        Err(DefineError::Write(WriteError::Closed))
    ));
    assert!(matches!(ended("the emit", emit), Err(EmitError::Closed)));
    assert!(matches!(block_on(filling), Err(EmitError::Closed)));
}

#[test]
fn two_emitters_never_see_an_entry_in_progress() {
    let w = World::new("waits-emitters");
    let (s, g) = open(&w);
    let threads: Vec<_> = (0..4)
        .map(|_| {
            thread(&s, move |s| {
                for _ in 0..500 {
                    match s.try_emit(&readings(g, 1)) {
                        Ok(_) | Err(EmitError::Busy(Wait::QueueFull)) => {}
                        r => panic!("{:?}", r.map(|_| ())),
                    }
                }
            })
        })
        .collect();
    for t in threads {
        ended("an emitter", t);
    }
    assert!(!s.stats().ingest.waits.contains_key(&Wait::EntryInProgress));
    shut_down(s);
}
