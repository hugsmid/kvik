//! What is kept while a gate starts, against the same calls after a start judged under the lock (Q-13803).

use std::sync::atomic::AtomicUsize;

use super::*;
use crate::consume::Condition;
use crate::durable::deliver::GatePoint;
use crate::gates::Frontier;

/// The items of a start past which it is judged under the lock, the watch among them, and the jobs in a row, as the
/// tests lower them.
const KEPT: u32 = 48;
const ROUNDS: usize = 3;

impl Rig {
    /// The writer with consumer `c`, routed nothing, and a series with an hour of low readings a minute apart.
    fn low(&self) -> (Arc<Writer>, SeriesId) {
        let w = self.open();
        let s = gauge(&w, "hall/a/w");
        self.minutes(&w, s, 60, 1.0);
        take(&w);
        (w, s)
    }

    fn queue(mut self, n: usize) -> Rig {
        self.config = self.config.clone().limits(Limits {
            consumer_queue: n,
            ..Limits::default()
        });
        self
    }
}

fn condition(s: SeriesId, c: Condition) -> Funnel {
    Funnel {
        condition: Some(c),
        ..Funnel::facts(Select::Ids(vec![s]))
    }
}

/// A level over 50 held for 100 s and one over 80 held for 200 s.
fn two_holds(s: SeriesId) -> Gate {
    let level = |on, hold| Level::above(on).clear(on - 10.0).hold_up(secs(hold));
    Gate::levels(Input::value(s), [level(50.0, 100), level(80.0, 200)])
}

fn judge_here(w: &Writer) {
    w.hub().unwrap().run(|d, _| d.start_here(true));
}

/// While `held`, no timer fires but with an item, as while a batch below the floor is in flight.
fn timers(w: &Writer, held: bool) {
    let past = kvik_log::writer::Position {
        generation: u32::MAX,
        sequence: 0,
    };
    let floor = held.then_some((0, past));
    w.hub().unwrap().run(|d, _| d.hold_floor(floor));
}

fn cursor(w: &Writer) -> (Option<GatePoint>, Option<Frontier>, usize) {
    w.hub().unwrap().run(|d, _| d.gate_cursor("c")).unwrap()
}

fn levels(ds: &[Delivery], name: &str) -> Vec<Option<GateState>> {
    ds.iter()
        .filter_map(|d| match &d.kind {
            DeliveryKind::Transition(t) if t.name == name => Some(t.to.clone()),
            _ => None,
        })
        .collect()
}

/// A hold due before the watch commits is judged with it, at the position the trigger was queued at.
#[test]
fn a_trigger_waits_for_a_transition_a_start_judges_at_its_position() {
    let run = |here: bool| {
        let rig = Rig::new(&format!("trigger-{here}"));
        let (w, s) = rig.low();
        w.route("c", &condition(s, Condition::above(50.0))).unwrap();
        w.watch("c", "v", &two_holds(s)).unwrap();
        rest(&w);
        emit(&w, &rig.clock, s, 60.0);
        w.tick();
        timers(&w, true);
        rig.clock.advance(secs(150));
        if here {
            judge_here(&w);
            w.watch("c", "g", &windowed(s)).unwrap();
        } else {
            let judging = rig.pause(Point::GateJudge);
            let watched = watching(&w, "c", "g", windowed(s));
            judging.reached();
            assert!(w.poll_delivery("c", None).unwrap().is_none());
            judging.release();
            watched.recv_timeout(WAIT).unwrap();
        }
        timers(&w, false);
        let got = rest(&w);
        w.shutdown().unwrap();
        got
    };
    let (apart, here) = (run(false), run(true));
    assert_eq!(kinds(&apart), ["transition", "other", "transition"]);
    assert_eq!(shown(&apart), shown(&here));
}

/// The queue is full at the head, so the first hold's transition is deferred below where the catch-up begins; the
/// start then judges the second's, at the same position.
#[test]
fn a_transition_a_start_judges_late_follows_one_deferred_before_it() {
    let run = |here: bool| {
        let rig = Rig::new(&format!("deferred-{here}")).queue(2);
        let (w, s) = rig.low();
        w.watch("c", "v", &two_holds(s)).unwrap();
        for on in [20.0, 30.0, 40.0] {
            w.route("c", &condition(s, Condition::above(on))).unwrap();
        }
        rest(&w);
        emit(&w, &rig.clock, s, 90.0);
        w.tick();
        rig.clock.advance(secs(110));
        w.tick();
        timers(&w, true);
        rig.clock.advance(secs(100));
        if here {
            judge_here(&w);
        }
        w.watch("c", "g", &windowed(s)).unwrap();
        timers(&w, false);
        let got = rest(&w);
        w.shutdown().unwrap();
        got
    };
    let (apart, here) = (run(false), run(true));
    let want = [1, 2].map(|n| Some(GateState::Level(n)));
    assert_eq!(levels(&apart, "v"), want);
    assert_eq!(levels(&here, "v"), want);
}

#[test]
fn a_transition_judged_from_the_items_kept_holds_the_snapshot_of_the_batch_before_it() {
    let rig = Rig::new("snapshot");
    let (w, s) = rig.low();
    w.watch("c", "v", &Gate::change(Input::value(s)).deadband(5.0))
        .unwrap();
    rest(&w);
    let judging = rig.pause(Point::GateJudge);
    // It matches no series, so its start judges nothing that would hold a snapshot from before it.
    let input = Input::window_each(secs(600), Aggregate::Avg).cadence(secs(60));
    let none = Gate::levels(input, [Level::above(25.0)]).each("cellar/*/w");
    let watched = watching(&w, "c", "g", none);
    judging.reached();
    let mut before = head(&w);
    for v in [4.0, 5.0, 6.0, 60.0] {
        before = head(&w);
        rig.clock.advance(secs(1));
        emit(&w, &rig.clock, s, v);
    }
    judging.release();
    watched.recv_timeout(WAIT).unwrap();
    // The last batch may still be the deliverer's to take.
    let deadline = std::time::Instant::now() + WAIT;
    let held = loop {
        let (_, held, unconfirmed) = cursor(&w);
        assert!(unconfirmed <= 1);
        if unconfirmed == 1 {
            break held;
        }
        assert!(std::time::Instant::now() < deadline, "no transition");
        std::thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(held.unwrap().at.sequence, before.sequence);
    w.shutdown().unwrap();
}

#[test]
fn damage_found_during_a_start_has_it_judged_again() {
    let rig = Rig::new("damage");
    let (w, s) = rig.hour();
    let jobs = Arc::new(AtomicUsize::new(0));
    let n = jobs.clone();
    let _count = Call::new(&rig.config.dir, Point::GateJudge, move || {
        n.fetch_add(1, Ordering::SeqCst);
    });
    let judging = rig.pause(Point::GateInstall);
    let watched = watching(&w, "c", "g", windowed(s));
    judging.reached();
    w.hub().unwrap().run(|d, _| d.note_damage());
    judging.release();
    watched.recv_timeout(WAIT).unwrap();
    assert_eq!(jobs.load(Ordering::SeqCst), 2);
    assert_eq!(kinds(&rest(&w)), ["transition"]);
    w.shutdown().unwrap();
}

#[test]
fn a_gate_call_failing_on_an_item_kept_repeats_no_fact() {
    let rig = Rig::new("fail-kept");
    let (w, s) = rig.hour();
    let judging = rig.pause(Point::GateJudge);
    let watched = watching(&w, "c", "g", windowed(s));
    judging.reached();
    let mut sent = Vec::new();
    for v in [1.0, 2.0, 3.0, 4.0] {
        rig.clock.advance(secs(1));
        emit(&w, &rig.clock, s, v);
        sent.push(head(&w));
    }
    let second = kvik_log::writer::Position {
        generation: sent[1].generation,
        sequence: sent[1].sequence,
    };
    let hub = w.hub().unwrap().clone();
    hub.run(|d, c| {
        d.pump(c);
        d.fail_gate_at(Some(second));
    });
    judging.release();
    watched.recv_timeout(WAIT).unwrap();
    hub.run(|d, _| d.fail_gate_at(None));
    let got = rest(&w);
    let facts = got
        .iter()
        .filter(|d| matches!(d.kind, DeliveryKind::Fact(_)));
    assert_eq!(facts.map(|d| d.position).collect::<Vec<_>>(), sent);
    assert_eq!(kinds(&got).last(), Some(&"resync"), "it carries the states");
    assert_eq!(hub.run(|d, _| d.delivery_stats()).gate_errors, 1);
    w.shutdown().unwrap();
}

/// Readings that cross the level and come back, `n` of them a minute apart from the `from`th on.
fn crossing(clock: &ManualClock, w: &Arc<Writer>, s: SeriesId, from: u32, n: u32) {
    for k in from..from + n {
        clock.advance(secs(60));
        let v = if k / 12 % 2 == 0 { 90.0 } else { 0.0 };
        emit(w, clock, s, v);
    }
}

fn overtaken(name: &str, during: impl FnOnce(&Rig, &Arc<Writer>, SeriesId)) -> Vec<Delivery> {
    let rig = Rig::new(name);
    let (w, s) = rig.hour();
    during(&rig, &w, s);
    let got = rest(&w);
    assert_eq!(state(&w), None);
    assert!(levels(&got, "g").len() > 2, "it moved after its start");
    w.shutdown().unwrap();
    got
}

#[test]
fn a_start_overtaken_by_more_items_than_are_kept_is_judged_under_the_lock() {
    let apart = overtaken("overdue", |rig, w, s| {
        let judging = rig.pause(Point::GateJudge);
        let watched = watching(w, "c", "g", windowed(s));
        judging.reached();
        crossing(&rig.clock, w, s, 0, KEPT - 1);
        w.tick();
        assert_eq!(state(w), Some((true, KEPT as usize - 1)));
        crossing(&rig.clock, w, s, KEPT - 1, 1);
        w.tick();
        assert_eq!(state(w), None, "its job is still running");
        judging.release();
        watched.recv_timeout(WAIT).unwrap();
    });
    let here = overtaken("overdue-here", |rig, w, s| {
        judge_here(w);
        w.watch("c", "g", &windowed(s)).unwrap();
        crossing(&rig.clock, w, s, 0, KEPT);
    });
    assert_eq!(shown(&apart), shown(&here));
}

#[test]
fn a_start_still_overtaken_after_its_rounds_is_ended_under_the_lock() {
    const EACH: u32 = 12;
    let apart = overtaken("rounds", |rig, w, s| {
        let jobs = Arc::new(AtomicUsize::new(0));
        let (n, writer, clock) = (jobs.clone(), w.clone(), rig.clock.clone());
        let more = Call::new(&rig.config.dir, Point::GateJudge, move || {
            let k = n.fetch_add(1, Ordering::SeqCst);
            // Ends without the bound too, so a job too many is counted and not waited for.
            if k < 2 * ROUNDS {
                crossing(&clock, &writer, s, k as u32 * EACH, EACH);
                // The start keeps what the hub has taken, which an acknowledged reading may not be yet.
                writer.run_timers();
            }
        });
        w.watch("c", "g", &windowed(s)).unwrap();
        drop(more);
        assert_eq!(jobs.load(Ordering::SeqCst), ROUNDS);
    });
    let here = overtaken("rounds-here", |rig, w, s| {
        judge_here(w);
        w.watch("c", "g", &windowed(s)).unwrap();
        crossing(&rig.clock, w, s, 0, ROUNDS as u32 * EACH);
    });
    assert_eq!(shown(&apart), shown(&here));
}
