//! A session left uncalled past `cut_max_age`, closed at its own next call with no other call before it (Q-1013).

use std::time::Duration;

use super::Hook;
use super::tests::{TICK, World, apply, emit, gauge, kinds, tail_all, watched};
use crate::config::ReaderConfig;
use crate::durable::tests::block_on;
use crate::read::{LiveOptions, Query, Selection, SessionOptions};
use crate::time::Timestamp;
use crate::types::{Reading, Value};
use crate::{LiveSession, Reader};

const AGE: Duration = Duration::from_secs(60);

/// A reader process whose sessions close after [`AGE`].
fn far(w: &World) -> Reader {
    let c = ReaderConfig::new(&w.dir).env(w.env.clone());
    Reader::open(c.cut_max_age(AGE)).unwrap()
}

fn next(s: &mut LiveSession) -> Vec<&'static str> {
    let b = s.next(Duration::ZERO).unwrap();
    b.map_or(Vec::new(), |b| kinds(&b))
}

#[test]
fn a_session_left_past_the_cut_age_is_closed_idle_when_its_own_next_is_the_first_call() {
    let w = World::new("idle-own");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let r = far(&w);
    let (mut session, ..) = watched(&r, LiveOptions::default());
    w.clock.advance(AGE + Duration::from_nanos(1));
    emit(&w, &s, id, 1.0);
    let b = session.next(Duration::ZERO).unwrap().unwrap();
    assert_eq!(kinds(&b), ["closed", "closed"]);
    assert_eq!(b.now, w.clock.wall());
    assert_eq!(b.durable, r.refresh().unwrap().durable);
    assert_eq!(r.durable().unwrap().unwrap().hub().held(), (0, 0, 0));
    w.clock.advance(TICK);
    assert!(next(&mut session).is_empty());
    session.open(tail_all(), LiveOptions::default()).unwrap();
    assert_eq!(next(&mut session), ["opened"]);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_session_called_after_exactly_the_cut_age_goes_on() {
    let w = World::new("idle-exact");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let (mut session, ..) = watched(&far(&w), LiveOptions::default());
    for k in 0..2 {
        w.clock.advance(AGE);
        emit(&w, &s, id, f64::from(k));
        let got = next(&mut session);
        assert!(got.contains(&"appended"), "{got:?}");
    }
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_session_left_alone_on_a_quiet_store_of_the_writers_process_is_closed_idle_inside_its_interval()
{
    let w = World::new("idle-writer");
    let s = w.open();
    block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let age = ReaderConfig::new("").cut_max_age;
    for interval in [TICK, 4 * age] {
        let opts = SessionOptions::new(interval, TICK);
        let mut session = s.reader().session_with(opts).unwrap();
        session.open(tail_all(), LiveOptions::default()).unwrap();
        assert_eq!(next(&mut session), ["opened"]);
        w.clock.advance(age + TICK);
        assert_eq!(next(&mut session), ["closed"], "{interval:?}");
    }
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_session_left_alone_in_its_catch_up_is_closed_idle() {
    let w = World::new("idle-catch-up");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    for k in 0..4 {
        w.clock.advance(TICK);
        emit(&w, &s, id, f64::from(k));
    }
    let mut session = far(&w).session();
    let q = Query::Tail {
        sel: Selection::all(),
        start: crate::Start::Time(Timestamp(0)),
    };
    session.open(q, LiveOptions::default().max_rows(1)).unwrap();
    assert_eq!(next(&mut session), ["opened", "appended"]);
    w.clock.advance(AGE + TICK);
    assert_eq!(next(&mut session), ["closed"]);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn one_next_that_waits_past_the_cut_age_is_not_closed() {
    let w = World::new("idle-one-next");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let r = far(&w);
    let (mut session, _, t, mut held) = watched(&r, LiveOptions::default());
    // Past the second in which a poll reads the mark alone.
    w.clock.advance(Duration::from_secs(2));
    // The first turn finds nothing; as it ends the clock passes the age, and a reading comes for the second.
    let (clock, store) = (w.clock.clone(), s.clone());
    session.durable_mut().unwrap().before_advance = Hook(Some(Box::new(move || {
        clock.advance(2 * AGE);
        let r = Reading::new(id, clock.wall(), Value::F64(1.0));
        block_on(store.emit(&[r])).unwrap();
    })));
    let b = session.next(Duration::from_secs(20)).unwrap().unwrap();
    apply(&mut held, &b);
    assert!(!held[&t].closed);
    assert_eq!(held[&t].tail.len(), 1);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn an_idle_session_whose_view_fails_is_closed_by_the_next_call() {
    let w = World::new("idle-failed");
    let s = w.open();
    block_on(s.define_series(gauge("a/b/power"))).unwrap();
    block_on(s.shutdown()).unwrap();
    let (mut session, ..) = watched(&far(&w), LiveOptions::default());
    w.clock.advance(AGE + TICK);
    let mark = w.dir.join("log").join("MARK");
    let kept = w.fs.read(&mark).unwrap();
    w.fs.poke(&mark, 0, &vec![0xff; kept.len()]);
    assert!(session.next(Duration::ZERO).is_err());
    w.fs.poke(&mark, 0, &kept);
    assert_eq!(next(&mut session), ["closed", "closed"]);
}
