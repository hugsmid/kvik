//! A loss at the end of the log, met by a start with no later batch (Q-13661, Q-13662).

use super::*;

const STALE: Duration = Duration::from_secs(20);

fn stale_after(b: &Bench, c: &Consumer) {
    let gate = Gate::levels(Input::value(b.gauge), [Level::above(50.0)]).stale_after(STALE);
    block_on(c.watch("quiet", gate)).unwrap();
}

/// Stops the store, loses its last batch and starts it again.
fn over_a_lost_tail(b: Bench, c: Consumer) -> Bench {
    drop(c);
    let down = b.stop(Stop::Clean);
    let mut reader = log_reader(&down.r.dir, &down.r.config.env).unwrap();
    let events = reader.refresh().unwrap().events;
    let _ = reader.close();
    let Some(ReadEvent::Batch(last)) = events.last() else {
        panic!("{:?}", events.last());
    };
    let path = open_segment(&down.r, last.file_id).unwrap();
    turn_over(&down.r, &path, last.offset);
    down.start(true)
}

#[test]
fn a_staleness_falling_due_after_a_start_over_a_lost_tail_waits_for_the_next_batch() {
    let mut b = Bench::new("gate-lost-tail-timer");
    let mut c = b.consumer();
    stale_after(&b, &c);
    b.level(10.0);
    b.drain(&mut c, true);
    b.note_after(1);
    let mut b = over_a_lost_tail(b, c);
    let mut c = b.consumer();
    b.drain(&mut c, true);
    b.r.clock.advance(2 * STALE);
    let waits = b.drain(&mut c, true);
    b.note_after(1);
    let fired = b.drain(&mut c, true);
    assert_eq!(waits.transitions, []);
    let [(t, replayed)] = &fired.transitions[..] else {
        panic!("{:?}", fired.transitions);
    };
    assert_eq!((t.to.clone(), *replayed), (Some(GateState::Stale), false));
}

#[test]
fn a_lost_tail_is_told_of_by_the_start_after_the_one_that_records_it() {
    let b = Bench::new("gate-lost-tail-told");
    let mut c = b.consumer();
    stale_after(&b, &c);
    b.level(10.0);
    b.drain(&mut c, true);
    b.level(80.0);
    assert_eq!(b.first(&mut c).len(), 1);
    let b = over_a_lost_tail(b, c);
    let mut c = b.consumer();
    let told = |s: &Sent| -> Vec<_> {
        s.resyncs
            .iter()
            .map(|p| (p.cause, p.forget_above, p.gates[0].state.clone()))
            .collect()
    };
    let low = || GateState::Level(0);
    let mut sent = b.drain(&mut c, true);
    b.level(20.0);
    sent.resyncs.extend(b.drain(&mut c, true).resyncs);
    assert_eq!(told(&sent), [(ResyncCause::Resume, None, low())]);
    drop(c);
    let b = b.stop(Stop::Clean).start(true);
    let mut c = b.consumer();
    let sent = b.drain(&mut c, true);
    let kept = crate::durable::index::pos(LogPos {
        generation: 0,
        sequence: 4,
    });
    assert_eq!(
        told(&sent),
        [
            (ResyncCause::ResetPoint, Some(kept), low()),
            (ResyncCause::Resume, None, low())
        ]
    );
}
