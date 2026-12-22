//! Several keys at the edges of their values at once.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use kvik::{Funnel, OpenError, Select, SeriesId, Start};
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::common::durable::{gauge, num};
use super::common::{BACKENDS, block_on, forget_env};
use super::{Set, in_range, open, out_of_range, used};

static CASE: AtomicU64 = AtomicU64::new(0);
static TAKEN: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);

/// `Err` with the key that refused the configuration; `Ok` once a store opened with it has worked and stopped.
fn run(b: kvik::Backend, name: &str, set: &Set) -> Result<(), &'static str> {
    let (s, clock) = match open(b, name, set) {
        Ok(opened) => opened,
        Err(OpenError::Config { key, .. }) => return Err(key),
        Err(e) => panic!("{b:?}: {e}"),
    };
    if let Ok(mut c) = block_on(s.consumer("c", Start::Now, Select::None)) {
        block_on(c.route(Funnel::facts(Select::All))).unwrap();
        while let Some(d) = c.try_next().unwrap() {
            block_on(c.confirm(d.id)).unwrap();
        }
        let id: SeriesId = block_on(s.define_series(gauge("p/g/a"))).unwrap();
        block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
        clock.advance(Duration::from_secs(5));
        let d = c.try_next().unwrap().expect("the reading");
        block_on(c.confirm(d.id)).unwrap();
    }
    used(name, &s, &clock);
    Ok(())
}

type Draw = (u8, prop::sample::Index, prop::sample::Index);

/// Each draw is a table, of which one in four is of values out of range, a key of it and a value of the key.
fn draws() -> impl Strategy<Value = Vec<Draw>> {
    let index = any::<prop::sample::Index>;
    prop::collection::vec((0u8..4, index(), index()), 1..4)
}

#[test]
fn an_edge_configuration_opens_or_names_its_key() {
    // The model backend keeps each case's store in memory for the life of the process.
    let cases = ProptestConfig::default().cases.min(2_048);
    let config = ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    let ran = TestRunner::new(config).run(&draws(), |draws| {
        let case = CASE.fetch_add(1, Ordering::Relaxed);
        let mut keys = Vec::new();
        let mut sets = Vec::new();
        for (table, key, value) in &draws {
            let mut table = match table {
                0 => out_of_range(),
                _ => in_range(),
            };
            let (key, mut values) = table.swap_remove(key.index(table.len()));
            let at = value.index(values.len());
            keys.push((key, at));
            sets.push(values.swap_remove(at));
        }
        let set: Set = Box::new(move |c| sets.iter().for_each(|s| s(c)));
        let got = BACKENDS.map(|b| {
            let name = format!("edge-keys-{case}-{b:?}");
            let got = catch_unwind(AssertUnwindSafe(|| run(b, &name, &set)));
            forget_env(&name);
            got.unwrap_or_else(|_| panic!("{b:?} panicked with {keys:?}"))
        });
        assert_eq!(got[0], got[1], "model, then durable: {keys:?}");
        let count = if got[0].is_ok() { &TAKEN } else { &REFUSED };
        count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    });
    ran.unwrap_or_else(|e| panic!("{e}"));
    let [taken, refused] = [&TAKEN, &REFUSED].map(|n| n.load(Ordering::Relaxed));
    println!("opened {taken}, refused {refused}");
    assert!(cases < 64 || (taken > 0 && refused > 0));
}
