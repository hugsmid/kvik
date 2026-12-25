//! A gate's start judged off the writer's lock (Q-13449) against the same start judged under it, with calls falling
//! between, and what each caller waits for.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::task::{Wake, Waker};
use std::thread::JoinHandle;
use std::time::Duration;

use kvik_log::fs::MemFs;

use super::tests::{emit, gauge, head};
use super::*;
use crate::config::{ConditionsConfig, Limits, LogConfig, ReplayMax, StoreConfig};
use crate::consume::{Delivery, DeliveryKind, Funnel, Select, Start};
use crate::durable::pause::{Call, Gate as Pause, Point};
use crate::env::{Env, ManualClock};
use crate::gate::{GateState, Input};

mod differential;
mod kept;

const WAIT: Duration = Duration::from_secs(20);

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// A store in memory whose clock only the test moves.
struct Rig {
    config: StoreConfig,
    clock: ManualClock,
    fs: Arc<MemFs>,
}

impl Rig {
    fn new(name: &str) -> Rig {
        let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
        let fs = Arc::new(MemFs::new());
        let mut env = Env::test(clock.clone());
        env.fs = fs.clone();
        env.background_timers = false;
        let config = StoreConfig::new(format!("durable-unit/start/{name}"), "UTC")
            .create_if_missing(true)
            .env(env)
            .log(LogConfig {
                segment_size: 16 << 20,
                min_sync_interval: Duration::ZERO,
                ..LogConfig::default()
            });
        Rig { config, clock, fs }
    }

    fn open(&self) -> Arc<Writer> {
        Writer::open(&self.config).unwrap()
    }

    fn pause(&self, at: Point) -> Pause {
        Pause::new(&self.config.dir, at)
    }

    /// The writer with consumer `c`, routed every fact, and a series with an hour of readings a minute apart.
    fn hour(&self) -> (Arc<Writer>, SeriesId) {
        let w = self.open();
        let s = gauge(&w, "hall/a/w");
        self.minutes(&w, s, 60, 10.0);
        take(&w);
        w.route("c", &Funnel::facts(Select::All)).unwrap();
        (w, s)
    }

    fn minutes(&self, w: &Arc<Writer>, s: SeriesId, n: u32, by: f64) {
        for k in 0..n {
            self.clock.advance(secs(60));
            emit(w, &self.clock, s, f64::from(k % 7) * by);
        }
    }
}

fn take(w: &Writer) {
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
}

/// A window of ten minutes and a hold of five: its start reads the log.
fn windowed(s: SeriesId) -> Gate {
    let input = Input::window(s, secs(600), Aggregate::Avg).cadence(secs(60));
    Gate::levels(input, [Level::above(25.0).clear(20.0).hold_up(secs(300))])
}

/// `f` on a thread of its own, its result sent once it returns.
fn apart<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> (JoinHandle<()>, Receiver<T>) {
    let (tx, rx) = channel();
    let t = std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    (t, rx)
}

fn watching(w: &Arc<Writer>, c: &'static str, name: &'static str, g: Gate) -> Receiver<GateId> {
    let w = w.clone();
    apart(move || w.watch(c, name, &g).unwrap()).1
}

fn next(w: &Writer) -> Option<Delivery> {
    let d = w.poll_delivery("c", None).unwrap();
    if let Some(d) = &d {
        w.confirm("c", d.id).unwrap();
    }
    d
}

fn rest(w: &Writer) -> Vec<Delivery> {
    std::iter::from_fn(|| next(w)).collect()
}

/// Deliveries as a consumer tells them apart, but for the instant each was handed out.
fn shown(ds: &[Delivery]) -> Vec<String> {
    ds.iter()
        .map(|d| format!("{:?} {:?} {:?}", d.id, d.kind, d.flags))
        .collect()
}

fn kinds(ds: &[Delivery]) -> Vec<&'static str> {
    ds.iter()
        .map(|d| match d.kind {
            DeliveryKind::Fact(_) => "fact",
            DeliveryKind::Transition(_) => "transition",
            DeliveryKind::Resync(_) => "resync",
            _ => "other",
        })
        .collect()
}

fn state(w: &Writer) -> Option<(bool, usize)> {
    w.hub().unwrap().run(|d, _| d.start_state("c"))
}

fn failures(w: &Writer) -> u64 {
    w.hub().unwrap().run(|d, _| d.starts_failed())
}

#[test]
fn an_emit_is_acknowledged_while_a_gate_is_being_judged() {
    let rig = Rig::new("emit");
    let (w, s) = rig.hour();
    let judging = rig.pause(Point::GateJudge);
    let watched = watching(&w, "c", "g", windowed(s));
    judging.reached();
    let (w2, clock) = (w.clone(), rig.clock.clone());
    let (_t, emitted) = apart(move || emit(&w2, &clock, s, 1.0));
    emitted.recv_timeout(WAIT).expect("the emit was held back");
    assert!(watched.try_recv().is_err(), "a watch returns once judged");
    judging.release();
    watched.recv_timeout(WAIT).unwrap();
    assert_eq!(state(&w), None);
    assert!(kinds(&rest(&w)).contains(&"transition"));
    w.shutdown().unwrap();
}

#[test]
fn another_consumers_gates_are_judged_while_one_starts() {
    let rig = Rig::new("other");
    let (w, s) = rig.hour();
    w.take_consumer("d", Start::Now, &Select::None).unwrap();
    w.watch("d", "v", &Gate::change(Input::value(s)).deadband(5.0))
        .unwrap();
    let judging = rig.pause(Point::GateJudge);
    let watched = watching(&w, "c", "g", windowed(s));
    judging.reached();
    emit(&w, &rig.clock, s, 500.0);
    let mut got = 0;
    while let Some(d) = w.poll_delivery("d", None).unwrap() {
        got += usize::from(matches!(d.kind, DeliveryKind::Transition(_)));
    }
    assert_eq!(got, 2, "its start and the change");
    judging.release();
    watched.recv_timeout(WAIT).unwrap();
    w.shutdown().unwrap();
}

struct Woken(std::sync::atomic::AtomicBool);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn nothing_above_the_watch_is_handed_out_until_its_gate_is_judged() {
    let rig = Rig::new("above");
    let (w, s) = rig.hour();
    emit(&w, &rig.clock, s, 1.0);
    let judging = rig.pause(Point::GateJudge);
    let watched = watching(&w, "c", "g", windowed(s));
    judging.reached();
    rig.clock.advance(secs(1));
    emit(&w, &rig.clock, s, 2.0);
    assert_eq!(kinds(&rest(&w)), ["fact"], "the one before the watch");
    let woken = Arc::new(Woken(false.into()));
    let waker = Waker::from(woken.clone());
    assert!(w.poll_delivery("c", Some(&waker)).unwrap().is_none());
    woken.0.store(false, Ordering::SeqCst);
    judging.release();
    watched.recv_timeout(WAIT).unwrap();
    assert!(woken.0.load(Ordering::SeqCst), "woken once judged");
    assert_eq!(kinds(&rest(&w)), ["transition", "fact"]);
    w.shutdown().unwrap();
}

#[test]
fn a_resync_waits_for_a_starting_gate() {
    let rig = Rig::new("resync");
    let (w, s) = rig.hour();
    emit(&w, &rig.clock, s, 1.0);
    w.release("c");
    // Taken again: the fact is caught up and a resync ends the resume.
    take(&w);
    let judging = rig.pause(Point::GateJudge);
    let watched = watching(&w, "c", "g", windowed(s));
    judging.reached();
    assert_eq!(kinds(&rest(&w)), ["fact"]);
    judging.release();
    watched.recv_timeout(WAIT).unwrap();
    let got = rest(&w);
    assert_eq!(kinds(&got), ["resync", "transition"]);
    let DeliveryKind::Resync(r) = &got[0].kind else {
        unreachable!()
    };
    assert_eq!(r.gates.len(), 1, "the state of the gate started");
    w.shutdown().unwrap();
}

#[test]
fn a_second_watch_during_a_start_is_judged_after_it() {
    let rig = Rig::new("second");
    let (w, s) = rig.hour();
    let judging = rig.pause(Point::GateJudge);
    let first = watching(&w, "c", "g", windowed(s));
    judging.reached();
    let second = watching(&w, "c", "h", windowed(s).stale_after(secs(9_000)));
    while w.gates("c").unwrap().len() < 2 {
        std::thread::yield_now();
    }
    assert!(second.recv_timeout(Duration::from_millis(50)).is_err());
    judging.release();
    let ids = [first, second].map(|r| r.recv_timeout(WAIT).unwrap().0);
    let got: Vec<u32> = rest(&w)
        .iter()
        .filter_map(|d| match &d.kind {
            DeliveryKind::Transition(t) => Some(t.id.condition.0),
            _ => None,
        })
        .collect();
    assert_eq!(got, ids);
    w.shutdown().unwrap();
}

#[test]
fn the_same_watch_again_returns_once_the_gate_is_judged() {
    let rig = Rig::new("same");
    let (w, s) = rig.hour();
    let judging = rig.pause(Point::GateJudge);
    let first = watching(&w, "c", "g", windowed(s));
    judging.reached();
    let again = watching(&w, "c", "g", windowed(s));
    assert!(again.recv_timeout(Duration::from_millis(50)).is_err());
    judging.release();
    let ids = [first, again].map(|r| r.recv_timeout(WAIT).unwrap());
    assert_eq!(ids[0], ids[1]);
    w.shutdown().unwrap();
}

#[test]
fn an_unwatch_during_a_start_ends_the_gate_after_its_start_transition() {
    let rig = Rig::new("unwatch");
    let (w, s) = rig.hour();
    let judging = rig.pause(Point::GateJudge);
    let watched = watching(&w, "c", "g", windowed(s));
    judging.reached();
    w.unwatch("c", "g").unwrap();
    emit(&w, &rig.clock, s, 900.0);
    judging.release();
    watched.recv_timeout(WAIT).unwrap();
    let got = rest(&w);
    assert_eq!(kinds(&got), ["transition", "fact"]);
    let DeliveryKind::Transition(t) = &got[0].kind else {
        unreachable!()
    };
    assert_eq!((t.from.clone(), t.name.as_str()), (None, "g"));
    rig.clock.advance(secs(3_600));
    assert!(rest(&w).is_empty(), "no gate is left to judge");
    w.shutdown().unwrap();
}

/// The deliveries of a watch over an hour in several segments, the first not to be opened by the job when `lost`.
fn over_segments(name: &str, lost: bool) -> (Vec<String>, u64) {
    let rig = Rig::new(name);
    let (w, s) = rig.hour();
    let mut sealed: Vec<_> = rig.fs.paths();
    sealed.retain(|p| p.parent().is_some_and(|d| d.ends_with("log")));
    sealed.sort();
    assert!(sealed.len() > 1, "{sealed:?}");
    let first = sealed[0].file_name().unwrap().to_owned();
    let first = first.into_string().unwrap();
    let (off, on) = (rig.fs.clone(), rig.fs.clone());
    let _judge = lost.then(|| {
        Call::new(&rig.config.dir, Point::GateJudge, move || {
            off.fail_opens(Some(&first));
            off.fail_reads(Some(&first));
        })
    });
    let _install = Call::new(&rig.config.dir, Point::GateInstall, move || {
        on.fail_opens(None);
        on.fail_reads(None);
    });
    w.watch("c", "g", &windowed(s)).unwrap();
    rig.clock.advance(secs(60));
    emit(&w, &rig.clock, s, 900.0);
    let out = (shown(&rest(&w)), failures(&w));
    w.shutdown().unwrap();
    out
}

#[test]
fn a_segment_released_during_a_start_falls_back_to_judging_under_the_lock() {
    let (whole, none) = over_segments("segments", false);
    let (got, failed) = over_segments("segments-lost", true);
    assert_eq!((none, failed), (0, 1), "the job read every segment, or not");
    assert_eq!(got, whole);
}

#[test]
fn a_start_whose_caller_is_gone_is_judged_by_the_next_pump() {
    let rig = Rig::new("gone");
    let (w, s) = rig.hour();
    let gone = Call::new(&rig.config.dir, Point::GateJudge, || {
        panic!("the caller is gone")
    });
    let w2 = w.clone();
    let t = std::thread::spawn(move || w2.watch("c", "g", &windowed(s)));
    assert!(t.join().is_err());
    drop(gone);
    assert_eq!(kinds(&rest(&w)), ["transition"]);
    assert_eq!(state(&w), None);
    w.shutdown().unwrap();
}

#[test]
fn a_job_begun_before_a_void_is_judged_again() {
    let rig = Rig::new("void");
    let (w, s) = rig.hour();
    let judging = rig.pause(Point::GateInstall);
    let watched = watching(&w, "c", "g", windowed(s));
    judging.reached();
    let reads = || w.hub().unwrap().run(|d, _| d.gate_reads());
    let before = reads();
    w.hub().unwrap().run(|d, _| d.void_starts());
    judging.release();
    watched.recv_timeout(WAIT).unwrap();
    assert!(reads() > before, "read again");
    assert_eq!(kinds(&rest(&w)), ["transition"]);
    w.shutdown().unwrap();
}

#[test]
fn a_checkpoint_written_during_a_start_lies_before_the_watch() {
    let rig = Rig::new("checkpoint");
    let (w, s) = rig.hour();
    w.watch("c", "v", &Gate::change(Input::value(s)).deadband(5.0))
        .unwrap();
    // Unconfirmed until the start is in progress.
    let first = w.poll_delivery("c", None).unwrap().unwrap();
    let judging = rig.pause(Point::GateJudge);
    let watched = watching(&w, "c", "g", windowed(s));
    judging.reached();
    let watch = head(&w);
    w.confirm("c", first.id).unwrap();
    rig.clock.advance(secs(120));
    w.tick();
    let through = |w: &Writer| {
        let c = w.hub().unwrap().run(|d, _| d.checkpoint_now("c"));
        c.unwrap().through.sequence
    };
    assert!(through(&w) < watch.sequence);
    judging.release();
    watched.recv_timeout(WAIT).unwrap();
    assert!(through(&w) < watch.sequence, "its start is not confirmed");
    assert_eq!(kinds(&rest(&w)), ["transition"]);
    assert!(through(&w) >= watch.sequence);
    w.shutdown().unwrap();
}

#[test]
fn a_crash_during_a_start_replays_the_watch_under_the_same_ids() {
    let rig = Rig::new("crash");
    let (w, s) = rig.hour();
    let judging = rig.pause(Point::GateJudge);
    let watched = watching(&w, "c", "g", windowed(s));
    judging.reached();
    rig.clock.advance(secs(120));
    w.tick();
    let mut env = Env::test(rig.clock.clone());
    env.fs = Arc::new(rig.fs.snapshot());
    env.background_timers = false;
    judging.release();
    watched.recv_timeout(WAIT).unwrap();
    let id = |ds: &[Delivery]| {
        let starts = ds.iter().filter_map(|d| match &d.kind {
            DeliveryKind::Transition(t) => Some((t.id, t.to.clone())),
            _ => None,
        });
        starts.collect::<Vec<_>>()
    };
    let before = id(&rest(&w));
    w.shutdown().unwrap();
    drop(w);
    let after = Writer::open(&rig.config.clone().env(env)).unwrap();
    take(&after);
    assert_eq!(id(&rest(&after)), before);
    assert_eq!(before.len(), 1);
    after.shutdown().unwrap();
}

/// A take after an hour away is judged off the lock: an emit and another consumer go on.
fn away(name: &str, replay: ReplayMax, reseeded: u64) {
    let mut rig = Rig::new(name);
    rig.config = rig
        .config
        .clone()
        .conditions(ConditionsConfig::default().replay_max(replay));
    let (w, s) = rig.hour();
    w.watch("c", "g", &windowed(s)).unwrap();
    rest(&w);
    w.release("c");
    w.shutdown().unwrap();
    drop(w);
    let w = rig.open();
    rig.minutes(&w, s, 60, 0.0);
    let judging = rig.pause(Point::GateJudge);
    let w2 = w.clone();
    let (_t, taken) = apart(move || take(&w2));
    judging.reached();
    let (w2, clock) = (w.clone(), rig.clock.clone());
    let (_t, emitted) = apart(move || emit(&w2, &clock, s, 1.0));
    emitted.recv_timeout(WAIT).expect("the emit was held back");
    assert!(w.poll_delivery("c", None).unwrap().is_none());
    judging.release();
    taken.recv_timeout(WAIT).unwrap();
    let got = kinds(&rest(&w));
    assert_eq!(got.iter().filter(|k| **k == "fact").count(), 61);
    assert_eq!(got.iter().filter(|k| **k == "resync").count(), 1);
    assert_eq!(got.contains(&"transition"), reseeded == 0);
    let st = w.hub().unwrap().run(|d, _| d.delivery_stats());
    assert_eq!(
        (st.gates_reseeded, st.transitions_not_replayed),
        (reseeded, reseeded)
    );
    w.shutdown().unwrap();
}

#[test]
fn a_take_after_time_away_does_not_hold_an_emit_back_while_it_replays() {
    away("replay", ReplayMax::new(secs(86_400), 1_000_000), 0);
}

#[test]
fn a_take_after_time_away_does_not_hold_an_emit_back_while_it_reseeds() {
    away("reseed", ReplayMax::new(secs(1), 1_000_000), 1);
}

#[test]
fn a_consumer_released_and_taken_again_during_a_start_gets_what_one_after_it_does() {
    let run = |during: bool| {
        let rig = Rig::new(&format!("retake-{during}"));
        let (w, s) = rig.hour();
        emit(&w, &rig.clock, s, 1.0);
        let judging = during.then(|| rig.pause(Point::GateJudge));
        let watched = watching(&w, "c", "g", windowed(s));
        match &judging {
            Some(j) => j.reached(),
            None => drop(watched.recv_timeout(WAIT).unwrap()),
        }
        emit(&w, &rig.clock, s, 900.0);
        w.release("c");
        let w2 = w.clone();
        let (_t, taken) = apart(move || take(&w2));
        if let Some(j) = judging {
            assert!(taken.recv_timeout(Duration::from_millis(50)).is_err());
            j.release();
            watched.recv_timeout(WAIT).unwrap();
        }
        taken.recv_timeout(WAIT).unwrap();
        let got = rest(&w);
        assert_eq!(state(&w), None);
        w.shutdown().unwrap();
        got
    };
    let (during, after) = (run(true), run(false));
    assert_eq!(kinds(&during), ["fact", "transition", "fact", "resync"]);
    assert_eq!(shown(&during), shown(&after));
}

#[test]
fn a_shutdown_during_a_start_leaves_the_watch_to_the_next_run() {
    for at in [Point::GateJudge, Point::GateInstall] {
        let rig = Rig::new(&format!("shutdown-{at:?}"));
        let (w, s) = rig.hour();
        let judging = rig.pause(at);
        let watched = watching(&w, "c", "g", windowed(s));
        judging.reached();
        w.shutdown().unwrap();
        judging.release();
        watched.recv_timeout(WAIT).unwrap();
        drop(w);
        let w = rig.open();
        take(&w);
        assert_eq!(kinds(&rest(&w)), ["transition", "resync"]);
        w.shutdown().unwrap();
    }
}

#[test]
fn a_full_queue_during_a_start_repeats_no_fact_and_ends_with_the_states() {
    for facts in [3, 6, 40] {
        let mut rig = Rig::new(&format!("full-{facts}"));
        rig.config = rig.config.clone().limits(Limits {
            consumer_queue: 4,
            ..Limits::default()
        });
        let (w, s) = rig.hour();
        let judging = rig.pause(Point::GateJudge);
        let watched = watching(&w, "c", "g", windowed(s));
        judging.reached();
        let mut sent = Vec::new();
        for k in 0..facts {
            rig.clock.advance(secs(60));
            emit(&w, &rig.clock, s, if k / 10 % 2 == 0 { 90.0 } else { 0.0 });
            sent.push(head(&w));
        }
        judging.release();
        watched.recv_timeout(WAIT).unwrap();
        let got = rest(&w);
        let mut last = head(&w);
        last.sequence = 0;
        let mut given = Vec::new();
        for d in &got {
            if !matches!(d.kind, DeliveryKind::Resync(_)) {
                assert!(d.position >= last, "in order");
                last = d.position;
            }
            if matches!(d.kind, DeliveryKind::Fact(_)) {
                given.push(d.position);
            }
        }
        assert_eq!(given, sent, "each fact once");
        assert_eq!(state(&w), None);
        w.shutdown().unwrap();
    }
}

#[test]
fn a_start_state_is_the_one_its_transition_gives() {
    let rig = Rig::new("state");
    let (w, s) = rig.hour();
    w.watch("c", "g", &windowed(s)).unwrap();
    let got = rest(&w);
    let DeliveryKind::Transition(t) = &got[0].kind else {
        panic!("{got:?}")
    };
    assert!(matches!(t.to, Some(GateState::Level(_))));
    w.shutdown().unwrap();
}
