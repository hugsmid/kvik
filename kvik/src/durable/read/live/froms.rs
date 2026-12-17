//! `Tail` opened from a saved point or a time (query design A1.6 QE-4; Q-8331, Q-8332, Q-10781, Q-10782).

use std::collections::BTreeMap;
use std::time::Duration;

use super::tests::{Held, TICK, World, apply, emit, gauge, latest_is_static, note, tail_is_owed};
use crate::config::LogConfig;
use crate::durable::tests::block_on;
use crate::error::QueryError;
use crate::read::{LiveEvent, LiveId, LiveOptions, Query, Selection, UpdateBatch};
use crate::series::{Kind, SeriesSpec};
use crate::time::Timestamp;
use crate::types::{Position, SavedPoint};
use crate::{LiveSession, Reader, Start, Store};

fn tail_from(start: Start) -> Query {
    Query::Tail {
        sel: Selection::all(),
        start,
    }
}

fn point(r: &Reader, position: Position) -> SavedPoint {
    SavedPoint {
        position,
        stamp: r.refresh().unwrap().stamp,
    }
}

/// Polls until a call brings nothing; the batches it brought.
fn drain(w: &World, s: &mut LiveSession, held: &mut BTreeMap<LiveId, Held>) -> Vec<UpdateBatch> {
    let mut out = Vec::new();
    for _ in 0..10_000 {
        match s.next(Duration::ZERO).unwrap() {
            Some(b) => {
                apply(held, &b);
                out.push(b);
            }
            None if out.is_empty() => w.clock.advance(TICK),
            None => return out,
        }
    }
    panic!("no end of batches");
}

/// A store of `n` gauge readings one second apart; the position of each.
fn store_of(w: &World, n: usize) -> (Store, Vec<Position>) {
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/power"))).unwrap();
    let mut at = Vec::new();
    for k in 0..n {
        w.clock.advance(Duration::from_secs(1));
        at.push(note_f64(w, &s, id, k));
    }
    (s, at)
}

fn note_f64(w: &World, s: &Store, id: crate::types::SeriesId, k: usize) -> Position {
    emit(w, s, id, k as f64);
    s.reader().refresh().unwrap().durable
}

#[test]
fn a_tail_from_a_kept_point_delivers_every_fact_above_it_and_none_at_it() {
    let w = World::new("from-kept");
    let (s, at) = store_of(&w, 12);
    let r = w.reader();
    let mut session = r.session();
    let t = session
        .open(
            tail_from(Start::Position(point(&r, at[4]))),
            LiveOptions::default(),
        )
        .unwrap();
    let mut held = BTreeMap::new();
    let b = drain(&w, &mut session, &mut held);
    assert_eq!(held[&t].tail.first().unwrap().position, at[5]);
    tail_is_owed(&w, &s, at[4], b.last().unwrap().durable, &held[&t]);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn catch_up_comes_max_rows_at_a_time_and_is_never_lagged_by_the_backlog_limits() {
    let w = World::new("from-rows");
    let (s, at) = store_of(&w, 25);
    let r = w.reader();
    let mut session = r.session();
    let opts = LiveOptions::default().max_rows(4).max_backlog(2, 1);
    let t = session
        .open(tail_from(Start::Position(point(&r, at[0]))), opts)
        .unwrap();
    let mut held = BTreeMap::new();
    let batches = drain(&w, &mut session, &mut held);
    assert!(held[&t].lagged.is_empty(), "{:?}", held[&t].lagged);
    assert_eq!(batches.len(), 6);
    for (b, n) in batches.iter().zip([4, 4, 4, 4, 4, 4]) {
        let facts: usize = b
            .events
            .iter()
            .map(|(_, e)| match e {
                LiveEvent::Appended(crate::read::Appended::Facts(f)) => f.len(),
                _ => 0,
            })
            .sum();
        assert_eq!(facts, n);
        assert_eq!(
            Some(b.durable),
            held[&t]
                .tail
                .iter()
                .map(|f| f.position)
                .find(|p| *p == b.durable)
        );
    }
    tail_is_owed(&w, &s, at[0], *at.last().unwrap(), &held[&t]);
    emit(&w, &s, crate::types::SeriesId(1), 99.0);
    w.clock.advance(TICK);
    let b = session.next(Duration::ZERO).unwrap().unwrap();
    apply(&mut held, &b);
    tail_is_owed(&w, &s, at[0], b.durable, &held[&t]);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_batch_committed_exactly_at_since_is_not_in_and_one_a_nanosecond_later_is() {
    let w = World::new("from-time");
    let (s, at) = store_of(&w, 6);
    let r = w.reader();
    let committed = |p: Position| {
        let f = w.history().into_iter().find(|f| f.position == p).unwrap();
        f.received_at.0
    };
    let t3 = committed(at[3]);
    for (since, first) in [(t3, at[4]), (t3 - 1, at[3])] {
        let mut session = r.session();
        let t = session
            .open(
                tail_from(Start::Time(Timestamp(since))),
                LiveOptions::default(),
            )
            .unwrap();
        let mut held = BTreeMap::new();
        drain(&w, &mut session, &mut held);
        assert_eq!(held[&t].tail.first().unwrap().position, first);
    }
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_tail_from_a_time_before_the_store_delivers_everything() {
    let w = World::new("from-early");
    let (s, at) = store_of(&w, 5);
    let r = w.reader();
    let mut session = r.session();
    let t = session
        .open(tail_from(Start::Time(Timestamp(0))), LiveOptions::default())
        .unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    tail_is_owed(&w, &s, Position::ORIGIN, at[4], &held[&t]);
    assert!(held[&t].lagged.is_empty());
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_latest_opened_with_a_catching_tail_agrees_with_the_static_read_once_caught_up() {
    let w = World::new("from-latest");
    let (s, at) = store_of(&w, 9);
    let r = w.reader();
    let mut session = r.session();
    let l = session
        .open(Query::Latest(Selection::all()), LiveOptions::default())
        .unwrap();
    let t = session
        .open(
            tail_from(Start::Position(point(&r, at[1]))),
            LiveOptions::default().max_rows(3),
        )
        .unwrap();
    let mut held = BTreeMap::new();
    let batches = drain(&w, &mut session, &mut held);
    assert!(batches.windows(2).all(|b| b[0].durable < b[1].durable));
    tail_is_owed(&w, &s, at[1], at[8], &held[&t]);
    latest_is_static(&w, &held[&l]);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_tail_from_a_start_after_the_first_batch_is_invalid_and_before_it_is_not() {
    let w = World::new("from-late");
    let (s, at) = store_of(&w, 3);
    let r = w.reader();
    let mut session = r.session();
    session
        .open(Query::Latest(Selection::all()), LiveOptions::default())
        .unwrap();
    session
        .open(
            tail_from(Start::Position(point(&r, at[0]))),
            LiveOptions::default(),
        )
        .unwrap();
    session.next(Duration::ZERO).unwrap().unwrap();
    let late = session.open(
        tail_from(Start::Position(point(&r, at[0]))),
        LiveOptions::default(),
    );
    assert!(matches!(late, Err(QueryError::Invalid { .. })), "{late:?}");
    session
        .open(tail_from(Start::Now), LiveOptions::default())
        .unwrap();
    block_on(s.shutdown()).unwrap();
}

#[test]
fn an_unknown_point_is_refused_and_a_kept_or_void_one_starts_at_its_answer() {
    use crate::store::judged_point as judged;
    use crate::types::{PointCheck, ResetStamp};
    let p = SavedPoint {
        position: Position::new(1, 9),
        stamp: ResetStamp::default(),
    };
    assert_eq!(judged(p, PointCheck::Kept).unwrap(), p.position);
    let x = Position::new(1, 4);
    assert_eq!(judged(p, PointCheck::VoidAbove(x)).unwrap(), x);
    assert!(matches!(
        judged(p, PointCheck::Unknown),
        Err(QueryError::UnknownPoint)
    ));
}

#[test]
fn a_point_void_above_starts_at_the_void_and_delivers_what_was_written_again() {
    let mut w = World::new("from-void");
    w.log = LogConfig {
        segment_size: 16 << 20,
        mark_sync: crate::config::MarkSync::Interval(Duration::from_secs(3_600)),
        ..LogConfig::default()
    };
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    let mut last = Position::ORIGIN;
    for k in 0..10 {
        last = note(&w, &s, id, k - 10, &format!("VA-{k:02}"));
    }
    let saved = point(&w.reader(), last);
    w.fs.crash_after(0);
    drop(s);
    w.fs.power_loss();
    w.boot.set(Some([2; 16]));
    w.damage(b"VA-09");
    let s = w.open();
    for k in 0..3 {
        note(&w, &s, id, k, &format!("VA-NEW-{k}"));
    }
    let r = w.reader();
    let crate::types::PointCheck::VoidAbove(x) = r.check(saved).unwrap() else {
        panic!("not void above");
    };
    let mut session = r.session();
    let t = session
        .open(tail_from(Start::Position(saved)), LiveOptions::default())
        .unwrap();
    let mut held = BTreeMap::new();
    let b = drain(&w, &mut session, &mut held);
    assert!(held[&t].tail.iter().all(|f| f.position > x));
    assert_eq!(held[&t].tail.len(), 3);
    tail_is_owed(&w, &s, x, b.last().unwrap().durable, &held[&t]);
    block_on(s.shutdown()).unwrap();
}
