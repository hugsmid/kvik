//! A gate transition judged as a consumer's queue fills (spec §4 Overflow): no gap, no repeat, in position order.

use std::sync::Arc;
use std::time::Duration;

use super::super::Writer;
use super::tests::{cursor, emit, gauge, head, humidity, open_with};
use crate::consume::{Delivery, DeliveryKind, Funnel, Select, Start};
use crate::env::ManualClock;
use crate::gate::GateState;
use crate::types::{SeriesId, Value};

const QUEUE: usize = 4;

/// Every delivery `c` gets, each confirmed: a fact by its value and whether it came replayed, a transition by the
/// state it reached.
fn drain(w: &Writer) -> Vec<String> {
    let said = |d: Delivery| match d.kind {
        DeliveryKind::Fact(f) => match f.value {
            Value::F64(v) => format!("{v}{}", if d.flags.replayed { " again" } else { "" }),
            v => format!("{v:?}"),
        },
        DeliveryKind::Transition(t) => match t.to {
            Some(GateState::Level(l)) => format!("level {l}"),
            s => format!("{s:?}"),
        },
        k => format!("{k:?}"),
    };
    let mut out = Vec::new();
    while let Some(d) = w.poll_delivery("c", None).unwrap() {
        w.confirm("c", d.id).unwrap();
        out.push(said(d));
    }
    out
}

/// A store whose consumer `c` takes every fact and watches `gates` gates whose holds end 120 s from now, with nothing
/// queued; and a series the gates do not read.
fn holding(name: &str, queue: usize, gates: usize) -> (Arc<Writer>, ManualClock, SeriesId) {
    let (w, _, clock) = open_with(name, queue);
    let (s, other) = (
        gauge(&w, "hall/air/humidity"),
        gauge(&w, "hall/air/pressure"),
    );
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    w.route("c", &Funnel::facts(Select::All)).unwrap();
    for k in 0..gates {
        w.watch("c", &format!("humidity-{k}"), &humidity(s))
            .unwrap();
    }
    emit(&w, &clock, s, 75.0);
    drain(&w);
    (w, clock, other)
}

/// The timers of gates fire only inside a batch from here on.
fn hold_timers(w: &Writer, clock: &ManualClock) {
    let at = head(w);
    let floor = kvik_log::writer::Position {
        generation: at.generation,
        sequence: at.sequence,
    };
    let now = clock.wall().0;
    let hub = w.hub().unwrap();
    hub.run(|d, _| d.hold_floor(Some((now, floor))));
}

fn emit_next(w: &Arc<Writer>, clock: &ManualClock, other: SeriesId, v: f64) {
    clock.advance(Duration::from_millis(1));
    emit(w, clock, other, v);
}

#[test]
fn a_gate_timer_judged_as_the_queue_fills_repeats_no_fact_and_keeps_its_place() {
    let (w, clock, other) = holding("gates-queue-fills", QUEUE, 1);
    hold_timers(&w, &clock);
    for v in 1..QUEUE {
        emit_next(&w, &clock, other, v as f64);
    }
    // The next batch commits after the hold's end: its fact takes the last slot, and the transition's place is
    // before it.
    clock.advance(Duration::from_secs(200));
    emit_next(&w, &clock, other, 4.0);
    emit_next(&w, &clock, other, 5.0);
    assert_eq!(drain(&w), ["1", "2", "3", "level 1", "4", "5 again"]);
    let (_, held, outstanding) = cursor(&w);
    assert_eq!((held, outstanding), (None, 0));
    emit_next(&w, &clock, other, 6.0);
    assert_eq!(drain(&w), ["6"], "back to live");
}

#[test]
fn a_gate_timer_judged_after_the_queue_filled_follows_what_is_queued_and_repeats_no_fact() {
    let (w, clock, other) = holding("gates-queue-full", QUEUE, 1);
    hold_timers(&w, &clock);
    for v in 1..=QUEUE {
        emit_next(&w, &clock, other, v as f64);
    }
    clock.advance(Duration::from_secs(200));
    w.hub().unwrap().run(|d, _| d.hold_floor(None));
    w.tick();
    emit_next(&w, &clock, other, 5.0);
    assert_eq!(drain(&w), ["1", "2", "3", "4", "level 1", "5 again"]);
}

#[test]
fn transitions_past_twice_the_queue_wait_for_the_catch_up_and_repeat_no_fact() {
    let (w, clock, other) = holding("gates-queue-twice", 1, 2);
    hold_timers(&w, &clock);
    clock.advance(Duration::from_secs(200));
    emit_next(&w, &clock, other, 1.0);
    assert_eq!(drain(&w), ["level 1", "1", "level 1"]);
}
