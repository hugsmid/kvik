//! Live rolling `Window` (QE-7): idle reads doing no work, a source range above the grant never shown as the window,
//! a window too wide for one grant refused at open, and every other window `NotLive`.

use std::collections::BTreeMap;
use std::time::Duration;

use super::charts_model::chart_is_static;
use super::tests::{Held, S, TICK, World, apply, gauge};
use crate::durable::tests::block_on;
use crate::durable::windows::sourced::{ASKED, EXPIRED, FAIL, ROOM};
use crate::error::QueryError;
use crate::read::{
    Aggregate, Answer, CalendarWindow, LiveEvent, LiveId, LiveOptions, Query, Updated, Window,
};
use crate::time::{Span, TimeRange, Timestamp};
use crate::types::{Reading, SeriesId, Value};
use crate::{LiveSession, Store};

fn asked() -> u64 {
    ASKED.with(std::cell::Cell::get)
}

fn put(w: &World, s: &Store, id: SeriesId, secs: i64, v: f64) {
    let r = Reading::new(id, Timestamp(w.clock.wall().0 + secs * S), Value::F64(v));
    block_on(s.emit(&[r])).unwrap();
}

fn rolling(id: SeriesId, secs: u64) -> Query {
    Query::Window {
        series: id,
        window: Window::rolling(Duration::from_secs(secs)),
        aggregate: Aggregate::Avg,
    }
}

fn store_with(w: &World, n: usize) -> (Store, Vec<SeriesId>) {
    let s = w.open();
    let ids = (0..n)
        .map(|k| block_on(s.define_series(gauge(&format!("h/w{k}/power")))).unwrap())
        .collect();
    (s, ids)
}

fn batch(w: &World, s: &mut LiveSession, held: &mut BTreeMap<LiveId, Held>) -> crate::UpdateBatch {
    w.clock.advance(TICK);
    let b = s.next(Duration::ZERO).unwrap().expect("a batch");
    apply(held, &b);
    b
}

fn is_static(s: &Store, q: &Query, h: &Held) {
    chart_is_static(&s.reader().snapshot().unwrap(), q, h);
}

#[test]
fn an_idle_rolling_window_makes_no_source_request_and_one_judged_again_folds_with_few() {
    let w = World::new("window-idle");
    let (s, ids) = store_with(&w, 2);
    for k in 0..40 {
        put(&w, &s, ids[0], -k * 30, k as f64);
    }
    let q = rolling(ids[0], 3_600);
    let mut session = s.reader().session();
    let id = session.open(q.clone(), LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    batch(&w, &mut session, &mut held);
    is_static(&s, &q, &held[&id]);
    let before = asked();
    put(&w, &s, ids[1], 0, 3.0);
    // The other series' fact makes a batch at the same `now`: the window reads nothing.
    let b = session.next(Duration::ZERO).unwrap();
    assert!(b.is_none_or(|b| b.events.iter().all(|(x, _)| *x != id)));
    assert!(session.next(Duration::ZERO).unwrap().is_none());
    assert_eq!(asked(), before, "an idle window asks its source nothing");
    put(&w, &s, ids[0], 0, 9.0);
    let b = batch(&w, &mut session, &mut held);
    assert!(
        b.events
            .iter()
            .any(|(x, e)| *x == id && matches!(e, LiveEvent::Updated(Updated::Window { .. })))
    );
    assert!(
        asked() - before <= 3,
        "the fold reads its edges and the touched time only"
    );
    is_static(&s, &q, &held[&id]);
}

#[test]
fn a_source_range_above_the_grant_is_never_shown_and_the_window_opens_again_once_it_fits() {
    let w = World::new("window-grant");
    let (s, ids) = store_with(&w, 1);
    for k in 0..20 {
        put(&w, &s, ids[0], -k * 10, k as f64);
    }
    let q = rolling(ids[0], 900);
    let mut session = s.reader().session();
    let id = session.open(q.clone(), LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    batch(&w, &mut session, &mut held);
    assert!(held[&id].window.is_some());
    ROOM.with(|c| c.set(Some(0)));
    put(&w, &s, ids[0], 0, 50.0);
    let b = batch(&w, &mut session, &mut held);
    ROOM.with(|c| c.set(None));
    let [(_, LiveEvent::Corrected { series, rows, .. })] = b.events.as_slice() else {
        panic!("{:?}", b.events);
    };
    assert_eq!((*series, rows.len()), (ids[0], 0));
    assert!(
        held[&id].window.is_none(),
        "no partial window is held as current"
    );
    let b = batch(&w, &mut session, &mut held);
    assert!(matches!(
        b.events.as_slice(),
        [(_, LiveEvent::Opened(Answer::Window(_)))]
    ));
    is_static(&s, &q, &held[&id]);
}

#[test]
fn a_rolling_window_whose_readings_pass_one_grant_is_too_large_at_open() {
    let w = World::new("window-too-large");
    let (s, ids) = store_with(&w, 1);
    for k in 0..4 {
        put(&w, &s, ids[0], -k, 1.0);
    }
    let mut session = s.reader().session();
    ROOM.with(|c| c.set(Some(2 * std::mem::size_of::<crate::fold::Reading>() as u64)));
    let wide = session.open(rolling(ids[0], 60), LiveOptions::default());
    let narrow = session.open(rolling(ids[0], 1), LiveOptions::default());
    ROOM.with(|c| c.set(None));
    assert!(
        matches!(wide, Err(QueryError::WindowTooLarge { readings: 3.., .. })),
        "{wide:?}"
    );
    assert!(narrow.is_ok(), "{narrow:?}");
}

#[test]
fn every_window_but_a_rolling_one_is_not_live() {
    let w = World::new("window-not-live");
    let (s, ids) = store_with(&w, 1);
    let mut session = s.reader().session();
    let t = Timestamp(w.clock.wall().0);
    for window in [
        Window::Absolute(TimeRange::new(Timestamp(t.0 - 60 * S), t)),
        Window::Relative {
            start: Span(-60 * S),
            end: Span(-S),
        },
        Window::Relative {
            start: Span(-60 * S),
            end: Span(60 * S),
        },
        Window::Calendar {
            window: CalendarWindow::SinceMidnight,
            zone: None,
        },
    ] {
        let q = Query::Window {
            series: ids[0],
            window,
            aggregate: Aggregate::Avg,
        };
        let e = session.open(q, LiveOptions::default());
        assert!(
            matches!(
                e,
                Err(QueryError::NotLive {
                    shape: "Window",
                    ..
                })
            ),
            "{e:?}"
        );
    }
}

#[test]
fn a_lagged_rolling_window_drops_its_fold_and_opens_equal_to_the_static_read() {
    let w = World::new("window-lagged");
    let (s, ids) = store_with(&w, 1);
    put(&w, &s, ids[0], -30, 1.0);
    let r = w.reader();
    let q = rolling(ids[0], 900);
    let mut session = r.session();
    let o = LiveOptions::default().max_backlog(5, 1 << 30);
    let id = session.open(q.clone(), o).unwrap();
    session.open(super::tests::tail_all(), o).unwrap();
    let mut held = BTreeMap::new();
    batch(&w, &mut session, &mut held);
    w.clock.advance(Duration::from_secs(1));
    for k in 0..10 {
        put(&w, &s, ids[0], -k * 7 - 2, 100.0 + k as f64);
        r.refresh().unwrap();
    }
    let (mut opened, mut at) = (0, 0);
    for _ in 0..8 {
        w.clock.advance(TICK);
        let Some(b) = session.next(Duration::ZERO).unwrap() else {
            break;
        };
        apply(&mut held, &b);
        at = b.now.0;
        opened += b
            .events
            .iter()
            .filter(|(x, e)| *x == id && matches!(e, LiveEvent::Opened(_)))
            .count();
    }
    assert_eq!(opened, 1, "a lag opens the window again");
    // The window as of the last batch's `now`, which the consumer holds until the next (Q-11830).
    let fixed = Query::Window {
        series: ids[0],
        window: Window::Absolute(TimeRange::new(Timestamp(at - 900 * S), Timestamp(at))),
        aggregate: Aggregate::Avg,
    };
    let crate::read::ReadAnswer::Window(want) = r.snapshot().unwrap().read(&fixed).unwrap() else {
        unreachable!()
    };
    assert_eq!(held[&id].window.as_ref(), Some(&want));
}

/// The first batch of `session`, or `None` if none came within 20 s.
fn first_batch_within(mut session: LiveSession) -> Option<bool> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let b = session.next(Duration::ZERO).unwrap();
        let _ = tx.send(b.is_some());
    });
    rx.recv_timeout(Duration::from_secs(20)).ok()
}

#[test]
fn a_rolling_window_at_the_least_memory_cap_gives_a_batch() {
    let w = World::new("window-least");
    let (s, ids) = store_with(&w, 1);
    for k in 0..20 {
        put(&w, &s, ids[0], -k * 10, k as f64);
    }
    let r = crate::Reader::open(
        crate::ReaderConfig::new(&w.dir)
            .env(w.env.clone())
            .memory(crate::durable::LEAST_MEMORY),
    )
    .unwrap();
    let mut session = r.session();
    session
        .open(rolling(ids[0], 900), LiveOptions::default())
        .unwrap();
    w.clock.advance(TICK);
    assert_eq!(first_batch_within(session), Some(true));
}

#[test]
fn a_rolling_window_beside_another_held_grant_gives_a_batch() {
    let w = World::new("window-shelf");
    let (s, ids) = store_with(&w, 1);
    for k in 0..20 {
        put(&w, &s, ids[0], -k * 10, k as f64);
    }
    let r = w.reader();
    let d = r.durable().unwrap().unwrap();
    let other = d.memory().admit();
    let mut session = r.session();
    session
        .open(rolling(ids[0], 900), LiveOptions::default())
        .unwrap();
    w.clock.advance(TICK);
    let got = first_batch_within(session);
    drop(other);
    assert_eq!(got, Some(true));
}

#[test]
fn a_failed_source_read_ends_next_with_the_error() {
    let w = World::new("window-fail");
    let (s, ids) = store_with(&w, 1);
    put(&w, &s, ids[0], -30, 1.0);
    let mut session = s.reader().session();
    session
        .open(rolling(ids[0], 900), LiveOptions::default())
        .unwrap();
    w.clock.advance(TICK);
    FAIL.with(|c| c.set(true));
    let got = session.next(Duration::ZERO);
    FAIL.with(|c| c.set(false));
    assert!(matches!(got, Err(QueryError::Io { .. })), "{got:?}");
}

#[test]
fn a_failed_read_drops_the_fold_so_the_next_batch_matches_the_static_read() {
    let w = World::new("window-fail-fold");
    let (s, ids) = store_with(&w, 1);
    for k in 0..20 {
        put(&w, &s, ids[0], -k * 10, k as f64);
    }
    let r = w.reader();
    let mut session = r.session();
    let q = rolling(ids[0], 900);
    session.open(q.clone(), LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    batch(&w, &mut session, &mut held);
    put(&w, &s, ids[0], -100, 99.0);
    r.refresh().unwrap();
    w.clock.advance(TICK);
    FAIL.with(|c| c.set(true));
    let got = session.next(Duration::ZERO);
    FAIL.with(|c| c.set(false));
    assert!(matches!(got, Err(QueryError::Io { .. })), "{got:?}");
    batch(&w, &mut session, &mut held);
    for h in held.values() {
        is_static(&s, &q, h);
    }
}

#[test]
fn a_cut_expiry_under_the_source_read_is_retried_not_returned() {
    let w = World::new("window-expired");
    let (s, ids) = store_with(&w, 1);
    put(&w, &s, ids[0], -30, 1.0);
    let mut session = s.reader().session();
    let id = session
        .open(rolling(ids[0], 900), LiveOptions::default())
        .unwrap();
    w.clock.advance(TICK);
    EXPIRED.with(|c| c.set(true));
    let got = session.next(Duration::ZERO);
    EXPIRED.with(|c| c.set(false));
    let b = got.unwrap();
    assert!(
        !b.iter()
            .flat_map(|b| b.events.iter())
            .any(|(x, e)| *x == id && matches!(e, LiveEvent::Opened { .. })),
        "{b:?}"
    );
}

#[test]
fn the_bound_of_a_live_window_is_the_idle_grant_whatever_is_held() {
    let w = World::new("window-idle-grant");
    store_with(&w, 1);
    let r = crate::Reader::open(
        crate::ReaderConfig::new(&w.dir)
            .env(w.env.clone())
            .memory(256 << 20),
    )
    .unwrap();
    let m = r.durable().unwrap().unwrap().memory().clone();
    let idle = m.idle_rows();
    assert_eq!(idle, m.rows_hint());
    let held = m.admit();
    assert!(m.rows_hint() < idle, "{} {idle}", m.rows_hint());
    assert_eq!(m.idle_rows(), idle);
    drop(held);
}

#[test]
fn a_late_fact_far_back_beside_a_new_one_keeps_the_window_open() {
    let w = World::new("window-late-far");
    let (s, ids) = store_with(&w, 1);
    for k in 0..50 {
        put(&w, &s, ids[0], -5_000 - k * 10, 1.0);
    }
    put(&w, &s, ids[0], -30, 1.0);
    let r = w.reader();
    let mut session = r.session();
    let id = session
        .open(rolling(ids[0], 900), LiveOptions::default())
        .unwrap();
    let mut held = BTreeMap::new();
    batch(&w, &mut session, &mut held);
    put(&w, &s, ids[0], -100_000, 2.0);
    put(&w, &s, ids[0], 0, 3.0);
    r.refresh().unwrap();
    ROOM.with(|c| c.set(Some(4 * std::mem::size_of::<crate::fold::Reading>() as u64)));
    let b = batch(&w, &mut session, &mut held);
    ROOM.with(|c| c.set(None));
    assert!(
        !b.events
            .iter()
            .any(|(x, e)| *x == id && matches!(e, LiveEvent::Corrected { .. })),
        "{:?}",
        b.events
    );
}
