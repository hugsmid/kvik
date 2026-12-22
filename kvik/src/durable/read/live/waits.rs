//! Calls of `next` over time: idle close, waiting without spinning, the shared tail of a session not called, a view
//! whose lease is gone, and a refresh of live staleness after the batch that carried its fact.

use std::time::{Duration, Instant};

use super::tests::{TICK, World, apply, emit, gauge, watched};
use crate::config::ReaderConfig;
use crate::durable::tests::block_on;
use crate::read::{Live, LiveOptions, SessionOptions};
use crate::time::Timestamp;
use crate::types::{Quality, Reading, Value};
use crate::{Query, Reader, Selection};

#[test]
fn a_session_polled_through_a_spell_longer_than_the_cut_age_is_not_closed_in_either_process() {
    let w = World::new("quiet-spell");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let readers = [("far", w.reader()), ("own", s.reader())];
    let mut sessions: Vec<_> = readers
        .iter()
        .map(|(_, r)| watched(r, LiveOptions::default()))
        .collect();
    for _ in 0..40 {
        w.clock.advance(Duration::from_secs(60));
        for (session, _, _, held) in &mut sessions {
            if let Some(b) = session.next(Duration::ZERO).unwrap() {
                apply(held, &b);
            }
        }
    }
    emit(&w, &s, id, 2.0);
    w.clock.advance(TICK);
    for ((what, _), (session, _, t, held)) in readers.iter().zip(&mut sessions) {
        apply(held, &session.next(Duration::ZERO).unwrap().unwrap());
        assert!(!held[t].closed, "{what}");
        assert_eq!(held[t].tail.len(), 1, "{what}");
    }
    block_on(s.shutdown()).unwrap();
}

#[test]
fn next_sleeps_out_the_least_batch_interval_and_a_session_with_no_live_read() {
    let w = World::new("no-spin");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let r = s.reader();
    let (mut session, l, t, mut held) = watched(&r, LiveOptions::default());
    w.clock.advance(TICK);
    emit(&w, &s, id, 2.0);
    apply(&mut held, &session.next(Duration::ZERO).unwrap().unwrap());
    // A reading inside the interval: the clock stands still, so the interval never passes while `next` waits.
    emit(&w, &s, id, 3.0);
    let before = session.turns();
    assert!(session.next(Duration::from_millis(150)).unwrap().is_none());
    assert!(session.turns() - before < 5, "{}", session.turns() - before);
    session.cancel(l);
    session.cancel(t);
    emit(&w, &s, id, 4.0);
    let before = session.turns();
    assert!(session.next(Duration::from_millis(150)).unwrap().is_none());
    assert!(session.turns() - before < 5, "{}", session.turns() - before);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_waiting_next_in_the_writer_s_process_returns_soon_after_a_reading() {
    let w = World::new("wake");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let r = s.reader();
    let (mut session, _, t, mut held) = watched(&r, LiveOptions::default());
    w.clock.advance(TICK);
    let started = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(40));
            emit(&w, &s, id, 2.0);
        });
        let b = session.next(Duration::from_secs(20)).unwrap().unwrap();
        apply(&mut held, &b);
    });
    assert_eq!(held[&t].tail.len(), 1);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    block_on(s.shutdown()).unwrap();
}

#[test]
fn refreshes_that_read_nothing_keep_one_round_for_a_session_not_called() {
    let w = World::new("empty-rounds");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let r = w.reader();
    let (mut session, _, t, mut held) = watched(&r, LiveOptions::default());
    let d = r.durable().unwrap().unwrap();
    for _ in 0..10_000 {
        r.refresh().unwrap();
    }
    // An entry the writer appends on its own may stand between two runs.
    assert!(d.hub().held().2 <= 3, "{:?}", d.hub().held());
    emit(&w, &s, id, 2.0);
    r.refresh().unwrap();
    for _ in 0..100 {
        r.refresh().unwrap();
    }
    assert!(d.hub().held().2 <= 5, "{:?}", d.hub().held());
    w.clock.advance(TICK);
    apply(&mut held, &session.next(Duration::ZERO).unwrap().unwrap());
    assert_eq!(held[&t].tail.len(), 1);
    assert!(held[&t].lagged.is_empty());
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_view_another_call_published_whose_lease_is_gone_is_never_a_batch_s_cut() {
    let w = World::new("lease");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let r = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env.clone())
            .lease_refresh(Duration::from_secs(2)),
    )
    .unwrap();
    let opts = SessionOptions::new(Duration::from_millis(200), Duration::from_secs(10));
    let mut session = r.session_with(opts).unwrap();
    let t = session
        .open(
            Query::Tail {
                sel: Selection::all(),
                start: crate::Start::Now,
            },
            LiveOptions::default(),
        )
        .unwrap();
    let mut held = std::collections::BTreeMap::new();
    apply(&mut held, &session.next(Duration::ZERO).unwrap().unwrap());
    emit(&w, &s, id, 2.0);
    r.refresh().unwrap();
    for e in crate::env::Fs::read_dir(&*w.env.fs, &w.dir.join("leases")).unwrap() {
        if e.name.ends_with(".lease") {
            crate::env::Fs::remove_file(&*w.env.fs, &w.dir.join("leases").join(&e.name)).unwrap();
        }
    }
    // Older than half the lease refresh, inside the poll interval: the session would take that view.
    w.clock.advance(Duration::from_millis(1_500));
    let got = session.next(Duration::ZERO);
    assert!(matches!(got, Ok(None)), "{got:?}");
    w.clock.advance(Duration::from_secs(10));
    apply(&mut held, &session.next(Duration::ZERO).unwrap().unwrap());
    assert_eq!(held[&t].tail.len(), 1);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn an_acknowledgement_after_the_batch_that_carried_its_fact_makes_latest_fresh_again() {
    let w = World::new("ack-later");
    let s = w.open();
    let g =
        block_on(s.define_series(gauge("a/b/power").staleness(Duration::from_secs(30)))).unwrap();
    emit(&w, &s, g, 1.0);
    let r = s.reader();
    let (mut session, l, _, mut held) = watched(&r, LiveOptions::default());
    w.clock.advance(Duration::from_secs(40));
    apply(&mut held, &session.next(Duration::ZERO).unwrap().unwrap());
    let stale = |h: &super::tests::Held| matches!(&h.latest.as_ref().unwrap()[0].1, Live::Value(v) if v.stale);
    assert!(stale(&held[&l]));
    // The acknowledgement of a call whose fact a batch already carried refreshes the staleness after it.
    r.durable().unwrap().unwrap().clocks().refresh(&[g.0]);
    w.clock.advance(TICK);
    apply(&mut held, &session.next(Duration::ZERO).unwrap().unwrap());
    assert!(!stale(&held[&l]));
    // Measured since the acknowledgement in this process alone: its own reader is the static read to match.
    let snap = r.snapshot().unwrap();
    assert_eq!(
        held[&l].latest.as_ref().unwrap()[0].1,
        snap.live(g).unwrap()
    );
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_ring_inside_the_batch_interval_is_taken_once_the_interval_passes() {
    let w = World::new("ring-in-interval");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let r = s.reader();
    // A `Tail` alone: no refresh of live staleness rings it a second time.
    let mut session = r.session();
    let t = session
        .open(super::tests::tail_all(), LiveOptions::default())
        .unwrap();
    let mut held = std::collections::BTreeMap::new();
    apply(&mut held, &session.next(Duration::ZERO).unwrap().unwrap());
    let rung = |s: &mut crate::LiveSession| s.durable_mut().and_then(|d| d.rung());
    let before = rung(&mut session);
    emit(&w, &s, id, 2.0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while rung(&mut session) == before {
        assert!(
            Instant::now() < deadline,
            "the fan-out thread never rang the session"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(rung(&mut session), before.map(|b| b + 1));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            w.clock.advance(TICK);
        });
        let started = Instant::now();
        let b = session.next(Duration::from_secs(3)).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the ring was lost inside the interval"
        );
        apply(&mut held, &b.unwrap());
    });
    assert_eq!(held[&t].tail.len(), 1);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_refresh_rings_a_session_with_a_latest_of_the_series_and_not_a_tail_alone() {
    use crate::durable::read::fanout;
    let w = World::new("refresh-ring");
    let s = w.open();
    let g =
        block_on(s.define_series(gauge("a/b/power").staleness(Duration::from_secs(30)))).unwrap();
    emit(&w, &s, g, 1.0);
    let r = s.reader();
    let d = r.durable().unwrap().unwrap();
    // The test runs the fan-out thread's pass itself.
    d.fanout.store(true, std::sync::atomic::Ordering::SeqCst);
    d.clocks().on_refresh(std::task::Waker::noop().clone());
    let (mut latest, ..) = watched(&r, LiveOptions::default());
    let mut tail = r.session();
    tail.open(super::tests::tail_all(), LiveOptions::default())
        .unwrap();
    w.clock.advance(TICK);
    tail.next(Duration::ZERO).unwrap();
    for s in [&mut latest, &mut tail] {
        w.clock.advance(TICK);
        while s.next(Duration::ZERO).unwrap().is_some() {
            w.clock.advance(TICK);
        }
    }
    let rung = |s: &mut crate::LiveSession| s.durable_mut().and_then(|d| d.rung()).unwrap();
    let (l0, t0) = (rung(&mut latest), rung(&mut tail));
    d.clocks().refresh(&[g.0]);
    fanout::pass(&d);
    assert!(rung(&mut latest) > l0);
    assert_eq!(rung(&mut tail), t0);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn the_rest_of_a_round_a_row_limit_cut_is_taken_once_the_interval_passes_with_no_new_ring() {
    use crate::time::Timestamp;
    use crate::types::{Reading, Value};
    let w = World::new("cut-rest");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let r = s.reader();
    let mut session = r.session();
    let t = session
        .open(super::tests::tail_all(), LiveOptions::default().max_rows(2))
        .unwrap();
    let mut held = std::collections::BTreeMap::new();
    apply(&mut held, &session.next(Duration::ZERO).unwrap().unwrap());
    let now = w.clock.wall().0;
    let rs: Vec<Reading> = (0..6)
        .map(|k| {
            let at = Timestamp(now - (k + 1) * super::tests::S);
            Reading::new(id, at, Value::F64(k as f64))
        })
        .collect();
    block_on(s.emit(&rs)).unwrap();
    w.clock.advance(TICK);
    apply(
        &mut held,
        &session.next(Duration::from_secs(3)).unwrap().unwrap(),
    );
    assert_eq!(held[&t].tail.len(), 2);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            w.clock.advance(TICK);
        });
        let started = Instant::now();
        let b = session.next(Duration::from_secs(5)).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the rest of the round waited for a ring: {:?}",
            started.elapsed()
        );
        apply(&mut held, &b.unwrap());
    });
    assert_eq!(held[&t].tail.len(), 4);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_fan_out_thread_that_panics_rings_every_session_and_leaves_them_rung_by_every_round() {
    use crate::durable::read::fanout::Guard;
    use std::sync::atomic::Ordering;
    let w = World::new("fanout-panics");
    let s = w.open();
    let r = s.reader();
    let d = r.durable().unwrap().unwrap();
    let mut session = r.session();
    session
        .open(super::tests::tail_all(), LiveOptions::default())
        .unwrap();
    session.next(Duration::ZERO).unwrap().unwrap();
    let before = session.durable_mut().and_then(|x| x.rung()).unwrap();
    let weak = std::sync::Arc::downgrade(&d);
    let died = std::thread::spawn(move || {
        let _guard = Guard {
            reader: weak,
            progress: None,
        };
        panic!("a round failed");
    })
    .join();
    assert!(died.is_err());
    assert!(d.fanout_failed.load(Ordering::SeqCst));
    assert!(session.durable_mut().and_then(|x| x.rung()).unwrap() > before);
    drop(session);
    block_on(s.shutdown()).unwrap();
}

/// A `Latest` whose series is unsure (a good reading corrected to bad at the same `t`) is not due at once on every
/// turn: `next` sleeps rather than turns while it waits.
#[test]
fn next_sleeps_while_a_latest_series_is_unsure() {
    let w = World::new("unsure-sleep");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let t = Timestamp(w.clock.wall().0 - 5_000_000_000);
    block_on(s.emit(&[Reading::new(id, t, Value::F64(1.0))])).unwrap();
    block_on(s.emit(&[Reading::new(id, t, Value::F64(1.0)).with_quality(Quality::Bad)])).unwrap();
    let r = s.reader();
    let (mut session, ..) = watched(&r, LiveOptions::default());
    let before = session.turns();
    std::thread::scope(|scope| {
        let ticking = scope.spawn(|| {
            for _ in 0..300 {
                w.clock.advance(Duration::from_millis(1));
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        assert!(session.next(Duration::from_millis(300)).unwrap().is_none());
        ticking.join().unwrap();
    });
    assert!(
        session.turns() - before < 100,
        "{}",
        session.turns() - before
    );
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_latest_value_falling_due_long_after_the_last_batch_arrives_at_its_due_time_not_an_interval_later()
 {
    let w = World::new("due-latency");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let now = w.clock.wall().0;
    block_on(s.emit(&[Reading::new(
        id,
        Timestamp(now - 5_000_000_000),
        Value::F64(1.0),
    )]))
    .unwrap();
    block_on(s.emit(&[Reading::new(
        id,
        Timestamp(now + 2_050_000_000),
        Value::F64(2.0),
    )]))
    .unwrap();
    let r = s.reader();
    let opts = SessionOptions::new(Duration::from_secs(1), Duration::from_millis(100));
    let mut session = r.session_with(opts).unwrap();
    session
        .open(Query::Latest(Selection::all()), LiveOptions::default())
        .unwrap();
    assert!(session.next(Duration::ZERO).unwrap().is_some());
    w.clock.advance(Duration::from_secs(2));
    while session.next(Duration::ZERO).unwrap().is_some() {}
    let start = w.clock.wall().0;
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                w.clock.advance(Duration::from_millis(1));
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let got = session.next(Duration::from_secs(5)).unwrap();
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        let waited = (w.clock.wall().0 - start) / 1_000_000;
        assert!(got.is_some());
        assert!(waited < 500, "due in 50 ms, arrived after {waited} ms");
    });
    block_on(s.shutdown()).unwrap();
}

#[test]
fn next_sleeps_out_the_batch_interval_after_a_due_time_inside_it_passes() {
    let w = World::new("due-inside");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let r = s.reader();
    let (mut session, ..) = watched(&r, LiveOptions::default());
    w.clock.advance(Duration::from_secs(1));
    let now = w.clock.wall().0;
    block_on(s.emit(&[
        Reading::new(id, Timestamp(now), Value::F64(1.0)),
        Reading::new(id, Timestamp(now + 20_000_000), Value::F64(2.0)),
    ]))
    .unwrap();
    while session.next(Duration::ZERO).unwrap().is_some() {}
    let before = session.turns();
    std::thread::scope(|scope| {
        let ticking = scope.spawn(|| {
            for _ in 0..180 {
                w.clock.advance(Duration::from_millis(1));
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        assert!(session.next(Duration::from_millis(180)).unwrap().is_none());
        ticking.join().unwrap();
    });
    let turns = session.turns() - before;
    assert!(turns < 100, "{turns}");
    block_on(s.shutdown()).unwrap();
}

/// Q-140: with no commit instant, an observed series turns stale S after its live fact's receipt and a scheduled one S
/// after the fact's `t`, and the session wakes then, not at an instant of its own that has passed or is far off.
#[test]
fn a_live_latest_in_a_reader_process_turns_stale_s_after_receipt_with_no_new_fact() {
    // Seconds from the receipt to `t`, and S; each turns stale 30 s after the receipt.
    for (what, scheduled, t, limit) in [
        ("late", false, -600, 30),
        ("due", false, 20, 30),
        ("scheduled", true, -20, 50),
    ] {
        let w = World::new(&format!("stale-{what}"));
        let s = w.open();
        let mut spec = gauge("a/b/power").staleness(Duration::from_secs(limit));
        if scheduled {
            spec = spec.timing(crate::series::Timing::Scheduled);
        }
        let id = block_on(s.define_series(spec)).unwrap();
        let at = Timestamp(w.clock.wall().0 + t * 1_000_000_000);
        block_on(s.emit(&[Reading::new(id, at, Value::F64(1.0))])).unwrap();
        let r = w.reader();
        let (mut session, l, _, mut held) = watched(&r, LiveOptions::default());
        w.clock.advance(Duration::from_secs(29));
        while let Some(b) = session.next(Duration::ZERO).unwrap() {
            apply(&mut held, &b);
        }
        let stale = |h: &super::tests::Held| matches!(&h.latest.as_ref().unwrap()[0].1, Live::Value(v) if v.stale);
        assert!(!stale(&held[&l]), "{what}");
        let start = w.clock.wall().0;
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    w.clock.advance(Duration::from_millis(5));
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            let got = session.next(Duration::from_secs(5)).unwrap();
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            let waited = (w.clock.wall().0 - start) / 1_000_000;
            apply(
                &mut held,
                &got.expect("a batch when the series turns stale"),
            );
            assert!((1_000..10_000).contains(&waited), "{what}: {waited} ms");
        });
        assert!(stale(&held[&l]), "{what}");
        block_on(s.shutdown()).unwrap();
    }
}
