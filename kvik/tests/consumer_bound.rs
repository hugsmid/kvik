//! The bound on unconfirmed deliveries (`docs/spec.md` §4 Consumer state): what a consumer at it is given, and that
//! it holds up no other consumer.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::world::{World, drain, gauge, num, ready, resync};
use common::{BACKENDS, Flag, block_on, config_on, poll_once, start};
use kvik::env::ManualClock;
use kvik::{
    Backend, Condition, Consumer, DeliveryId, DeliveryKind, Funnel, Gate, Input, Outcome, Select,
    SeriesId, Start, Store,
};

/// A store whose consumer `b` waits only on a stale-for condition of the one series, beside a consumer `a` of facts,
/// after one fact. The `kvik-deliver` thread runs the timers.
fn beside_a_timer(name: &str) -> (World, Store, SeriesId, Consumer, Consumer) {
    let w = World::new(name);
    let mut config = w.config();
    config.limits.consumer_queue = 2;
    let s = block_on(Store::open(config)).unwrap();
    let g = block_on(s.define_series(gauge("plant/a/power"))).unwrap();
    let a = block_on(s.consumer("a", Start::Now, Select::None)).unwrap();
    block_on(a.route(Funnel::facts(Select::All))).unwrap();
    let mut b = block_on(s.consumer("b", Start::Now, Select::None)).unwrap();
    block_on(b.route(Funnel {
        series: Select::Ids(vec![g]),
        operator: None,
        condition: Some(Condition::stale_for(Duration::from_secs(2))),
    }))
    .unwrap();
    block_on(s.emit(&[num(g, 0, 1.0)])).unwrap();
    drain(&mut b);
    (w, s, g, a, b)
}

/// The series goes silent for ten minutes while `a`, with nothing to be given, polls every 50 ms: `b` is woken.
fn b_is_woken_while_a_polls(w: &World, a: &mut Consumer, b: &mut Consumer) {
    let woken = Arc::new(Flag::default());
    let mut next = std::pin::pin!(b.next());
    assert!(poll_once(next.as_mut(), &woken).is_pending());
    w.clock.advance(Duration::from_secs(600));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !woken.take() {
        assert!(Instant::now() < deadline, "not woken while the other polls");
        assert!(a.try_next().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(poll_once(next.as_mut(), &woken).is_ready());
}

#[test]
fn a_consumer_at_its_unconfirmed_bound_that_keeps_polling_does_not_hold_up_anothers_timer() {
    let (w, s, g, mut a, mut b) = beside_a_timer("bound-timer");
    block_on(s.emit(&[num(g, 1, 1.0)])).unwrap();
    assert_eq!(ready(&mut a).len(), 2);
    b_is_woken_while_a_polls(&w, &mut a, &mut b);
}

#[test]
fn a_consumer_awaiting_a_resync_confirmation_that_keeps_polling_does_not_hold_up_anothers_timer() {
    let (w, s, _, mut a, mut b) = beside_a_timer("resync-timer");
    drain(&mut a);
    drop(a);
    let mut a = block_on(s.consumer("a", Start::Now, Select::None)).unwrap();
    let got = ready(&mut a);
    assert!(resync(&got[0]).is_some_and(|r| r.last), "{got:?}");
    assert_eq!(got.len(), 1);
    b_is_woken_while_a_polls(&w, &mut a, &mut b);
}

/// The control of the two above.
#[test]
fn a_consumer_that_confirms_and_keeps_polling_does_not_hold_up_anothers_timer() {
    let (w, _s, _, mut a, mut b) = beside_a_timer("confirming-timer");
    assert_eq!(drain(&mut a).len(), 1);
    b_is_woken_while_a_polls(&w, &mut a, &mut b);
}

fn store_with(backend: Backend, name: &str, queue: usize) -> (Store, ManualClock) {
    let clock = ManualClock::new(start());
    let mut config = config_on(backend, name, &clock);
    config.limits.consumer_queue = queue;
    (block_on(Store::open(config)).unwrap(), clock)
}

fn unconfirmed(s: &Store, name: &str) -> usize {
    s.consumer_stats(name).unwrap().unconfirmed
}

fn ids(c: &mut Consumer) -> Vec<DeliveryId> {
    ready(c).iter().map(|d| d.id).collect()
}

/// Whether `next` waits, leaving its waker registered.
fn next_waits(c: &mut Consumer, woken: &Arc<Flag>) -> bool {
    poll_once(std::pin::pin!(c.next()), woken).is_pending()
}

#[test]
fn nothing_is_delivered_past_the_unconfirmed_bound_until_a_confirmation_on_both_backends() {
    for b in BACKENDS {
        let (s, clock) = store_with(b, "bound-facts", 4);
        let g = block_on(s.define_series(gauge("plant/a/power"))).unwrap();
        let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
        block_on(c.route(Funnel::facts(Select::All))).unwrap();
        let (mut emitted, mut got) = (Vec::new(), Vec::new());
        for i in 0..8 {
            let ack = block_on(s.emit(&[num(g, i, 1.0)])).unwrap();
            let Some(Outcome::Recorded { position, .. }) = ack.outcomes.first() else {
                panic!("{ack:?}")
            };
            emitted.push(DeliveryId::Fact(*position));
            clock.advance(Duration::from_secs(1));
            got.extend(ids(&mut c));
            assert_eq!(got.len(), emitted.len().min(4), "{b:?}");
            assert_eq!(unconfirmed(&s, "c"), got.len(), "{b:?}");
        }
        let woken = Arc::new(Flag::default());
        assert!(next_waits(&mut c, &woken), "{b:?}");
        woken.take();
        block_on(c.confirm(got[0])).unwrap();
        assert!(woken.take(), "{b:?}");
        assert_eq!(unconfirmed(&s, "c"), 3, "{b:?}");
        got.extend(ids(&mut c));
        assert_eq!((got.len(), unconfirmed(&s, "c")), (5, 4), "{b:?}");
        block_on(c.confirm(got[4])).unwrap();
        got.extend(ids(&mut c));
        assert_eq!(got, emitted, "{b:?}");
        block_on(s.shutdown()).unwrap();
    }
}

#[test]
fn gate_transitions_count_towards_the_bound_on_both_backends() {
    let mut runs = Vec::new();
    for b in BACKENDS {
        let (s, clock) = store_with(b, "bound-gate", 2);
        let g = block_on(s.define_series(gauge("plant/a/power"))).unwrap();
        let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
        block_on(c.watch("moved", Gate::change(Input::value(g)).deadband(5.0))).unwrap();
        // The state it starts in.
        assert_eq!(drain(&mut c).len(), 1, "{b:?}");
        let mut got = Vec::new();
        for i in 0..4 {
            block_on(s.emit(&[num(g, i, i as f64 * 10.0)])).unwrap();
            clock.advance(Duration::from_secs(1));
            got.extend(ids(&mut c));
        }
        assert_eq!((got.len(), unconfirmed(&s, "c")), (2, 2), "{b:?}");
        assert!(next_waits(&mut c, &Arc::default()), "{b:?}");
        block_on(c.confirm(got[0])).unwrap();
        got.extend(ids(&mut c));
        assert_eq!((got.len(), unconfirmed(&s, "c")), (3, 2), "{b:?}");
        block_on(c.confirm(got[2])).unwrap();
        got.extend(ids(&mut c));
        assert_eq!((got.len(), unconfirmed(&s, "c")), (4, 1), "{b:?}");
        assert!(got.iter().all(|d| matches!(d, DeliveryId::Transition(_))));
        block_on(s.shutdown()).unwrap();
        runs.push(got);
    }
    assert_eq!(runs[0], runs[1]);
}

/// Q-13306.
#[test]
fn the_parts_of_one_resync_are_handed_out_past_the_bound() {
    for b in BACKENDS {
        let (s, _clock) = store_with(b, "bound-parts", 1);
        let series: Vec<SeriesId> = (0..300)
            .map(|i| block_on(s.define_series(gauge(&format!("plant/s{i}/power")))).unwrap())
            .collect();
        let c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
        block_on(c.route(Funnel::facts(Select::Ids(series.clone())))).unwrap();
        drop(c);
        let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
        let parts = ready(&mut c);
        assert_eq!(
            parts
                .iter()
                .map(|d| resync(d).map(|r| r.last))
                .collect::<Vec<_>>(),
            [Some(false), Some(true)],
            "{b:?}"
        );
        assert_eq!(unconfirmed(&s, "c"), 2, "{b:?}");
        for i in 0..2 {
            block_on(s.emit(&[num(series[0], i, 1.0)])).unwrap();
        }
        assert!(c.try_next().unwrap().is_none(), "{b:?}");
        block_on(c.confirm(parts[1].id)).unwrap();
        assert_eq!(unconfirmed(&s, "c"), 0, "{b:?}");
        for _ in 0..2 {
            let [d] = &ready(&mut c)[..] else {
                panic!("{b:?}")
            };
            assert!(matches!(d.kind, DeliveryKind::Fact(_)), "{b:?}");
            block_on(c.confirm(d.id)).unwrap();
        }
        assert!(c.try_next().unwrap().is_none(), "{b:?}");
        block_on(s.shutdown()).unwrap();
    }
}
