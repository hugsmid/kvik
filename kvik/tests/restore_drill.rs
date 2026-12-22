//! Gate 8.4: a store backs itself up, releases its log, and a restore of its bucket reads the same (spec §8 Restore,
//! Restore drill). Public API, real files, the S3 sink over an in-memory bucket.

mod common;
#[path = "restore_drill/support.rs"]
mod support;

use std::time::Duration;

use common::durable::{gauge, num};
use kvik::Store;

use support::{Rig, block_on, state};

#[test]
fn e24_a_timed_seal_covers_every_position_acknowledged_before_it() {
    let r = Rig::new("e24");
    let s = r.open("a");
    let id = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    let mut t = 0;
    for calls in [1, 7, 40] {
        let mut last = None;
        for _ in 0..calls {
            t += 1;
            last = block_on(s.emit(&[num(id, t, t as f64)])).unwrap().last();
        }
        // The manual clock stands still: only real time seals.
        r.wait_sealed("a", &s, last.unwrap());
    }
    block_on(s.shutdown()).unwrap();
}

/// Q-12786: the environment's clock moves no seal, so a test on it seals by a short real interval.
#[test]
fn the_environment_clock_seals_nothing() {
    let r = Rig::new("env-clock");
    let s = block_on(Store::open(r.config("a", Duration::from_secs(3_600)))).unwrap();
    let id = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
    r.clock.advance(Duration::from_secs(2 * 3_600));
    s.tick().unwrap();
    block_on(s.emit(&[num(id, 1, 1.0)])).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(r.sealed("a").is_empty(), "{}", state(&s));
    block_on(s.shutdown()).unwrap();
}
