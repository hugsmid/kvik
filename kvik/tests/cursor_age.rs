//! `ConsumerStats.cursor_age` on both backends: the time since the commit of the first batch the consumer has not
//! confirmed (Q-13033, Q-13679).

mod common;

use std::time::Duration;

use common::block_on;
use common::world::{World, drain, gauge, num};
use kvik::{
    Backend, Condition, DeliveryKind, Funnel, Gate, Input, Level, Select, Start, Store, Timestamp,
};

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

/// Live, a new consumer counts from the first batch it is sent, not from its own route; reading from the log's
/// beginning, from the first batch there, the series' definition.
#[test]
fn a_consumer_that_never_confirmed_has_the_age_of_the_first_batch() {
    for b in BOTH {
        for (start, sent, later) in [(Start::Now, 0, 2), (Start::Time(Timestamp(0)), 12, 14)] {
            let w = World::quiet(&format!("cursor-age-new-{sent}"));
            let s = block_on(Store::open(w.config().backend(b))).unwrap();
            let g = block_on(s.define_series(gauge("plant/a/power"))).unwrap();
            w.clock.advance(Duration::from_secs(5));
            let c = block_on(s.consumer("log", start, Select::None)).unwrap();
            let age = || s.consumer_stats("log").unwrap().cursor_age;
            block_on(c.route(Funnel::facts(Select::All))).unwrap();
            w.clock.advance(Duration::from_secs(7));
            block_on(s.emit(&[num(g, 0, 1.0)])).unwrap();
            s.tick().unwrap();
            assert_eq!(age(), secs(sent), "{b:?}, {start:?}");
            w.clock.advance(Duration::from_secs(2));
            assert_eq!(age(), secs(later), "{b:?}, {start:?}");
            block_on(s.shutdown()).unwrap();
        }
    }
}

/// The consumer's funnel, condition or gate matches one of two series; the other one is written for an hour.
#[test]
fn a_consumer_with_nothing_unconfirmed_has_age_zero_whatever_else_is_written() {
    for b in BOTH {
        for way in ["facts", "condition", "gate"] {
            let at = format!("{b:?}, {way}");
            let w = World::quiet(&format!("cursor-age-narrow-{way}"));
            let s = block_on(Store::open(w.config().backend(b))).unwrap();
            let a = block_on(s.define_series(gauge("plant/a/power"))).unwrap();
            let other = block_on(s.define_series(gauge("plant/b/power"))).unwrap();
            let mut c = block_on(s.consumer("log", Start::Now, Select::None)).unwrap();
            if way == "gate" {
                let gate = Gate::levels(Input::value(a), [Level::above(40.0)]);
                block_on(c.watch("high", gate)).unwrap();
            } else {
                let mut funnel = Funnel::facts(Select::Ids(vec![a]));
                funnel.condition = (way == "condition").then(|| Condition::above(40.0));
                block_on(c.route(funnel)).unwrap();
            }
            let emit = |id, t, v| {
                block_on(s.emit(&[num(id, t, v)])).unwrap();
                s.tick().unwrap();
            };
            let st = || s.consumer_stats("log").unwrap();
            let age = || st().cursor_age;
            emit(a, 0, 1.0);
            drain(&mut c);
            emit(other, 1, 1.0);
            w.clock.advance(Duration::from_secs(3_600));
            emit(other, 3_600, 1.0);
            assert!(!st().catching_up);
            assert_eq!(age(), secs(0), "{at}: nothing to take");
            emit(a, 3_601, 50.0);
            assert_eq!(age(), secs(0), "{at}: queued");
            w.clock.advance(Duration::from_secs(2));
            emit(other, 3_602, 1.0);
            assert_eq!(age(), secs(2), "{at}: queued for two seconds");
            let d = c.try_next().unwrap().unwrap();
            assert_eq!(age(), secs(2), "{at}: taken, not confirmed");
            block_on(c.confirm(d.id)).unwrap();
            assert_eq!(age(), secs(0), "{at}: confirmed");
            block_on(s.shutdown()).unwrap();
        }
    }
}

/// The timer's delivery has the position of the last batch, which the cursor is at.
#[test]
fn a_timer_s_delivery_at_the_cursor_does_not_make_the_batch_there_count_again() {
    for b in BOTH {
        let w = World::quiet("cursor-age-timer");
        let s = block_on(Store::open(w.config().backend(b))).unwrap();
        let a = block_on(s.define_series(gauge("plant/a/power"))).unwrap();
        let mut c = block_on(s.consumer("log", Start::Now, Select::None)).unwrap();
        let mut stale = Funnel::facts(Select::Ids(vec![a]));
        stale.condition = Some(Condition::stale_for(Duration::from_secs(60)));
        block_on(c.route(Funnel::facts(Select::Ids(vec![a])))).unwrap();
        block_on(c.route(stale)).unwrap();
        block_on(s.emit(&[num(a, 0, 1.0)])).unwrap();
        drain(&mut c);
        w.clock.advance(Duration::from_secs(3_600));
        s.tick().unwrap();
        let d = c.try_next().unwrap().unwrap();
        assert!(matches!(d.kind, DeliveryKind::Trigger(_)), "{d:?}");
        let st = s.consumer_stats("log").unwrap();
        assert_eq!((st.cursor, st.cursor_age), (d.position, secs(0)), "{b:?}");
        block_on(s.shutdown()).unwrap();
    }
}

/// A resync stands for every position since the cursor.
#[test]
fn an_unconfirmed_resync_has_the_age_of_the_first_batch_above_the_cursor() {
    for b in BOTH {
        let w = World::quiet("cursor-age-resync");
        let s = block_on(Store::open(w.config().backend(b))).unwrap();
        let a = block_on(s.define_series(gauge("plant/a/power"))).unwrap();
        let other = block_on(s.define_series(gauge("plant/b/power"))).unwrap();
        let take = || block_on(s.consumer("log", Start::Now, Select::None)).unwrap();
        let mut c = take();
        block_on(c.route(Funnel::facts(Select::Ids(vec![a])))).unwrap();
        block_on(s.emit(&[num(a, 0, 1.0)])).unwrap();
        drain(&mut c);
        block_on(s.emit(&[num(other, 1, 1.0)])).unwrap();
        w.clock.advance(Duration::from_secs(5));
        block_on(s.emit(&[num(other, 5, 1.0)])).unwrap();
        drop(c);
        let mut c = take();
        let st = || s.consumer_stats("log").unwrap();
        assert!(st().catching_up);
        assert_eq!(st().cursor_age, secs(5), "{b:?}: catching up");
        let d = c.try_next().unwrap().unwrap();
        assert!(matches!(d.kind, DeliveryKind::Resync(_)), "{d:?}");
        assert!(!st().catching_up);
        assert_eq!(st().cursor_age, secs(5), "{b:?}: taken, not confirmed");
        block_on(c.confirm(d.id)).unwrap();
        assert_eq!(st().cursor_age, secs(0), "{b:?}");
        block_on(s.shutdown()).unwrap();
    }
}
