//! The `delivery` example's cells at a small size: every reading and transition accounted for, and a scorer that can
//! fail.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use kvik::{
    Condition, Consumer, Funnel, Gate, Input, Level, Reading, Select, SeriesId, Start, Store,
    Timestamp, Value,
};

#[allow(dead_code)]
#[path = "../examples/delivery/main.rs"]
mod example;

use example::catchup::{self, From};
use example::common::{Scratch, block_on, gauge, next_before, open, wall_ns};
use example::journal::{Cause, Event, Rule, events_of};
use example::latency::{self, What};
use example::routing::{self, Shape};
use example::{alarms, score};

fn dir() -> PathBuf {
    std::env::temp_dir()
}

fn load(what: What, consumers: usize) -> latency::Cell {
    latency::Cell {
        what,
        rate: 400.0,
        consumers,
        warmup: Duration::ZERO,
        window: Duration::from_secs(1),
        seed: 3,
        stall: None,
        hold: Duration::ZERO,
    }
}

#[test]
fn every_reading_sent_reaches_the_consumer_once_and_has_a_latency_sample() {
    let m = latency::run(&dir(), &load(What::Facts, 2));
    assert!(m.sent > 300, "{}", m.sent);
    assert_eq!((m.missing, m.repeated), (0, 0));
    assert_eq!(m.samples.len(), 2 * m.sent);
    for s in &m.samples {
        assert!(s.intended <= s.sent && s.sent <= s.received, "{s:?}");
        assert!(s.sent <= s.acked, "{s:?}");
    }
    let m = latency::run(&dir(), &load(What::Triggers, 1));
    assert_eq!((m.missing, m.repeated), (0, 0));
    // The slower the machine, the more crossings share a call and are merged.
    assert!(!m.samples.is_empty());
    let crossings = m.samples.len() + m.merged;
    assert!(crossings > 50, "{crossings}");
}

/// The last call of a stalled caller holds several crossings of a series, and an even number of them changes nothing.
#[test]
fn every_crossing_reaches_a_consumer_far_behind_the_load_and_a_call_that_changes_nothing_is_not_missing()
 {
    let ms = Duration::from_millis;
    let mut longest = Vec::new();
    // On a slow machine more crossings are merged and fewer are delivered, so each needs a longer hold to fall behind.
    for hold in [30, 100, 300] {
        let cell = latency::Cell {
            stall: Some((ms(750), ms(250))),
            hold: ms(hold),
            ..load(What::Triggers, 1)
        };
        let m = latency::run(&dir(), &cell);
        assert_eq!((m.missing, m.repeated), (0, 0));
        assert!(m.merged > 10, "{}", m.merged);
        let waited = |s: &latency::Sample| s.received.saturating_sub(s.acked);
        longest.push(m.samples.iter().map(waited).max());
        if longest.last() > Some(&Some(1_500_000_000)) {
            return;
        }
    }
    panic!("never far behind: {longest:?}");
}

#[test]
fn a_stalled_sender_shows_in_the_latency() {
    let held = Duration::from_millis(300);
    let cell = latency::Cell {
        stall: Some((Duration::from_millis(400), held)),
        ..load(What::Facts, 1)
    };
    let m = latency::run(&dir(), &cell);
    assert_eq!(m.samples.len(), m.sent);
    // A caller has a reading due at least every 20 ms, so one was due that soon after the stall began.
    let late = m
        .samples
        .iter()
        .map(latency::Sample::latency)
        .max()
        .unwrap();
    assert!(late >= 200_000_000, "{late}");
    for s in &m.samples {
        assert!(s.latency() >= s.sent - s.intended, "{s:?}");
    }
}

fn behind(from: From) -> catchup::Cell {
    catchup::Cell {
        facts: 5_000,
        from,
        narrow: false,
        memory: None,
        live: 0.0,
        confirm: 100,
        seed: 5,
    }
}

#[test]
fn catch_up_from_a_saved_point_hands_every_fact_above_it_flagged_replayed_then_goes_live() {
    let idle = catchup::run(&dir(), &behind(From::SavedPoint));
    catchup::check(&idle).unwrap();
    assert_eq!((idle.expected.len(), idle.handed.len()), (5_000, 5_000));
    for from in [From::SavedPoint, From::Stopped] {
        let busy = catchup::run(
            &dir(),
            &catchup::Cell {
                live: 400.0,
                ..behind(from)
            },
        );
        catchup::check(&busy).unwrap();
        let (last, before) = busy.handed.split_last().unwrap();
        assert!(!last.1, "it ended without a live fact");
        assert!(before.iter().all(|h| h.1), "a live fact before the last");
    }
}

#[test]
fn catch_up_past_the_delivery_bound_hands_the_same_facts() {
    for from in [From::Stopped, From::SavedPoint] {
        // 292 records at the least bound.
        let c = catchup::run(
            &dir(),
            &catchup::Cell {
                memory: Some(64 << 10),
                ..behind(from)
            },
        );
        catchup::check(&c).unwrap();
        assert_eq!(c.handed.len(), 5_000);
        assert!(c.slow_path > 0, "the log was not read");
    }
    let narrow = catchup::run(
        &dir(),
        &catchup::Cell {
            narrow: true,
            ..behind(From::Stopped)
        },
    );
    catchup::check(&narrow).unwrap();
    assert!((1..20).contains(&narrow.handed.len()));
}

/// The child process of the test below: runs the orders in its environment.
#[test]
#[ignore = "started by no_alarm_is_lost_over_seeded_process_kills"]
fn alarm_child() {
    if let Ok(orders) = std::env::var(alarms::ORDERS) {
        alarms::child(&alarms::Orders::decode(&orders));
    }
}

#[test]
fn no_alarm_is_lost_over_seeded_process_kills() {
    let spawn = || {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", "--ignored", "--nocapture", "alarm_child"]);
        c
    };
    let s = score::score(&alarms::killed(&dir(), &spawn, 5, 7));
    assert_eq!((s.failures(), s.kills), (0, 5), "{:#?}", s.problems);
    assert!(s.gates_expected > 0 && s.facts > 50, "{s:?}");
    let s = score::score(&alarms::stopped(&dir(), &spawn, 5, 8));
    assert_eq!((s.failures(), s.taken), (0, 7), "{:#?}", s.problems);
    assert!(s.gates_on_resume > 0 && s.gates_live > 0, "{s:?}");
}

/// A hand-made journal of one series with a threshold funnel and a gate, both 60 with a clear level of 50.
#[derive(Default)]
struct Script {
    events: Vec<Event>,
    t: i64,
}

const SERIES: u32 = 1;

impl Script {
    fn new() -> Script {
        let mut s = Script::default();
        for rule in [
            Rule::Threshold {
                on: 60.0,
                clear: 50.0,
            },
            Rule::Level {
                at: 60.0,
                clear: 50.0,
            },
        ] {
            s.events.push(Event::Watch {
                rule,
                id: 1,
                series: SERIES,
            });
        }
        s.take();
        s
    }

    fn take(&mut self) {
        self.events.push(Event::Take { wall: self.t });
    }

    /// Sends a reading, at position `t`.
    fn send(&mut self, value: f64) -> (u32, u64) {
        self.t += 1;
        let (key, wall) = ((SERIES, self.t), self.t);
        let place = (0, self.t as u64);
        self.events.extend([
            Event::Intent { key, value, wall },
            Event::Acked {
                key,
                position: Some(place),
                wall,
            },
        ]);
        place
    }

    fn told(&mut self, e: Event) {
        self.events.extend([e, Event::Confirmed]);
    }

    fn fact(&mut self, position: (u32, u64), replayed: bool) {
        self.told(Event::Fact {
            key: (SERIES, position.1 as i64),
            position,
            replayed,
        });
    }

    fn gate(&mut self, position: (u32, u64), up: bool, replayed: bool) {
        self.told(Event::Gate {
            id: (position, None, 1, SERIES),
            from: Some(u8::from(!up)),
            to: Some(u8::from(up)),
            replayed,
        });
    }

    fn trigger(&mut self, position: (u32, u64), on: bool) {
        self.told(Event::Trigger {
            funnel: 1,
            position,
            on,
            replayed: false,
        });
    }

    fn resume(&mut self, position: (u32, u64), on: bool, transition: bool) {
        self.events.push(Event::State {
            funnel: 1,
            on,
            transition,
        });
        self.told(Event::Resync {
            cause: Cause::Resume,
            position,
            reset: false,
            wall: self.t,
        });
    }

    fn score(mut self) -> score::Score {
        self.events.push(Event::Ended { wall: self.t });
        score::score(&self.events)
    }
}

/// How a consumer was told of a rise while it was away, and of a fall once it was live again.
struct Telling {
    transition: bool,
    gates: Vec<(bool, bool)>,
    fact: bool,
    trigger: usize,
    live_flag: bool,
}

const RIGHT: fn() -> Telling = || Telling {
    transition: true,
    gates: vec![(true, true)],
    fact: true,
    trigger: 1,
    live_flag: false,
};

fn tell(how: &Telling) -> score::Score {
    let mut s = Script::new();
    let low = s.send(0.0);
    s.fact(low, false);
    s.events.push(Event::Killed);
    let high = s.send(90.0);
    s.take();
    s.fact(high, how.fact);
    for (up, replayed) in &how.gates {
        s.gate(high, *up, *replayed);
    }
    s.resume(high, true, how.transition);
    let level = s.send(90.0);
    s.fact(level, false);
    let fall = s.send(0.0);
    s.fact(fall, how.live_flag);
    for _ in 0..how.trigger {
        s.trigger(fall, false);
    }
    s.gate(fall, false, how.live_flag);
    let last = s.send(0.0);
    s.fact(last, false);
    s.score()
}

#[test]
fn the_scorer_reports_a_dropped_a_doubled_and_an_unflagged_transition() {
    let right = tell(&RIGHT());
    assert_eq!(right.failures(), 0, "{:#?}", right.problems);
    assert_eq!(
        (right.on_resume, right.gates_on_resume, right.gates_live),
        (1, 1, 1)
    );
    let unmarked = tell(&Telling {
        transition: false,
        ..RIGHT()
    });
    assert_eq!((unmarked.lost, unmarked.failures()), (1, 1));
    let dropped = tell(&Telling {
        gates: vec![],
        ..RIGHT()
    });
    assert_eq!((dropped.gates_lost, dropped.failures()), (1, 1));
    let doubled = tell(&Telling {
        gates: vec![(true, true); 2],
        ..RIGHT()
    });
    assert_eq!((doubled.gates_twice, doubled.failures()), (1, 1));
    let unflagged = tell(&Telling {
        gates: vec![(true, false)],
        ..RIGHT()
    });
    assert_eq!((unflagged.unflagged, unflagged.failures()), (1, 1));
    let unflagged = tell(&Telling {
        fact: false,
        ..RIGHT()
    });
    assert_eq!(unflagged.unflagged, 1);
    let flagged = tell(&Telling {
        live_flag: true,
        ..RIGHT()
    });
    // The fall's fact and its transition.
    assert_eq!((flagged.flagged_live, flagged.failures()), (2, 2));
    let silent = tell(&Telling {
        trigger: 0,
        ..RIGHT()
    });
    assert_eq!((silent.wrong, silent.failures()), (1, 1));
    let again = tell(&Telling {
        trigger: 2,
        ..RIGHT()
    });
    assert_eq!((again.twice, again.failures()), (1, 1));
}

#[test]
fn the_scorer_counts_a_rise_missed_live_and_one_reported_false_at_the_resume_as_lost() {
    let mut s = Script::new();
    let low = s.send(0.0);
    s.fact(low, false);
    s.take();
    s.resume(low, false, false);
    let level = s.send(0.0);
    s.fact(level, false);
    let high = s.send(90.0);
    s.fact(high, false);
    s.gate(high, true, false);
    let next = s.send(90.0);
    s.fact(next, false);
    let missed = s.score();
    assert_eq!((missed.lost, missed.failures()), (1, 1));

    let mut s = Script::new();
    let low = s.send(0.0);
    s.fact(low, false);
    let high = s.send(90.0);
    s.take();
    s.fact(high, true);
    s.gate(high, true, true);
    s.resume(high, false, false);
    let score = s.score();
    // At the resume, and still not told at the end.
    assert_eq!((score.lost, score.failures()), (2, 2));
}

/// A resumed consumer of one timed funnel with a limit of 100 ms: readings at the given times in ms, each delivered
/// live, with the funnel's triggers `(after reading, on)`.
fn timed(rule: Rule, readings: &[(i64, f64)], triggers: &[(usize, bool)]) -> score::Score {
    let mut s = Script {
        events: vec![Event::Watch {
            rule,
            id: 1,
            series: SERIES,
        }],
        t: 0,
    };
    s.take();
    let low = s.send(0.0);
    s.fact(low, false);
    s.take();
    s.resume(low, false, false);
    for (i, (at, value)) in readings.iter().enumerate() {
        s.t = at * 1_000_000;
        let p = s.send(*value);
        s.fact(p, false);
        for (_, on) in triggers.iter().filter(|t| t.0 == i) {
            s.trigger(p, *on);
        }
    }
    s.score()
}

#[test]
fn the_scorer_judges_held_and_stale_funnels_while_the_consumer_is_live() {
    let n = 100_000_000;
    let held = Rule::Held { above: 60.0, n };
    let stale = Rule::Stale { after: n };
    // True from 110 ms, before the reading at 300 ms ends it.
    let hold = [(10, 90.0), (300, 0.0), (310, 0.0), (320, 0.0)];
    let gap = [(10, 0.0), (300, 0.0), (310, 0.0), (320, 0.0)];
    for (rule, readings) in [(held, hold), (stale, gap)] {
        let figures = |t: &[(usize, bool)]| {
            let s = timed(rule, &readings, t);
            (s.lost, s.wrong, s.failures())
        };
        assert_eq!(figures(&[(0, true), (1, false)]), (0, 0, 0), "{rule:?}");
        // The rise, then the fall that never came either, as for a threshold.
        assert_eq!(figures(&[]), (1, 1, 2), "{rule:?}: never told");
        assert_eq!(figures(&[(0, true)]), (0, 1, 1), "{rule:?}: no fall");
        // When it is told, and still true at the next reading.
        let extra = [(0, true), (1, false), (2, true)];
        assert_eq!(figures(&extra), (0, 2, 2), "{rule:?}: a rise not given");
    }
    // Come and gone before the first live delivery, so during the catch-up: not promised (Q-12813).
    for (rule, first) in [(held, 90.0), (stale, 0.0)] {
        let mut s = Script {
            events: vec![Event::Watch {
                rule,
                id: 1,
                series: SERIES,
            }],
            t: 0,
        };
        let low = s.send(0.0);
        s.fact(low, false);
        s.take();
        s.resume(low, false, false);
        let places = [(10, first), (300, 0.0), (310, 0.0)].map(|(at, value)| {
            s.t = at * 1_000_000;
            s.send(value)
        });
        for p in places {
            s.fact(p, false);
        }
        assert_eq!(s.score().failures(), 0, "{rule:?}: in the catch-up");
    }
    // Within the slack of the limit either answer stands.
    let close = [(10, 90.0), (112, 0.0), (120, 0.0)];
    for told in [&[][..], &[(0, true), (1, false)]] {
        assert_eq!(timed(held, &close, told).failures(), 0);
    }
}

/// Sends one reading and notes it as the alarm run's child does.
fn send(s: &Store, id: SeriesId, value: f64, journal: &mut Vec<Event>) {
    let wall = wall_ns();
    let key = (id.0, wall);
    journal.push(Event::Intent { key, value, wall });
    let ack = block_on(s.emit(&[Reading::new(id, Timestamp(wall), Value::F64(value))])).unwrap();
    let p = ack.last().unwrap();
    journal.push(Event::Acked {
        key,
        position: Some((p.generation, p.sequence)),
        wall: wall_ns(),
    });
}

/// Takes and confirms until nothing comes for a while and nothing owed is left to come.
fn drain(c: &mut Consumer, journal: &mut Vec<Event>) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        while let Some(d) = next_before(c, Instant::now() + Duration::from_millis(300)) {
            journal.extend(events_of(&d, wall_ns()));
            block_on(c.confirm(d.id)).unwrap();
            journal.push(Event::Confirmed);
        }
        let mut ended = journal.clone();
        ended.push(Event::Ended { wall: wall_ns() });
        if score::score(&ended).failures() == 0 || Instant::now() > deadline {
            return;
        }
    }
}

#[test]
fn a_condition_true_and_cleared_while_down_is_counted_apart_and_its_gate_transitions_arrive() {
    // A second take in the same run, then a start after a stop.
    for restart in [false, true] {
        let scratch = Scratch::new(&dir(), "cleared");
        let mut s = open(&scratch.0, None);
        let id = block_on(s.define_series(gauge("alarm/one/power".into()))).unwrap();
        let mut j = vec![Event::Take { wall: wall_ns() }];
        let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
        block_on(c.route(Funnel::facts(Select::All))).unwrap();
        send(&s, id, 0.0, &mut j);
        let alarm = Funnel {
            condition: Some(Condition::above(60.0).clear_below(50.0)),
            ..Funnel::facts(Select::Ids(vec![id]))
        };
        let funnel = block_on(c.route(alarm)).unwrap();
        let level = Gate::levels(Input::value(id), [Level::above(60.0).clear(50.0)]);
        let gate = block_on(c.watch("level", level)).unwrap();
        for (rule, id) in [
            (
                Rule::Threshold {
                    on: 60.0,
                    clear: 50.0,
                },
                funnel.0,
            ),
            (
                Rule::Level {
                    at: 60.0,
                    clear: 50.0,
                },
                gate.0,
            ),
        ] {
            j.push(Event::Watch {
                rule,
                id,
                series: SERIES,
            });
        }
        assert_eq!(id, SeriesId(SERIES));
        drain(&mut c, &mut j);
        let mut away = |values: &[f64], c: Consumer, s: Store| {
            drop(c);
            for v in values {
                send(&s, id, *v, &mut j);
            }
            let s = if restart {
                block_on(s.shutdown()).unwrap();
                drop(s);
                open(&scratch.0, None)
            } else {
                s
            };
            j.push(Event::Take { wall: wall_ns() });
            let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
            drain(&mut c, &mut j);
            (s, c)
        };
        (s, c) = away(&[90.0, 0.0], c, s);
        (s, c) = away(&[90.0], c, s);
        drop(c);
        block_on(s.shutdown()).unwrap();
        j.push(Event::Ended { wall: wall_ns() });
        let score = score::score(&j);
        assert_eq!(score.failures(), 0, "{restart}: {:#?}", score.problems);
        assert_eq!((score.cleared, score.on_resume), (1, 1), "{score:?}");
        assert_eq!(
            (score.gates_expected, score.gates_on_resume),
            (3, 3),
            "{score:?}"
        );
        assert_eq!((score.facts, score.facts_lost), (4, 0));
    }
}

#[test]
fn routing_cells_deliver_only_what_the_matching_funnels_select() {
    for shape in [
        Shape::Ids,
        Shape::Pattern(0),
        Shape::Pattern(1),
        Shape::Pattern(2),
        Shape::Condition,
    ] {
        for matching in [false, true] {
            let cell = routing::Cell {
                shape,
                funnels: 16,
                consumers: if shape == Shape::Ids { 3 } else { 1 },
                matching,
                paced: Duration::from_millis(50),
                saturated: Duration::from_millis(50),
            };
            let c = routing::run(&dir(), &cell);
            assert!(c.facts > 64, "{cell:?}: {c:?}");
            let each = match shape {
                Shape::Condition => 0,
                _ if !matching => 0,
                _ => cell.consumers as u64,
            };
            assert_eq!(c.delivered, each * c.facts, "{cell:?}: {c:?}");
        }
    }
    let c = routing::change(&dir(), 4, 3);
    assert!(!c.route.is_zero() && !c.unroute.is_zero() && !c.define.is_zero());
}
