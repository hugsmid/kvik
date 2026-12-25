//! Live `Buckets` and `Calendar`: the open bucket folded with no read, idle reads doing no work, a late fact's buckets
//! read again, `now` passing an edge as a due time, a cut inside a round, and what `open` refuses.

use std::collections::BTreeMap;
use std::time::Duration;

use super::charts::READS;
use super::charts_model::chart_is_static;
use super::tests::{Held, S, T0, TICK, World, apply, gauge, tail_all};
use crate::durable::tests::block_on;
use crate::error::QueryError;
use crate::read::{
    Aggregate, CalendarPeriod, LiveEvent, LiveId, LiveOptions, Query, ReadAnswer, Resolution,
    Updated,
};
use crate::series::{IntervalLength, Kind, SeriesSpec, ValueType};
use crate::time::{LocalDate, TimeRange, Timestamp, ZoneName};
use crate::types::{Reading, SeriesId, Value};
use crate::{LiveSession, Store};

fn reads() -> u64 {
    READS.with(|c| c.get())
}

fn put(w: &World, s: &Store, id: SeriesId, secs: i64, v: f64) {
    let r = Reading::new(id, Timestamp(w.clock.wall().0 + secs * S), Value::F64(v));
    block_on(s.emit(&[r])).unwrap();
}

/// Every batch until a call brings none, each applied.
fn drain(
    w: &World,
    s: &mut LiveSession,
    held: &mut BTreeMap<LiveId, Held>,
) -> Vec<crate::UpdateBatch> {
    let mut out = Vec::new();
    for _ in 0..64 {
        w.clock.advance(TICK);
        match s.next(Duration::ZERO).unwrap() {
            Some(b) => {
                apply(held, &b);
                out.push(b);
            }
            None => return out,
        }
    }
    panic!("no end of batches");
}

fn chart(id: SeriesId, from: i64, to: i64, step: u64) -> Query {
    Query::Buckets {
        series: id,
        range: TimeRange::new(Timestamp(T0 + from * S), Timestamp(T0 + to * S)),
        resolution: Resolution::Step(Duration::from_secs(step)),
    }
}

fn day(id: SeriesId, (y, m, d): (i16, u8, u8)) -> Query {
    Query::Calendar {
        series: id,
        period: CalendarPeriod::Day(LocalDate::new(y, m, d)),
        zone: None,
        aggregate: Aggregate::Avg,
    }
}

fn advance_to(w: &World, t: i64) {
    w.clock.advance(Duration::from_nanos(
        u64::try_from(t - w.clock.wall().0).unwrap(),
    ));
}

/// [`advance_to`] with the session called on the way, within the reader's `cut_max_age`, but not at `t`.
fn called_to(w: &World, session: &mut LiveSession, held: &mut BTreeMap<LiveId, Held>, t: i64) {
    const STEP: i64 = 1_200 * S;
    while t - w.clock.wall().0 > STEP {
        advance_to(w, w.clock.wall().0 + STEP);
        if let Some(b) = session.next(Duration::ZERO).unwrap() {
            apply(held, &b);
        }
    }
    advance_to(w, t);
}

/// Opens each of `qs` in `session` and brings it to its first batch.
fn open_all(
    w: &World,
    session: &mut LiveSession,
    qs: &[Query],
    held: &mut BTreeMap<LiveId, Held>,
) -> Vec<(LiveId, Query)> {
    let reads = qs
        .iter()
        .map(|q| {
            (
                session.open(q.clone(), LiveOptions::default()).unwrap(),
                q.clone(),
            )
        })
        .collect();
    drain(w, session, held);
    reads
}

fn events_for(b: &crate::UpdateBatch, id: LiveId) -> usize {
    b.events.iter().filter(|(x, _)| *x == id).count()
}

fn store_with(w: &World, n: usize) -> (Store, Vec<SeriesId>) {
    let s = w.open();
    let ids = (0..n)
        .map(|k| block_on(s.define_series(gauge(&format!("h/d{k}/power")))).unwrap())
        .collect();
    (s, ids)
}

/// Each live read of `reads` against the static read at the reader's cut and `now`.
fn all_static(s: &Store, reads: &[(LiveId, Query)], held: &BTreeMap<LiveId, Held>) {
    let snap = s.reader().snapshot().unwrap();
    for (id, q) in reads {
        chart_is_static(&snap, q, &held[id]);
    }
}

#[test]
fn an_in_order_fact_updates_only_the_open_bucket_from_its_fold_with_no_read() {
    let w = World::new("charts-in-order");
    let (s, ids) = store_with(&w, 1);
    put(&w, &s, ids[0], -70, 1.0);
    let mut session = s.reader().session();
    let q = chart(ids[0], -120, 600, 60);
    let c = session.open(q.clone(), LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    let before = reads();
    put(&w, &s, ids[0], 0, 4.0);
    w.clock.advance(TICK);
    let b = session.next(Duration::ZERO).unwrap().expect("a batch");
    apply(&mut held, &b);
    let [(_, LiveEvent::Updated(Updated::Buckets { buckets, .. }))] = b.events.as_slice() else {
        panic!("{:?}", b.events);
    };
    assert_eq!(buckets.len(), 1);
    assert!(buckets[0].from.0 <= b.now.0 && b.now.0 < buckets[0].to.0);
    assert_eq!(reads(), before, "the open bucket is folded, not read");
    all_static(&s, &[(c, q)], &held);
}

#[test]
fn idle_charts_and_calendars_read_nothing_and_those_wholly_before_now_send_nothing() {
    let w = World::new("charts-idle");
    let (s, ids) = store_with(&w, 2);
    put(&w, &s, ids[0], -70, 1.0);
    put(&w, &s, ids[0], -1, 2.0);
    let mut session = s.reader().session();
    let qs = [
        chart(ids[0], -600, -60, 60),
        day(ids[0], (2025, 12, 31)),
        chart(ids[0], -120, 600, 60),
    ];
    for q in &qs[..2] {
        session.open(q.clone(), LiveOptions::default()).unwrap();
    }
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    let before = reads();
    for _ in 0..5 {
        put(&w, &s, ids[1], 0, 3.0);
        w.clock.advance(TICK);
        assert!(session.next(Duration::ZERO).unwrap().is_none());
    }
    assert_eq!(reads(), before);
    // One whose open bucket moves with `now` is judged again from its fold.
    let mut session = s.reader().session();
    let open = session.open(qs[2].clone(), LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    let before = reads();
    for _ in 0..5 {
        put(&w, &s, ids[1], 0, 3.0);
        w.clock.advance(TICK);
        session.next(Duration::ZERO).unwrap();
    }
    assert_eq!(reads(), before);
    let _ = open;
}

#[test]
fn a_late_fact_has_the_buckets_it_touches_read_again_and_no_others() {
    let w = World::new("charts-late");
    let (s, ids) = store_with(&w, 1);
    for secs in [-200, -100, -40] {
        put(&w, &s, ids[0], secs, 1.0);
    }
    let mut session = s.reader().session();
    let q = chart(ids[0], -240, 600, 30);
    let c = session.open(q.clone(), LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    let before = reads();
    let at = w.clock.wall().0 - 150 * S;
    block_on(s.emit(&[Reading::new(ids[0], Timestamp(at), Value::F64(9.0))])).unwrap();
    w.clock.advance(TICK);
    let got = [session.next(Duration::ZERO).unwrap().expect("a batch")];
    apply(&mut held, &got[0]);
    assert!(reads() > before);
    let updated: Vec<(i64, i64)> = got
        .iter()
        .flat_map(|b| &b.events)
        .filter_map(|(_, e)| match e {
            LiveEvent::Updated(Updated::Buckets { buckets, .. }) => Some(buckets),
            _ => None,
        })
        .flatten()
        .map(|b| (b.from.0, b.to.0))
        .collect();
    assert!(
        updated.iter().any(|(f, t)| *f <= at && at < *t),
        "{updated:?}"
    );
    // Besides the bucket holding `now`, which moved, only the late fact's and the next holding a reading.
    let now = got.last().expect("a batch").now.0;
    let others: Vec<_> = updated
        .iter()
        .filter(|(f, t)| !(*f <= now && now < *t))
        .collect();
    assert!(others.iter().all(|(f, _)| *f <= at + 60 * S), "{updated:?}");
    all_static(&s, &[(c, q)], &held);
}

#[test]
fn now_passing_a_bucket_edge_and_a_period_end_falls_due_with_no_fact() {
    let w = World::new("charts-due");
    let (s, ids) = store_with(&w, 1);
    put(&w, &s, ids[0], 0, 5.0);
    let mut session = s.reader().session();
    let qs = [chart(ids[0], -120, 600, 60), day(ids[0], (2026, 1, 1))];
    let reads: Vec<(LiveId, Query)> = qs
        .iter()
        .map(|q| {
            (
                session.open(q.clone(), LiveOptions::default()).unwrap(),
                q.clone(),
            )
        })
        .collect();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    let edge = (T0 / (60 * S) + 1) * 60 * S;
    w.clock.advance(Duration::from_nanos(
        u64::try_from(edge - w.clock.wall().0).unwrap(),
    ));
    let b = session
        .next(Duration::ZERO)
        .unwrap()
        .expect("due at the bucket edge");
    apply(&mut held, &b);
    assert!(
        session.next(Duration::ZERO).unwrap().is_none(),
        "an edge is due once, not again at the same now"
    );
    assert!(b.events.iter().any(
        |(id, e)| *id == reads[0].0 && matches!(e, LiveEvent::Updated(Updated::Buckets { .. }))
    ));
    all_static(&s, &reads, &held);
    let end = T0 + 86_400 * S;
    // A reading that still counts up to the period's end, and no fact after it.
    called_to(&w, &mut session, &mut held, end - 60 * S);
    put(&w, &s, ids[0], 0, 7.0);
    drain(&w, &mut session, &mut held);
    advance_to(&w, end);
    let b = session
        .next(Duration::ZERO)
        .unwrap()
        .expect("due at the period's end");
    apply(&mut held, &b);
    assert!(b.events.iter().any(
        |(id, e)| *id == reads[1].0 && matches!(e, LiveEvent::Updated(Updated::Window { .. }))
    ));
    all_static(&s, &reads, &held);
    for _ in 0..3 {
        w.clock.advance(Duration::from_secs(1_200));
        assert!(
            session.next(Duration::ZERO).unwrap().is_none(),
            "nothing left to fall due"
        );
    }
}

/// Q-11503: between edges, with no fact for it, a consumer holds the chart judged at the last batch's `now`; the
/// next batch given for any reason brings the open bucket to that batch's `now`.
#[test]
fn between_edges_an_observed_chart_holds_the_last_batch_now_until_any_batch_brings_it_to_its_now() {
    let w = World::new("charts-between");
    let (s, ids) = store_with(&w, 2);
    put(&w, &s, ids[0], -30, 5.0);
    put(&w, &s, ids[0], 0, 1.0);
    let mut session = s.reader().session();
    let qs = [chart(ids[0], -120, 600, 60), chart(ids[1], -120, 600, 60)];
    let reads: Vec<(LiveId, Query)> = qs
        .iter()
        .map(|q| {
            (
                session.open(q.clone(), LiveOptions::default()).unwrap(),
                q.clone(),
            )
        })
        .collect();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    let kept = held[&reads[0].0].chart.clone();
    w.clock.advance(Duration::from_secs(20));
    assert!(
        w.clock.wall().0 < T0 + 60 * S,
        "still inside the open bucket"
    );
    assert!(
        session.next(Duration::ZERO).unwrap().is_none(),
        "no batch between edges with no fact"
    );
    let ReadAnswer::Buckets(at_now) = s.reader().snapshot().unwrap().read(&qs[0]).unwrap() else {
        unreachable!()
    };
    assert_ne!(
        kept.as_ref(),
        Some(&at_now),
        "the held open bucket is judged at the last batch's now, not the current one"
    );
    put(&w, &s, ids[1], 0, 2.0);
    w.clock.advance(TICK);
    let b = session
        .next(Duration::ZERO)
        .unwrap()
        .expect("a batch for the other series");
    apply(&mut held, &b);
    assert!(b.events.iter().any(
        |(id, e)| *id == reads[0].0 && matches!(e, LiveEvent::Updated(Updated::Buckets { .. }))
    ));
    all_static(&s, &reads, &held);
}

#[test]
fn a_batch_cut_inside_a_round_by_a_tail_row_limit_reads_charts_and_calendars_at_that_cut() {
    let w = World::new("charts-inside");
    let (s, ids) = store_with(&w, 1);
    let r = w.reader();
    let mut session = r.session();
    session
        .open(tail_all(), LiveOptions::default().max_rows(1))
        .unwrap();
    let qs = [chart(ids[0], -600, -60, 60), day(ids[0], (2026, 1, 1))];
    let reads: Vec<(LiveId, Query)> = qs
        .iter()
        .map(|q| {
            (
                session.open(q.clone(), LiveOptions::default()).unwrap(),
                q.clone(),
            )
        })
        .collect();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    let mut snaps = Vec::new();
    for k in 0..4 {
        put(&w, &s, ids[0], -300 + 50 * k, k as f64);
        snaps.push(s.reader().snapshot().unwrap());
    }
    // The day's result moves with `now`, so only the chart, wholly past, is compared at the earlier cuts.
    let mut inside = 0;
    for _ in 0..64 {
        w.clock.advance(TICK);
        let Some(b) = session.next(Duration::ZERO).unwrap() else {
            break;
        };
        apply(&mut held, &b);
        let snap = snaps
            .iter()
            .find(|x| x.state().durable == b.durable)
            .expect("a cut of a commit");
        inside += usize::from(b.durable < snaps[3].state().durable);
        chart_is_static(snap, &reads[0].1, &held[&reads[0].0]);
    }
    assert!(inside > 0, "the Tail stops the cut inside the round");
    let snap = r.snapshot().unwrap();
    assert_eq!(snap.now(), Timestamp(w.clock.wall().0));
    chart_is_static(&snap, &reads[0].1, &held[&reads[0].0]);
}

#[test]
fn open_refuses_what_the_static_read_refuses_so_that_no_batch_fails_on_it() {
    let w = World::new("charts-refused");
    let (s, ids) = store_with(&w, 1);
    let mut session = s.reader().session();
    let o = LiveOptions::default();
    let unknown = session.open(chart(SeriesId(999), -60, 60, 60), o);
    assert!(
        matches!(unknown, Err(QueryError::UnknownSeries)),
        "{unknown:?}"
    );
    let backwards = session.open(chart(ids[0], 60, -60, 60), o);
    assert!(backwards.is_err(), "{backwards:?}");
    let zone = Query::Calendar {
        series: ids[0],
        period: CalendarPeriod::Day(LocalDate::new(2026, 1, 1)),
        zone: Some(ZoneName::new("Nowhere/Never")),
        aggregate: Aggregate::Avg,
    };
    assert!(session.open(zone, o).is_err());
    let refused = Query::Calendar {
        series: ids[0],
        period: CalendarPeriod::Day(LocalDate::new(2026, 1, 1)),
        zone: None,
        aggregate: Aggregate::TimeInState(Value::Bool(true)),
    };
    assert!(session.open(refused, o).is_err());
}

#[test]
fn a_fact_at_exactly_the_batch_now_is_credited_as_the_static_read_credits_it() {
    let w = World::new("charts-at-now");
    let (s, ids) = store_with(&w, 1);
    put(&w, &s, ids[0], -30, 5.0);
    let mut session = s.reader().session();
    let mut held = BTreeMap::new();
    let reads = open_all(&w, &mut session, &[chart(ids[0], -120, 600, 60)], &mut held);
    w.clock.advance(Duration::from_secs(10));
    put(&w, &s, ids[0], 0, 6.0);
    let b = session
        .next(Duration::ZERO)
        .unwrap()
        .expect("a batch for the fact");
    assert_eq!(b.now, w.clock.wall());
    apply(&mut held, &b);
    all_static(&s, &reads, &held);
}

#[test]
fn the_range_end_alone_falls_due_when_no_bucket_starts_after_now() {
    let w = World::new("charts-range-end");
    let (s, ids) = store_with(&w, 1);
    put(&w, &s, ids[0], -30, 5.0);
    w.clock.advance(Duration::from_secs(10));
    put(&w, &s, ids[0], 0, 1.0);
    let mut session = s.reader().session();
    let mut held = BTreeMap::new();
    let reads = open_all(&w, &mut session, &[chart(ids[0], -120, 60, 60)], &mut held);
    advance_to(&w, T0 + 60 * S);
    let b = session
        .next(Duration::ZERO)
        .unwrap()
        .expect("due at the range end");
    apply(&mut held, &b);
    assert_eq!(events_for(&b, reads[0].0), 1);
    all_static(&s, &reads, &held);
    for _ in 0..3 {
        w.clock.advance(Duration::from_secs(1_200));
        assert!(session.next(Duration::ZERO).unwrap().is_none());
    }
}

/// Spec 6b: an interval reading counts once `t + d` has passed, so a bucket or period still changes up to its end
/// plus `d`.
#[test]
fn an_interval_series_falls_due_and_is_read_again_up_to_a_span_end_plus_its_length() {
    let w = World::new("charts-interval");
    let s = w.open();
    let rain = |name: &str, phase: u64| {
        block_on(s.define_series(SeriesSpec::new(
            name,
            Kind::Interval {
                value: ValueType::F64,
                length: IntervalLength::Fixed {
                    d: Duration::from_secs(10),
                    phase: Duration::from_secs(phase),
                },
            },
            "mm",
        )))
        .unwrap()
    };
    let (id, shifted) = (rain("h/d0/rain", 0), rain("h/d1/rain", 5));
    // Straddles the first bucket's end, so that bucket changes at 65 s, inside its settling.
    put(&w, &s, shifted, 55, 2.0);
    put(&w, &s, id, 3590, 1.0);
    let mut session = s.reader().session();
    let mut held = BTreeMap::new();
    let ends_soon = Query::Calendar {
        series: id,
        period: CalendarPeriod::Day(LocalDate::new(2025, 12, 31)),
        zone: Some(ZoneName::new("Etc/GMT+1")),
        aggregate: Aggregate::Sum,
    };
    let reads = open_all(
        &w,
        &mut session,
        &[chart(shifted, -120, 600, 60), ends_soon],
        &mut held,
    );
    // A batch judged inside the first bucket's settling, after its end and before its end plus `d`.
    advance_to(&w, T0 + 62 * S);
    put(&w, &s, shifted, -17, 0.5);
    let b = session
        .next(Duration::ZERO)
        .unwrap()
        .expect("a batch for the fact");
    apply(&mut held, &b);
    all_static(&s, &reads, &held);
    for t in [70, 3599, 3600, 3610, 3700] {
        called_to(&w, &mut session, &mut held, T0 + t * S);
        if let Some(b) = session.next(Duration::ZERO).unwrap() {
            apply(&mut held, &b);
        }
        all_static(&s, &reads, &held);
    }
}

/// Q-10693: a site-zone entry moves a calendar in the site zone.
#[test]
fn a_site_zone_entry_moves_a_live_calendar_in_the_site_zone_to_its_new_period() {
    let w = World::new("charts-zone");
    let (s, ids) = store_with(&w, 1);
    put(&w, &s, ids[0], -30, 5.0);
    w.clock.advance(Duration::from_secs(10));
    put(&w, &s, ids[0], 0, 1.0);
    let mut session = s.reader().session();
    let mut held = BTreeMap::new();
    let reads = open_all(&w, &mut session, &[day(ids[0], (2026, 1, 1))], &mut held);
    block_on(s.set_site_zone(&ZoneName::new("Etc/GMT-1"), Timestamp(T0 - 86_400 * S))).unwrap();
    w.clock.advance(TICK);
    let b = session
        .next(Duration::ZERO)
        .unwrap()
        .expect("a batch for the entry");
    apply(&mut held, &b);
    assert_eq!(events_for(&b, reads[0].0), 1);
    all_static(&s, &reads, &held);
}

#[test]
fn in_order_facts_caught_up_at_one_now_leave_the_open_bucket_static() {
    let w = World::new("probe-charts-one-now");
    let (s, ids) = store_with(&w, 1);
    w.clock.advance(Duration::from_secs(30));
    for k in 0..4 {
        put(&w, &s, ids[0], -20 + k, k as f64);
    }
    let r = w.reader();
    let mut session = r.session();
    session
        .open(
            Query::Tail {
                sel: crate::read::Selection::all(),
                start: crate::Start::Time(Timestamp(0)),
            },
            LiveOptions::default().max_rows(1),
        )
        .unwrap();
    let q = chart(ids[0], -120, 600, 60);
    let c = session.open(q.clone(), LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    let mut idle = 0;
    while idle < 4 {
        match session.next(Duration::ZERO).unwrap() {
            Some(b) => {
                idle = 0;
                apply(&mut held, &b);
            }
            None => idle += 1,
        }
    }
    let snap = r.snapshot().unwrap();
    chart_is_static(&snap, &q, &held[&c]);
}

#[test]
fn a_parameter_entry_on_the_series_has_a_live_buckets_and_calendar_read_again() {
    use crate::series::{ParameterChange, RetentionClass};
    let w = World::new("charts-entry");
    let (s, ids) = store_with(&w, 1);
    put(&w, &s, ids[0], -30, 5.0);
    let mut session = s.reader().session();
    let mut held = BTreeMap::new();
    let reads_open = open_all(
        &w,
        &mut session,
        &[chart(ids[0], -120, 600, 60), day(ids[0], (2026, 1, 1))],
        &mut held,
    );
    drain(&w, &mut session, &mut held);
    let before = reads();
    let change = ParameterChange {
        retention: Some(RetentionClass::Diagnostic {
            period: Duration::from_secs(86_400),
        }),
        ..ParameterChange::default()
    };
    block_on(s.set_parameters(ids[0], Timestamp(T0), change)).unwrap();
    let b = session
        .next(Duration::ZERO)
        .unwrap()
        .expect("a batch for the entry");
    apply(&mut held, &b);
    assert!(reads() >= before + 2, "both charts read again");
    all_static(&s, &reads_open, &held);
}
