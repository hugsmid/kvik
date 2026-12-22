//! The bound on unconfirmed deliveries (`docs/spec.md` §4 Consumer state): what a consumer at it is given, and that
//! it holds up no other consumer.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::world::{World, drain, gauge, num, ready, resync};
use common::{Flag, block_on, poll_once};
use kvik::{Condition, Consumer, Funnel, Select, SeriesId, Start, Store};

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
