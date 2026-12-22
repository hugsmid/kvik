//! `ConsumerStats.cursor_age` on both backends: the time since the commit of the first batch above the cursor (Q-13033,
//! Q-13679).

mod common;

use std::time::Duration;

use common::block_on;
use common::world::{World, drain, gauge, num};
use kvik::{Backend, Funnel, Select, Start, Store, Timestamp};

const BOTH: [Backend; 2] = [Backend::Durable, Backend::Model];

fn secs(n: u64) -> Option<Duration> {
    Some(Duration::from_secs(n))
}

#[test]
fn the_age_of_a_cursor_grows_until_the_consumer_confirms() {
    for b in BOTH {
        let w = World::quiet("cursor-age");
        let s = block_on(Store::open(w.config().backend(b))).unwrap();
        let g = block_on(s.define_series(gauge("plant/a/power"))).unwrap();
        let mut c = block_on(s.consumer("log", Start::Now, Select::None)).unwrap();
        block_on(c.route(Funnel::facts(Select::All))).unwrap();
        let age = || s.consumer_stats("log").unwrap().cursor_age;
        let two = |t| block_on(s.emit(&[num(g, t, 1.0), num(g, t + 1, 1.0)])).unwrap();
        two(0);
        drain(&mut c);
        assert_eq!(age(), secs(0), "{b:?}: at the head");
        w.clock.advance(Duration::from_secs(5));
        assert_eq!(age(), secs(0), "{b:?}: still at the head");
        two(10);
        assert_eq!(age(), secs(0), "{b:?}: the idle time does not count");
        w.clock.advance(Duration::from_secs(3));
        assert_eq!(age(), secs(3), "{b:?}");
        two(20);
        let first = c.try_next().unwrap().unwrap();
        assert_eq!(age(), secs(3), "{b:?}: taken, not confirmed");
        block_on(c.confirm(first.id)).unwrap();
        assert_eq!(age(), secs(3), "{b:?}: inside the same batch");
        w.clock.advance(Duration::from_secs(1));
        let second = c.try_next().unwrap().unwrap();
        block_on(c.confirm(second.id)).unwrap();
        assert_eq!(age(), secs(1), "{b:?}: the batch after it");
        drain(&mut c);
        assert_eq!(age(), secs(0), "{b:?}: at the head again");
        block_on(s.shutdown()).unwrap();
    }
}

#[test]
fn an_idle_hour_before_a_batch_is_not_time_behind() {
    for b in BOTH {
        let w = World::quiet("cursor-age-idle");
        let s = block_on(Store::open(w.config().backend(b))).unwrap();
        let g = block_on(s.define_series(gauge("plant/a/power"))).unwrap();
        let mut c = block_on(s.consumer("log", Start::Now, Select::None)).unwrap();
        block_on(c.route(Funnel::facts(Select::All))).unwrap();
        block_on(s.emit(&[num(g, 0, 1.0)])).unwrap();
        drain(&mut c);
        w.clock.advance(Duration::from_secs(3_600));
        block_on(s.emit(&[num(g, 3_600, 1.0)])).unwrap();
        s.tick().unwrap();
        let age = || s.consumer_stats("log").unwrap().cursor_age;
        assert_eq!(age(), secs(0), "{b:?}");
        w.clock.advance(Duration::from_secs(2));
        assert_eq!(age(), secs(2), "{b:?}");
        block_on(s.shutdown()).unwrap();
    }
}

/// The first batch above a new consumer's start holds its route; above the log's beginning, the series' definition.
#[test]
fn a_consumer_that_never_confirmed_has_the_age_of_the_first_batch() {
    for b in BOTH {
        for (start, first) in [(Start::Now, 7), (Start::Time(Timestamp(0)), 7 + 5)] {
            let w = World::quiet(&format!("cursor-age-new-{first}"));
            let s = block_on(Store::open(w.config().backend(b))).unwrap();
            let g = block_on(s.define_series(gauge("plant/a/power"))).unwrap();
            w.clock.advance(Duration::from_secs(5));
            let c = block_on(s.consumer("log", start, Select::None)).unwrap();
            let age = || s.consumer_stats("log").unwrap().cursor_age;
            block_on(c.route(Funnel::facts(Select::All))).unwrap();
            s.tick().unwrap();
            assert_eq!(age(), secs(first - 7), "{b:?}, {start:?}");
            w.clock.advance(Duration::from_secs(7));
            block_on(s.emit(&[num(g, 0, 1.0)])).unwrap();
            s.tick().unwrap();
            assert_eq!(age(), secs(first), "{b:?}, {start:?}");
            block_on(s.shutdown()).unwrap();
        }
    }
}
