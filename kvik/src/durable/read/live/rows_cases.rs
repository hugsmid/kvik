use std::collections::BTreeMap;
use std::time::Duration;

use super::tests::{Held, S, T0, TICK, World, apply, gauge, kinds, note};
use crate::config::{LogConfig, MarkSync};
use crate::durable::tests::block_on;
use crate::error::QueryError;
use crate::read::{Answer, LiveEvent, LiveId, LiveOptions, Query, Selection, View, row_key};
use crate::series::{Kind, SeriesSpec};
use crate::time::{TimeRange, Timestamp};
use crate::types::{Fact, Position, Quality, Reading, SeriesId, Value};
use crate::{LiveSession, Reader, Select, Store};

pub(super) fn all_time() -> TimeRange {
    TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX))
}

pub(super) fn facts_q(sel: Selection, view: View) -> Query {
    Query::Facts {
        sel,
        range: all_time(),
        view,
    }
}

/// The static `Facts` read at `snap`'s cut.
pub(super) fn static_facts(
    snap: &crate::Snapshot,
    sel: &Selection,
    range: TimeRange,
    view: View,
) -> Vec<Fact> {
    let ids = snap.select(sel).unwrap();
    snap.facts_of(&ids, range, view)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Asserts what a `Facts` consumer holds: the static read at `cut` up to its last row, and all of it when `whole`.
pub(super) fn facts_are_static(r: &Reader, q: &Query, cut: Position, held: &Held, whole: bool) {
    let Query::Facts { sel, range, view } = q else {
        unreachable!()
    };
    let snap = r.snapshot().unwrap();
    assert_eq!(snap.state().durable, cut);
    let mut want = static_facts(&snap, sel, *range, *view);
    let got = held.facts.as_ref().expect("opened");
    if !whole {
        let last = got.last().map(row_key);
        want.retain(|f| last.is_some_and(|l| row_key(f) <= l));
    }
    assert_eq!(got, &want);
}

pub(super) fn at_is_static(r: &Reader, q: &Query, cut: Position, held: &Held) {
    let Query::At { series, t, view } = q else {
        unreachable!()
    };
    let snap = r.snapshot().unwrap();
    assert_eq!(snap.state().durable, cut);
    assert_eq!(
        held.at.as_ref().expect("opened"),
        &snap.at(*series, *t, *view).unwrap()
    );
}

fn reading(w: &World, id: SeriesId, secs: i64, v: f64) -> Reading {
    Reading::new(id, Timestamp(w.clock.wall().0 + secs * S), Value::F64(v))
}

fn put(w: &World, s: &Store, id: SeriesId, secs: i64, v: f64) {
    block_on(s.emit(&[reading(w, id, secs, v)])).unwrap();
}

/// Every batch until a call brings none, each applied.
pub(super) fn drain(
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

fn store_with(w: &World, n: usize) -> (Store, Vec<SeriesId>) {
    let s = w.open();
    let ids = (0..n)
        .map(|k| block_on(s.define_series(gauge(&format!("h/d{k}/power")))).unwrap())
        .collect();
    (s, ids)
}

#[test]
fn a_live_facts_opens_with_no_rows_then_appends_them_in_batches_of_max_rows_each_a_prefix_of_the_static_read()
 {
    let w = World::new("facts-open");
    let (s, ids) = store_with(&w, 2);
    for k in 0..5 {
        put(&w, &s, ids[k % 2], -(k as i64), k as f64);
    }
    let r = w.reader();
    let mut session = r.session();
    let q = facts_q(Selection::all(), View::Current);
    let id = session
        .open(q.clone(), LiveOptions::default().max_rows(2))
        .unwrap();
    let mut held = BTreeMap::new();
    let batches = drain(&w, &mut session, &mut held);
    let shapes: Vec<Vec<&str>> = batches.iter().map(kinds).collect();
    assert_eq!(
        shapes,
        [
            vec!["opened", "appended"],
            vec!["appended"],
            vec!["appended"]
        ]
    );
    assert!(matches!(
        batches[0].events[0].1,
        LiveEvent::Opened(Answer::Facts)
    ));
    let cut = batches[0].durable;
    let mut part = Held::default();
    for (k, b) in batches.iter().enumerate() {
        assert_eq!(b.durable, cut);
        for (_, e) in &b.events {
            part.apply(e);
        }
        facts_are_static(&r, &q, cut, &part, k == batches.len() - 1);
    }
    assert_eq!(held[&id].facts.as_ref().unwrap().len(), 5);
}

#[test]
fn a_new_fact_after_every_row_is_appended_and_a_late_one_is_corrected_at_its_key_alone() {
    let w = World::new("facts-late");
    let (s, ids) = store_with(&w, 1);
    put(&w, &s, ids[0], -10, 1.0);
    let r = w.reader();
    let mut session = r.session();
    let q = facts_q(Selection::all(), View::Current);
    let id = session.open(q.clone(), LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    put(&w, &s, ids[0], 0, 2.0);
    let b = drain(&w, &mut session, &mut held);
    assert_eq!(b.iter().map(kinds).collect::<Vec<_>>(), [vec!["appended"]]);
    facts_are_static(&r, &q, b[0].durable, &held[&id], true);
    put(&w, &s, ids[0], -30, 3.0);
    let b = drain(&w, &mut session, &mut held);
    match &b[..] {
        [one] => match &one.events[..] {
            [(_, LiveEvent::Corrected { series, span, rows })] => {
                assert_eq!(*series, ids[0]);
                assert_eq!(span.to.0 - span.from.0, 1);
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].t, span.from);
                assert_eq!(rows[0].value, Value::F64(3.0));
            }
            e => panic!("{e:?}"),
        },
        b => panic!("{b:?}"),
    }
    facts_are_static(&r, &q, b[0].durable, &held[&id], true);
}

#[test]
fn a_second_fact_at_a_key_held_replaces_its_row_in_the_current_view_and_adds_one_in_history() {
    let w = World::new("facts-again");
    let (s, ids) = store_with(&w, 1);
    let first = reading(&w, ids[0], -10, 1.0);
    block_on(s.emit(std::slice::from_ref(&first))).unwrap();
    put(&w, &s, ids[0], 0, 2.0);
    let r = w.reader();
    let mut session = r.session();
    let cur = facts_q(Selection::all(), View::Current);
    let his = facts_q(Selection::all(), View::History);
    let c = session.open(cur.clone(), LiveOptions::default()).unwrap();
    let h = session.open(his.clone(), LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    let again = Reading::new(ids[0], first.t, Value::F64(9.0));
    block_on(s.emit(&[again])).unwrap();
    let b = drain(&w, &mut session, &mut held);
    let cut = b.last().unwrap().durable;
    assert!(
        b.iter().all(|b| kinds(b).iter().all(|k| *k == "corrected")),
        "{b:?}"
    );
    facts_are_static(&r, &cur, cut, &held[&c], true);
    facts_are_static(&r, &his, cut, &held[&h], true);
    assert_eq!(held[&h].facts.as_ref().unwrap().len(), 3);
}

#[test]
fn a_live_at_changes_only_by_a_fact_at_or_before_its_time_that_a_window_can_credit() {
    let w = World::new("at-live");
    let (s, ids) = store_with(&w, 1);
    put(&w, &s, ids[0], -60, 1.0);
    let t = Timestamp(w.clock.wall().0 - 30 * S);
    let r = w.reader();
    let mut session = r.session();
    let q = Query::At {
        series: ids[0],
        t,
        view: View::Current,
    };
    let id = session.open(q.clone(), LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    let b = drain(&w, &mut session, &mut held);
    at_is_static(&r, &q, b[0].durable, &held[&id]);
    put(&w, &s, ids[0], 0, 2.0);
    assert!(drain(&w, &mut session, &mut held).is_empty());
    let bad = Reading::new(ids[0], Timestamp(t.0 - S), Value::F64(3.0)).with_quality(Quality::Bad);
    block_on(s.emit(&[bad])).unwrap();
    assert!(drain(&w, &mut session, &mut held).is_empty());
    block_on(s.emit(&[Reading::new(
        ids[0],
        Timestamp(t.0 - 2 * S),
        Value::F64(4.0),
    )]))
    .unwrap();
    let b = drain(&w, &mut session, &mut held);
    assert_eq!(b.iter().map(kinds).collect::<Vec<_>>(), [vec!["corrected"]]);
    at_is_static(&r, &q, b[0].durable, &held[&id]);
    assert_eq!(
        held[&id].at.as_ref().unwrap().as_ref().unwrap().value,
        Value::F64(4.0)
    );
    block_on(s.emit(&[Reading::new(ids[0], t, Value::F64(5.0))])).unwrap();
    let b = drain(&w, &mut session, &mut held);
    assert_eq!(b.iter().map(kinds).collect::<Vec<_>>(), [vec!["corrected"]]);
    at_is_static(&r, &q, b[0].durable, &held[&id]);
}

#[test]
fn a_live_facts_or_at_as_of_a_position_or_time_is_not_live_and_an_at_of_an_unknown_series_is_refused()
 {
    let w = World::new("not-live");
    let (_s, ids) = store_with(&w, 1);
    let r = w.reader();
    let mut session = r.session();
    for view in [View::AsOf(Position::ORIGIN), View::AsOfTime(Timestamp(T0))] {
        let e = session.open(facts_q(Selection::all(), view), LiveOptions::default());
        assert!(
            matches!(e, Err(QueryError::NotLive { shape: "Facts", .. })),
            "{e:?}"
        );
        let at = Query::At {
            series: ids[0],
            t: Timestamp(T0),
            view,
        };
        let e = session.open(at, LiveOptions::default());
        assert!(
            matches!(e, Err(QueryError::NotLive { shape: "At", .. })),
            "{e:?}"
        );
    }
    let at = Query::At {
        series: SeriesId(99),
        t: Timestamp(T0),
        view: View::Current,
    };
    assert!(session.open(at, LiveOptions::default()).is_err());
}

#[test]
fn a_series_joining_a_facts_selection_brings_its_rows_held_and_a_retired_one_leaves() {
    let w = World::new("facts-join");
    let (s, ids) = store_with(&w, 2);
    put(&w, &s, ids[0], -20, 1.0);
    put(&w, &s, ids[1], -10, 2.0);
    put(&w, &s, ids[0], 0, 3.0);
    let r = w.reader();
    let mut session = r.session();
    let sel = Selection::new([
        Select::Names("h/d0/*".into()),
        Select::Names("x/*/*".into()),
    ]);
    let q = facts_q(sel, View::Current);
    let id = session.open(q.clone(), LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    block_on(s.alias(ids[1], "x/d1/power")).unwrap();
    let b = drain(&w, &mut session, &mut held);
    assert!(kinds(&b[0]).contains(&"joined"), "{b:?}");
    facts_are_static(&r, &q, b.last().unwrap().durable, &held[&id], true);
    assert_eq!(held[&id].facts.as_ref().unwrap().len(), 3);
    block_on(s.retire(ids[0], w.clock.wall())).unwrap();
    let b = drain(&w, &mut session, &mut held);
    assert!(kinds(&b[0]).contains(&"left"), "{b:?}");
    facts_are_static(&r, &q, b.last().unwrap().durable, &held[&id], true);
}

#[test]
fn a_reset_under_a_live_facts_and_at_opens_them_again_at_the_static_read() {
    let mut w = World::new("facts-reset");
    w.log = LogConfig {
        segment_size: 16 << 20,
        mark_sync: MarkSync::Interval(Duration::from_secs(3_600)),
        ..LogConfig::default()
    };
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("h/d0/note", Kind::Text, ""))).unwrap();
    let r = w.reader();
    let mut session = r.session();
    let fq = facts_q(Selection::all(), View::History);
    let aq = Query::At {
        series: id,
        t: Timestamp(i64::MAX),
        view: View::Current,
    };
    let f = session
        .open(fq.clone(), LiveOptions::default().max_rows(3))
        .unwrap();
    let a = session.open(aq.clone(), LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    for k in 0..12 {
        note(&w, &s, id, k - 12, &format!("FR-{k:02}"));
        if k == 11 {
            drain(&w, &mut session, &mut held);
        }
        r.refresh().unwrap();
    }
    // The power goes with the mark unsynced: the start truncates the tail and assigns its positions again.
    w.fs.crash_after(0);
    drop(s);
    w.fs.power_loss();
    w.boot.set(Some([2; 16]));
    w.damage(b"FR-11");
    let s = w.open();
    for k in 0..2 {
        note(&w, &s, id, k, &format!("FR-NEW-{k}"));
    }
    assert_eq!(held[&f].facts.as_ref().unwrap().len(), 12);
    let b = drain(&w, &mut session, &mut held);
    assert!(
        !held[&f].resets.is_empty() && !held[&a].resets.is_empty(),
        "{b:?}"
    );
    let cut = b.last().unwrap().durable;
    facts_are_static(&r, &fq, cut, &held[&f], true);
    at_is_static(&r, &aq, cut, &held[&a]);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn an_idle_live_facts_and_at_read_nothing_while_other_series_take_facts() {
    let w = World::new("facts-idle");
    let (s, ids) = store_with(&w, 2);
    put(&w, &s, ids[0], -5, 1.0);
    let r = w.reader();
    let mut session = r.session();
    let sel: Selection = Select::Ids(vec![ids[0]]).into();
    session
        .open(facts_q(sel, View::Current), LiveOptions::default())
        .unwrap();
    let at = Query::At {
        series: ids[0],
        t: Timestamp(i64::MAX),
        view: View::Current,
    };
    session.open(at, LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    let before = super::rows::READS.with(|c| c.get());
    for k in 0..5 {
        put(&w, &s, ids[1], k, 1.0);
        assert!(drain(&w, &mut session, &mut held).is_empty());
    }
    assert_eq!(super::rows::READS.with(|c| c.get()), before);
}

#[test]
fn a_batch_cut_inside_a_round_by_a_tail_row_limit_reads_facts_and_at_at_that_cut() {
    let w = World::new("facts-inside");
    let (s, ids) = store_with(&w, 1);
    let r = w.reader();
    let mut session = r.session();
    session
        .open(super::tests::tail_all(), LiveOptions::default().max_rows(1))
        .unwrap();
    let fq = facts_q(Selection::all(), View::History);
    let f = session.open(fq, LiveOptions::default()).unwrap();
    let aq = Query::At {
        series: ids[0],
        t: Timestamp(i64::MAX),
        view: View::Current,
    };
    let a = session.open(aq, LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    for k in 0..4 {
        put(&w, &s, ids[0], k, k as f64);
    }
    w.clock.advance(TICK);
    let b = session.next(Duration::ZERO).unwrap().expect("a batch");
    apply(&mut held, &b);
    let snap = r.snapshot().unwrap();
    assert!(
        b.durable < snap.state().durable,
        "the Tail stops the cut inside the round"
    );
    let want: Vec<Fact> = static_facts(&snap, &Selection::all(), all_time(), View::History)
        .into_iter()
        .filter(|x| x.position <= b.durable)
        .collect();
    assert_eq!(held[&f].facts.as_ref().unwrap(), &want);
    let at = snap
        .at(ids[0], Timestamp(i64::MAX), View::AsOf(b.durable))
        .unwrap();
    assert_eq!(held[&a].at.as_ref().unwrap(), &at);
    drain(&w, &mut session, &mut held);
}

#[test]
fn an_at_whose_series_a_reset_voids_answers_none_after_the_reset_and_the_session_goes_on() {
    let mut w = World::new("at-voided");
    w.log = LogConfig {
        segment_size: 16 << 20,
        mark_sync: MarkSync::Interval(Duration::from_secs(3_600)),
        ..LogConfig::default()
    };
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("h/d0/note", Kind::Text, ""))).unwrap();
    for k in 0..4 {
        note(&w, &s, id, k - 12, &format!("AV-{k:02}"));
    }
    let late = block_on(s.define_series(SeriesSpec::new("h/d1/note", Kind::Text, ""))).unwrap();
    let r = w.reader();
    let mut session = r.session();
    let aq = Query::At {
        series: late,
        t: Timestamp(i64::MAX),
        view: View::Current,
    };
    let a = session.open(aq.clone(), LiveOptions::default()).unwrap();
    let fq = facts_q(Selection::all(), View::History);
    let f = session.open(fq.clone(), LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    assert_eq!(held[&a].at, Some(None));
    w.fs.crash_after(0);
    drop(s);
    w.fs.power_loss();
    w.boot.set(Some([2; 16]));
    w.damage(b"h/d1/note");
    let s = w.open();
    note(&w, &s, id, 0, "AV-NEW");
    note(&w, &s, id, 1, "AV-NEWER");
    let b = drain(&w, &mut session, &mut held);
    let told: Vec<&LiveEvent> = b
        .iter()
        .flat_map(|b| &b.events)
        .filter(|(x, _)| *x == a)
        .map(|(_, e)| e)
        .collect();
    assert!(
        matches!(
            told[..],
            [
                LiveEvent::Reset { .. },
                ..,
                LiveEvent::Opened(Answer::At(None))
            ]
        ),
        "{told:?}"
    );
    assert!(
        r.snapshot()
            .unwrap()
            .at(late, Timestamp(i64::MAX), View::Current)
            .is_err()
    );
    let cut = b.last().unwrap().durable;
    assert!(!held[&f].resets.is_empty());
    facts_are_static(&r, &fq, cut, &held[&f], true);
    note(&w, &s, id, -20, "AV-LATER");
    let b = drain(&w, &mut session, &mut held);
    facts_are_static(&r, &fq, b.last().unwrap().durable, &held[&f], true);
    assert_eq!(held[&a].at, Some(None));
    block_on(s.shutdown()).unwrap();
}

#[test]
fn an_idle_live_facts_and_at_read_nothing_in_the_batches_a_tail_beside_them_takes() {
    let w = World::new("facts-idle-tail");
    let (s, ids) = store_with(&w, 2);
    put(&w, &s, ids[0], -5, 1.0);
    let r = w.reader();
    let mut session = r.session();
    session
        .open(super::tests::tail_all(), LiveOptions::default())
        .unwrap();
    let sel: Selection = Select::Ids(vec![ids[0]]).into();
    session
        .open(facts_q(sel, View::Current), LiveOptions::default())
        .unwrap();
    let at = Query::At {
        series: ids[0],
        t: Timestamp(i64::MAX),
        view: View::Current,
    };
    session.open(at, LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    let before = super::rows::READS.with(|c| c.get());
    for k in 0..5 {
        put(&w, &s, ids[1], k, 1.0);
        r.refresh().unwrap();
        assert_eq!(drain(&w, &mut session, &mut held).len(), 1);
    }
    assert_eq!(super::rows::READS.with(|c| c.get()), before);
}

#[test]
fn a_session_of_a_facts_and_an_at_alone_reaches_their_series_alone() {
    let w = World::new("facts-reach");
    let (s, ids) = store_with(&w, 3);
    put(&w, &s, ids[0], -5, 1.0);
    let r = w.reader();
    let mut session = r.session();
    let sel: Selection = Select::Ids(vec![ids[0]]).into();
    session
        .open(facts_q(sel, View::Current), LiveOptions::default())
        .unwrap();
    let at = Query::At {
        series: ids[1],
        t: Timestamp(i64::MAX),
        view: View::Current,
    };
    session.open(at, LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    let d = session.durable_mut().unwrap();
    let v = d.reader.snapshot().unwrap();
    let got = super::reach(&d.reads, &v);
    d.reader.end(v).unwrap();
    let ours = super::Reach::Series([ids[0].0, ids[1].0].into());
    assert_eq!(got, (ours, super::Reach::Series(Default::default())));
}

#[test]
fn a_series_aliased_into_a_complete_facts_sends_its_rows_after_the_last_row_held() {
    let w = World::new("facts-alias-after");
    let s = w.open();
    let a = block_on(s.define_series(gauge("x/d0/power"))).unwrap();
    let b = block_on(s.define_series(gauge("h/d1/power"))).unwrap();
    put(&w, &s, a, -10, 1.0);
    put(&w, &s, b, -20, 2.0);
    put(&w, &s, b, 5, 3.0);
    let r = w.reader();
    let mut session = r.session();
    let q = facts_q(Select::Names("x/*/*".into()).into(), View::Current);
    let f = session.open(q.clone(), LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    assert_eq!(held[&f].facts.as_ref().unwrap().len(), 1);
    block_on(s.alias(b, "x/a/power")).unwrap();
    let batches = drain(&w, &mut session, &mut held);
    facts_are_static(&r, &q, batches.last().unwrap().durable, &held[&f], true);
    assert_eq!(held[&f].facts.as_ref().unwrap().len(), 3);
}

#[test]
fn a_revision_the_current_view_does_not_show_sends_no_correction() {
    let w = World::new("facts-unshown");
    let s = w.open();
    let spec = gauge("h/d0/power").versioned(crate::series::ChangedAtKind::Version);
    let id = block_on(s.define_series(spec)).unwrap();
    let at = Timestamp(w.clock.wall().0 - 10 * S);
    let revision = |v: f64, c: u64| Reading::new(id, at, Value::F64(v)).changed_at(c);
    block_on(s.emit(&[revision(1.0, 5)])).unwrap();
    let r = w.reader();
    let mut session = r.session();
    let q = facts_q(Selection::all(), View::Current);
    let f = session.open(q, LiveOptions::default()).unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    assert_eq!(held[&f].facts.as_ref().unwrap().len(), 1);
    block_on(s.emit(&[revision(2.0, 3)])).unwrap();
    assert!(drain(&w, &mut session, &mut held).is_empty());
    block_on(s.emit(&[revision(3.0, 7)])).unwrap();
    assert_eq!(drain(&w, &mut session, &mut held).len(), 1);
    assert_eq!(held[&f].facts.as_ref().unwrap()[0].value, Value::F64(3.0));
}

#[test]
fn an_empty_or_inverted_range_holds_what_the_static_read_holds() {
    let w = World::new("facts-empty-range");
    let s = w.open();
    let id = block_on(s.define_series(gauge("h/d0/power"))).unwrap();
    put(&w, &s, id, 0, 1.0);
    block_on(s.emit(&[Reading::new(id, Timestamp(i64::MIN), Value::F64(2.0))])).unwrap();
    let r = w.reader();
    let now = w.clock.wall();
    for (from, to) in [
        (now, now),
        (Timestamp(now.0 + 1), now),
        (Timestamp(i64::MAX), Timestamp(i64::MIN)),
        (Timestamp(i64::MIN), Timestamp(i64::MIN)),
        (Timestamp(i64::MAX), Timestamp(i64::MAX)),
    ] {
        let q = Query::Facts {
            sel: Selection::all(),
            range: TimeRange::new(from, to),
            view: View::History,
        };
        let mut session = r.session();
        let f = session.open(q.clone(), LiveOptions::default()).unwrap();
        let mut held = BTreeMap::new();
        let b = drain(&w, &mut session, &mut held);
        assert_eq!(held[&f].facts.as_ref().unwrap(), &Vec::<Fact>::new());
        facts_are_static(&r, &q, b.last().unwrap().durable, &held[&f], true);
    }
}

#[test]
fn a_later_fact_at_the_key_of_the_last_row_held_in_history_is_appended_with_no_correction() {
    let w = World::new("facts-split-key");
    let s = w.open();
    let id = block_on(s.define_series(SeriesSpec::new("h/d0/note", Kind::Text, ""))).unwrap();
    let key = Timestamp(w.clock.wall().0 - 10 * S);
    let at_key = |text: &str| {
        block_on(s.emit(&[Reading::new(id, key, Value::Text(text.into()))])).unwrap();
    };
    at_key("SK-0");
    at_key("SK-1");
    let r = w.reader();
    let mut session = r.session();
    let q = facts_q(Selection::all(), View::History);
    let f = session
        .open(q.clone(), LiveOptions::default().max_rows(1))
        .unwrap();
    let mut held = BTreeMap::new();
    w.clock.advance(TICK);
    apply(&mut held, &session.next(Duration::ZERO).unwrap().unwrap());
    assert_eq!(held[&f].facts.as_ref().unwrap().len(), 1);
    at_key("SK-2");
    let b = drain(&w, &mut session, &mut held);
    assert!(b.iter().flat_map(kinds).all(|k| k != "corrected"), "{b:?}");
    facts_are_static(&r, &q, b.last().unwrap().durable, &held[&f], true);
    assert_eq!(held[&f].facts.as_ref().unwrap().len(), 3);
}
