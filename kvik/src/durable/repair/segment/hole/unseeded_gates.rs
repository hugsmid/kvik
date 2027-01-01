//! A window gate whose facts a hole keeps from being read when its consumer is taken (Q-13992).

use super::consumers::{Run, whole_base};
use super::*;
use crate::consume::{DeliveryKind, Select, Start};
use crate::gate::{Gate, GateState, Input, Level};
use crate::read::Aggregate;
use crate::types::SeriesId;

/// Over every fact.
fn gate(series: u32) -> Gate {
    let two_days = Duration::from_secs(172_800);
    let all = Input::window(SeriesId(series), two_days, Aggregate::Max);
    let all = all.cadence(Duration::from_secs(600)).min_coverage(0);
    Gate::levels(all, [0.5, 1.5, 2.5, 3.5, 4.5, 5.5, 6.5].map(Level::above))
}

/// Of the facts left: the highest is 6.
const WHOLE: GateState = GateState::Level(6);

fn taken(b: &Base) -> Run {
    let s = Run::try_open(b, Kept::Unlisted, false, false).unwrap();
    s.w.take_consumer("low", Start::Now, &Select::None).unwrap();
    s
}

/// Takes and confirms everything `"low"` is handed until its gate stands at [`WHOLE`].
fn until_whole(b: &Base, s: &Run) {
    let mut state = None;
    for _ in 0..4_000 {
        while let Some(d) = s.w.poll_delivery("low", None).unwrap() {
            match &d.kind {
                DeliveryKind::Transition(t) => state = t.to.clone(),
                DeliveryKind::Resync(r) if !r.gates.is_empty() => {
                    state = Some(r.gates[0].state.clone());
                }
                _ => {}
            }
            s.w.confirm("low", d.id).unwrap();
        }
        if state == Some(WHOLE) {
            return;
        }
        b.clock.advance(Duration::from_millis(500));
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("{state:?}, {:?}", b.lost());
}

fn holed(name: &str) -> (Base, u64, Vec<u8>) {
    let b = whole_base(name, Kept::Unlisted, ["low", "mid", "level"], 16, gate);
    let f = b.segments[2].0;
    let bytes = b.remove(f);
    (b, f, bytes)
}

#[test]
fn a_gate_that_a_hole_kept_from_its_seed_stands_once_the_loss_is_recorded() {
    let (b, ..) = holed("unseeded-recorded");
    let s = taken(&b);
    until_whole(&b, &s);
    assert_eq!(b.lost(), [b.segments[2].1]);
    s.shut();
}

#[test]
fn a_gate_that_a_hole_kept_from_its_seed_leaves_no_checkpoint_for_the_next_start() {
    let (b, f, bytes) = holed("unseeded-stopped");
    let saved = || {
        let all = kvik_log::cursor::read_all_cursors(&*b.env.fs, &b.dir, &b.store_id).unwrap();
        let low = all.into_iter().find(|c| c.0 == "low").unwrap();
        low.1.unwrap().checkpoint
    };
    let before = saved();
    taken(&b).shut();
    assert_eq!(saved(), before);
    b.put(f, &bytes);
    let s = taken(&b);
    until_whole(&b, &s);
    assert_eq!(b.lost(), []);
    s.shut();
}

/// The deliverer's reader follows that segment: it is started again past it.
#[test]
fn a_gate_seeded_after_the_newest_sealed_segment_went_counts_the_facts_below_it() {
    let names = ["low", "mid", "level"];
    let b = whole_base("unseeded-newest", Kept::Unlisted, names, 16, gate);
    let s = Run::try_open(&b, Kept::Unlisted, false, false).unwrap();
    s.seal_then(0);
    let (newest, _) = *b.sealed().last().unwrap();
    assert!(newest > b.segments.last().unwrap().0);
    b.remove(newest);
    // The loss of the newest one is recorded once the log goes on.
    s.emit(1);
    s.w.take_consumer("low", Start::Now, &Select::None).unwrap();
    until_whole(&b, &s);
    s.shut();
}

/// The compacted files end with the segment that is gone, and the one below it does not say where it ended.
#[test]
fn a_gate_is_seeded_over_damage_that_the_compacted_files_serve_to_their_end() {
    let names = ["low", "mid", "level"];
    let b = whole_base("unseeded-served", Kept::Compacted, names, 16, gate);
    let s = Run::try_open(&b, Kept::Compacted, false, false).unwrap();
    b.zero(b.segments[1].0);
    b.remove(b.segments[2].0);
    s.w.take_consumer("low", Start::Now, &Select::None).unwrap();
    until_whole(&b, &s);
    s.shut();
}

/// Q-13453: nothing serves either of the two, and where the one gone began cannot be told.
#[test]
fn a_gate_that_stays_without_a_state_is_counted_and_its_cause_named_in_health() {
    let names = ["low", "mid", "level"];
    let b = whole_base("unseeded-untold", Kept::Unlisted, names, 16, gate);
    let s = Run::try_open(&b, Kept::Unlisted, false, false).unwrap();
    let (damaged, gone) = (b.segments[0], b.segments[1]);
    b.zero(damaged.0);
    s.w.take_consumer("low", Start::Now, &Select::None).unwrap();
    b.remove(gone.0);
    let on = |polls| {
        for _ in 0..polls {
            while let Some(d) = s.w.poll_delivery("low", None).unwrap() {
                match &d.kind {
                    DeliveryKind::Transition(t) => panic!("{t:?}"),
                    DeliveryKind::Resync(r) => assert!(r.gates.is_empty(), "{r:?}"),
                    _ => {}
                }
                s.w.confirm("low", d.id).unwrap();
            }
            b.clock.advance(Duration::from_millis(250));
            s.emit(1);
        }
        s.w.stats().delivery.gate_errors
    };
    let lost = [(damaged.1.0, gone.1.1)];
    s.until("the record", |_| b.lost() == lost);
    let before = on(20);
    let tries = on(40) - before;
    // Ten seconds, each with four facts.
    assert!((1..=11).contains(&tries), "{tries}");
    let crate::Health::Degraded { reasons } = s.w.health() else {
        panic!("healthy")
    };
    let named = |r: &crate::health::Reason| {
        matches!(r, crate::health::Reason::DataLost(l)
            if l.file_id.is_some_and(|f| [damaged.0, gone.0].contains(&f)))
    };
    assert!(reasons.iter().any(named), "{reasons:?}");
    s.shut();
}
