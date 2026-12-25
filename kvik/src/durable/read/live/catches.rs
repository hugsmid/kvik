//! Catch-up under commits, row limits and a hand-over with no event (query design A1.6 QE-4).
use std::collections::BTreeMap;
use std::time::Duration;

use super::tests::{Held, TICK, World, apply, emit, gauge, tail_is_owed, tail_is_owed_but};
use crate::consume::Select;
use crate::durable::tests::block_on;
use crate::read::{LiveId, LiveOptions, Query, Selection, UpdateBatch};
use crate::time::Timestamp;
use crate::types::{Position, SeriesId};
use crate::{LiveSession, Start, Store};

fn pump(
    w: &World,
    s: &mut LiveSession,
    held: &mut BTreeMap<LiveId, Held>,
    mut between: impl FnMut(usize),
) -> Vec<UpdateBatch> {
    let (mut out, mut idle, mut k) = (Vec::new(), 0, 0);
    while idle < 4 {
        match s.next(Duration::ZERO).unwrap() {
            Some(b) => {
                apply(held, &b);
                out.push(b);
                idle = 0;
            }
            None => {
                idle += 1;
                w.clock.advance(TICK);
            }
        }
        between(k);
        k += 1;
    }
    out
}

fn two(w: &World) -> (Store, SeriesId, SeriesId) {
    let s = w.open();
    let a = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let b = block_on(s.define_series(gauge("a/b/other"))).unwrap();
    (s, a, b)
}

pub(super) fn from0() -> Query {
    Query::Tail {
        sel: Selection::all(),
        start: Start::Time(Timestamp(0)),
    }
}

#[test]
fn commits_between_catch_up_batches_lose_and_repeat_nothing_at_row_limits_1_2_3_7() {
    for rows in [1usize, 2, 3, 7] {
        let w = World::new(&format!("probe-between-{rows}"));
        let (s, a, _) = two(&w);
        for k in 0..12 {
            w.clock.advance(Duration::from_secs(1));
            emit(&w, &s, a, k as f64);
        }
        let r = w.reader();
        let mut session = r.session();
        let t = session
            .open(from0(), LiveOptions::default().max_rows(rows))
            .unwrap();
        let mut held = BTreeMap::new();
        let out = pump(&w, &mut session, &mut held, |k| {
            if k < 15 {
                w.clock.advance(Duration::from_secs(1));
                emit(&w, &s, a, 100.0 + k as f64);
            }
        });
        let mark = r.refresh().unwrap().durable;
        assert!(held[&t].lagged.is_empty());
        assert_eq!(held[&t].tail.len(), 27, "rows {rows}");
        tail_is_owed(&w, &s, Position::ORIGIN, mark, &held[&t]);
        assert_eq!(out.last().unwrap().durable, mark, "rows {rows}");
        block_on(s.shutdown()).unwrap();
    }
}

#[test]
fn two_row_limits_with_commits_between_lose_nothing() {
    let w = World::new("probe-two-limits");
    let (s, a, _) = two(&w);
    let burst = |n: usize, base: usize| {
        w.clock.advance(Duration::from_secs(1));
        let t = w.clock.wall();
        let batch: Vec<crate::types::Reading> = (0..n)
            .map(|j| {
                crate::types::Reading::new(
                    a,
                    Timestamp(t.0 + j as i64),
                    crate::types::Value::F64((base + j) as f64),
                )
            })
            .collect();
        block_on(s.emit(&batch)).unwrap();
    };
    for k in 0..4 {
        burst(3, k * 3);
    }
    let r = w.reader();
    let mut session = r.session();
    let narrow = session
        .open(from0(), LiveOptions::default().max_rows(1))
        .unwrap();
    let wide = session
        .open(from0(), LiveOptions::default().max_rows(5))
        .unwrap();
    let mut held = BTreeMap::new();
    pump(&w, &mut session, &mut held, |k| {
        if k < 20 {
            burst(1 + k % 4, 1000 + k * 10);
        }
    });
    let mark = r.refresh().unwrap().durable;
    for t in [narrow, wide] {
        tail_is_owed(&w, &s, Position::ORIGIN, mark, &held[&t]);
    }
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_writer_thread_racing_catch_up_loses_and_repeats_nothing() {
    for round in 0..4 {
        let w = World::new(&format!("probe-race-{round}"));
        let (s, a, _) = two(&w);
        for k in 0..40 {
            emit(&w, &s, a, k as f64);
        }
        let r = w.reader();
        let mut session = r.session();
        let t = session
            .open(from0(), LiveOptions::default().max_rows(3))
            .unwrap();
        let mut held = BTreeMap::new();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|sc| {
            sc.spawn(|| {
                for k in 0..120 {
                    block_on(s.emit(&[crate::types::Reading::new(
                        a,
                        Timestamp(super::tests::T0 + 1_000 + k),
                        crate::types::Value::F64(k as f64),
                    )]))
                    .unwrap();
                }
                done.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                if let Some(b) = session.next(Duration::ZERO).unwrap() {
                    apply(&mut held, &b);
                }
            }
        });
        pump(&w, &mut session, &mut held, |_| {});
        let mark = r.refresh().unwrap().durable;
        assert_eq!(held[&t].tail.len(), 160, "round {round}");
        tail_is_owed(&w, &s, Position::ORIGIN, mark, &held[&t]);
        block_on(s.shutdown()).unwrap();
    }
}

#[test]
fn the_hand_over_batch_reaches_the_mark_when_the_last_facts_are_unselected() {
    let w = World::new("probe-handover-cut");
    let (s, a, b) = two(&w);
    for k in 0..3 {
        w.clock.advance(Duration::from_secs(1));
        emit(&w, &s, a, k as f64);
    }
    for k in 0..6 {
        w.clock.advance(Duration::from_secs(1));
        emit(&w, &s, b, k as f64);
    }
    let r = w.reader();
    let mark = r.refresh().unwrap().durable;
    let mut session = r.session();
    let t = session
        .open(
            Query::Tail {
                sel: Select::Ids(vec![a]).into(),
                start: Start::Time(Timestamp(0)),
            },
            LiveOptions::default().max_rows(2),
        )
        .unwrap();
    let mut held = BTreeMap::new();
    let out = pump(&w, &mut session, &mut held, |_| {});
    tail_is_owed_but(&w, &s, (Position::ORIGIN, mark), &held[&t], &|f| {
        f.series == b
    });
    let cuts: Vec<Position> = out.iter().map(|b| b.durable).collect();
    assert_eq!(cuts.last(), Some(&mark), "cuts {cuts:?}, mark {mark:?}");
    block_on(s.shutdown()).unwrap();
}

#[test]
fn catch_up_in_the_writers_process_does_not_wait_on_the_bell_through_unselected_facts() {
    let w = World::new("probe-bell");
    let (s, a, b) = two(&w);
    for k in 0..2 {
        w.clock.advance(Duration::from_secs(1));
        emit(&w, &s, a, k as f64);
    }
    for k in 0..12 {
        w.clock.advance(Duration::from_secs(1));
        emit(&w, &s, b, k as f64);
    }
    let r = s.reader();
    let mut session = r.session();
    session
        .open(
            Query::Tail {
                sel: Select::Ids(vec![a]).into(),
                start: Start::Time(Timestamp(0)),
            },
            LiveOptions::default().max_rows(2),
        )
        .unwrap();
    let first = session.next(Duration::ZERO).unwrap();
    assert!(first.is_some());
    assert!(
        session.durable_mut().unwrap().catching(),
        "still catching up after the first batch"
    );
    session.next(Duration::from_millis(400)).unwrap();
    assert!(
        !session.durable_mut().unwrap().catching(),
        "catch-up stalled on the bell"
    );
    block_on(s.shutdown()).unwrap();
}

#[test]
fn the_hub_keeps_no_round_a_catching_session_is_past() {
    let w = World::new("catch-hub");
    let (s, a, _) = two(&w);
    for k in 0..30 {
        emit(&w, &s, a, k as f64);
    }
    let r = w.reader();
    let mut session = r.session();
    session
        .open(from0(), LiveOptions::default().max_rows(1))
        .unwrap();
    let mut held = BTreeMap::new();
    let mut most = 0;
    for k in 0..20 {
        if let Some(b) = session.next(Duration::ZERO).unwrap() {
            apply(&mut held, &b);
        }
        emit(&w, &s, a, 100.0 + k as f64);
        r.refresh().unwrap();
        most = most.max(r.durable().unwrap().unwrap().hub().held().0);
    }
    assert!(session.durable_mut().unwrap().catching());
    assert!(
        most <= 2,
        "the hub held {most} facts for a catching session"
    );
    block_on(s.shutdown()).unwrap();
}

#[test]
fn cancelling_the_catching_tail_ends_the_catch_up_at_the_next_call() {
    let w = World::new("catch-cancel");
    let (s, a, _) = two(&w);
    for k in 0..30 {
        emit(&w, &s, a, k as f64);
    }
    let r = w.reader();
    let mut session = r.session();
    let l = session
        .open(Query::Latest(Selection::all()), LiveOptions::default())
        .unwrap();
    let t = session
        .open(from0(), LiveOptions::default().max_rows(1))
        .unwrap();
    let mut held = BTreeMap::new();
    apply(&mut held, &session.next(Duration::ZERO).unwrap().unwrap());
    assert!(session.cancel(t));
    let b = session.next(Duration::ZERO).unwrap().unwrap();
    apply(&mut held, &b);
    assert!(!session.durable_mut().unwrap().catching());
    assert_eq!(b.durable, r.refresh().unwrap().durable);
    super::tests::latest_is_static(&w, &held[&l]);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn catch_up_after_two_batches_does_not_block_a_timeout_on_the_bell() {
    let w = World::new("probe-bell-2");
    let (s, a, b) = two(&w);
    for k in 0..4 {
        w.clock.advance(Duration::from_secs(1));
        emit(&w, &s, a, k as f64);
    }
    for k in 0..12 {
        w.clock.advance(Duration::from_secs(1));
        emit(&w, &s, b, k as f64);
    }
    let r = s.reader();
    let mut session = r.session();
    session
        .open(
            Query::Tail {
                sel: Select::Ids(vec![a]).into(),
                start: Start::Time(Timestamp(0)),
            },
            LiveOptions::default().max_rows(2),
        )
        .unwrap();
    assert!(session.next(Duration::ZERO).unwrap().is_some());
    assert!(session.next(Duration::ZERO).unwrap().is_some());
    assert!(session.durable_mut().unwrap().catching());
    let t0 = std::time::Instant::now();
    let mut calls = 0;
    while session.durable_mut().unwrap().catching() && calls < 20 {
        session.next(Duration::from_millis(400)).unwrap();
        calls += 1;
    }
    let took = t0.elapsed();
    eprintln!("PROBE calls={calls} took={took:?}");
    assert!(
        took < Duration::from_millis(300),
        "catch-up over 12 unselected facts took {took:?} in {calls} calls of next(400 ms)"
    );
    block_on(s.shutdown()).unwrap();
}
