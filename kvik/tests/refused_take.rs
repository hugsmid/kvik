//! A refused `Store::consumer` changes nothing (`docs/api.md` Consuming).

mod common;

use common::world::{World, gauge};
use common::{block_on, config_on, start};
use kvik::env::ManualClock;
use kvik::{Backend, ConsumerError, Select, Start, Store};

#[test]
fn a_take_refused_for_its_slot_changes_nothing() {
    let w = World::quiet("refused-slot");
    let mut config = w.config();
    config.limits.max_consumers = 1;
    let s = block_on(Store::open(config)).unwrap();
    let g = block_on(s.define_series(gauge("plant/a/power"))).unwrap();
    let a = block_on(s.consumer("a", Start::Now, Select::None)).unwrap();
    let before = s.stats().log.durable;
    let r = block_on(s.consumer("b", Start::Now, Select::Ids(vec![g])));
    assert!(matches!(r, Err(ConsumerError::TooManyConsumers(1))));
    assert_eq!(s.stats().log.durable, before);
    drop(a);
    block_on(s.shutdown()).unwrap();
    drop(s);
    // With the limit raised nothing is known of `b`, whose first take has nothing to forget.
    let s = w.open();
    assert_eq!(s.consumer_stats("b"), None);
    let mut b = block_on(s.consumer("b", Start::Now, Select::Ids(vec![g]))).unwrap();
    assert!(b.try_next().unwrap().is_none(), "no resync");
    drop(b);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_take_refused_for_its_slot_leaves_no_consumer_on_the_model_backend() {
    let clock = ManualClock::new(start());
    let mut config = config_on(Backend::Model, "refused-slot-model", &clock);
    config.limits.max_consumers = 1;
    let s = block_on(Store::open(config)).unwrap();
    let _a = block_on(s.consumer("a", Start::Now, Select::None)).unwrap();
    let r = block_on(s.consumer("b", Start::Now, Select::None));
    assert!(matches!(r, Err(ConsumerError::TooManyConsumers(1))));
    assert_eq!(s.consumer_stats("b"), None);
}
