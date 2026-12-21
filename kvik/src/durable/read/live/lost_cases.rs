//! A series definition lost to damage inside the log (Q-11560): availability first, as Q-750.

use std::collections::BTreeMap;

use super::rows_cases::drain;
use super::tests::{World, note};
use crate::durable::tests::block_on;
use crate::error::QueryError;
use crate::read::{LiveOptions, Query, Selection, View};
use crate::series::{Kind, SeriesSpec};
use crate::time::{TimeRange, Timestamp};
use crate::types::SeriesId;
use crate::{Select, Store};

const ALL: std::ops::Range<Timestamp> = Timestamp(i64::MIN)..Timestamp(i64::MAX);

/// A store whose second series' definition is damaged inside the log, with facts of the first on both sides of it;
/// the store, the first series and the lost one.
fn lost_definition(w: &World) -> (Store, SeriesId, SeriesId) {
    let s = w.open();
    let a = block_on(s.define_series(SeriesSpec::new("h/d0/note", Kind::Text, ""))).unwrap();
    note(w, &s, a, -12, "LD-00");
    let b = block_on(s.define_series(SeriesSpec::new("h/d1/note", Kind::Text, ""))).unwrap();
    note(w, &s, b, -11, "LD-B1");
    note(w, &s, a, -10, "LD-01");
    block_on(s.shutdown()).unwrap();
    let s = w.open();
    note(w, &s, a, -9, "LD-02");
    w.damage(b"h/d1/note");
    w.damage(b"LD-B1");
    note(w, &s, a, -8, "LD-03");
    (s, a, b)
}

fn texts(facts: &[crate::types::Fact]) -> Vec<String> {
    facts
        .iter()
        .map(|f| match &f.value {
            crate::types::Value::Text(t) => t.clone(),
            v => panic!("{v:?}"),
        })
        .collect()
}

#[test]
fn a_definition_lost_inside_the_log_is_left_out_of_select_refused_by_at_and_facts_of_and_reported_as_a_loss()
 {
    let w = World::new("lost-def-static");
    let (s, a, b) = lost_definition(&w);
    let snap = w.reader().snapshot().unwrap();
    assert_eq!(snap.select(&Selection::all()).unwrap(), vec![a]);
    assert_eq!(
        snap.select(&Select::Ids(vec![a, b]).into()).unwrap(),
        vec![a]
    );
    assert!(matches!(
        snap.at(b, Timestamp(i64::MAX), View::Current),
        Err(QueryError::UnknownSeries)
    ));
    assert!(matches!(
        snap.facts_of(&[a, b], ALL, View::History),
        Err(QueryError::UnknownSeries)
    ));
    assert_eq!(snap.facts_of(&[a], ALL, View::History).unwrap().count(), 4);
    let losses = snap.losses().unwrap();
    assert_eq!(losses.len(), 1, "{losses:?}");
    assert_eq!(losses[0].cause, crate::health::LossCause::Corruption);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_live_facts_naming_a_series_whose_definition_was_lost_serves_the_rest_on_every_batch() {
    let w = World::new("lost-def-live");
    let (s, a, b) = lost_definition(&w);
    for r in [w.reader(), s.reader()] {
        let mut session = r.session();
        let q = Query::Facts {
            sel: Select::Ids(vec![a, b]).into(),
            range: TimeRange::new(Timestamp(0), Timestamp(i64::MAX)),
            view: View::History,
        };
        let id = session.open(q, LiveOptions::default().max_rows(2)).unwrap();
        let mut held = BTreeMap::new();
        drain(&w, &mut session, &mut held);
        note(&w, &s, a, -7, "LD-04");
        drain(&w, &mut session, &mut held);
        let got = held[&id].facts.as_ref().expect("opened");
        assert!(got.iter().all(|f| f.series == a));
        assert_eq!(
            texts(got)[..4],
            ["LD-00", "LD-01", "LD-02", "LD-03"].map(String::from)
        );
        assert_eq!(texts(got).last().map(String::as_str), Some("LD-04"));
    }
    block_on(s.shutdown()).unwrap();
}

/// The writer's own reader holds the live state the definition reached; the damage breaks it, and the fact index
/// rebuilt from the log has no definition of the second series.
#[test]
fn a_definition_the_writer_s_reader_held_is_left_out_by_select_and_every_live_read_once_the_log_loses_it()
 {
    let w = World::new("lost-def-writer");
    let s = w.open();
    let a = block_on(s.define_series(SeriesSpec::new("h/d0/note", Kind::Text, ""))).unwrap();
    note(&w, &s, a, -12, "LD-00");
    let b = block_on(s.define_series(SeriesSpec::new("h/d1/note", Kind::Text, ""))).unwrap();
    note(&w, &s, b, -11, "LD-B1");
    note(&w, &s, a, -10, "LD-01");
    let r = s.reader();
    let mut session = r.session();
    let f = session
        .open(
            Query::Facts {
                sel: Selection::all(),
                range: TimeRange::new(Timestamp(0), Timestamp(i64::MAX)),
                view: View::History,
            },
            LiveOptions::default().max_rows(2),
        )
        .unwrap();
    let l = session
        .open(Query::Latest(Selection::all()), LiveOptions::default())
        .unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    w.damage(b"h/d1/note");
    w.damage(b"LD-B1");
    note(&w, &s, a, -9, "LD-02");
    w.clock.advance(std::time::Duration::from_secs(2));
    assert_eq!(r.facts(a, ALL, View::History).unwrap().count(), 3);
    // Damage is known only once a read crosses it; reading the lost series' facts does.
    let _ = r.facts(b, ALL, View::History).map(Iterator::count);
    let snap = r.snapshot().unwrap();
    assert_eq!(snap.select(&Selection::all()).unwrap(), vec![a]);
    assert!(matches!(
        snap.at(b, Timestamp(i64::MAX), View::Current),
        Err(QueryError::UnknownSeries)
    ));
    assert!(!snap.losses().unwrap().is_empty());
    drain(&w, &mut session, &mut held);
    note(&w, &s, a, -5, "LD-03");
    drain(&w, &mut session, &mut held);
    let got = held[&f].facts.as_ref().expect("opened");
    assert_eq!(
        texts(got),
        ["LD-00", "LD-01", "LD-02", "LD-03"].map(String::from)
    );
    let latest = held[&l].latest.as_ref().expect("opened");
    assert_eq!(
        latest.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![a]
    );
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_tail_of_every_series_reaches_the_series_left_in_the_registry_not_the_one_whose_definition_was_lost()
 {
    let w = World::new("lost-def-reach");
    let s = w.open();
    let a = block_on(s.define_series(SeriesSpec::new("h/d0/note", Kind::Text, ""))).unwrap();
    let b = block_on(s.define_series(SeriesSpec::new("h/d1/note", Kind::Text, ""))).unwrap();
    note(&w, &s, b, -11, "LD-B1");
    note(&w, &s, a, -10, "LD-01");
    let r = s.reader();
    assert_eq!(r.facts(a, ALL, View::History).unwrap().count(), 1);
    w.damage(b"h/d1/note");
    w.damage(b"LD-B1");
    note(&w, &s, a, -9, "LD-02");
    w.clock.advance(std::time::Duration::from_secs(2));
    let _ = r.facts(b, ALL, View::History).map(Iterator::count);
    let mut session = r.session();
    session
        .open(super::tests::tail_all(), LiveOptions::default())
        .unwrap();
    let mut held = BTreeMap::new();
    drain(&w, &mut session, &mut held);
    let d = session.durable_mut().unwrap();
    let v = d.reader.snapshot().unwrap();
    assert_eq!(v.latest().registry().len(), 2, "the view still holds b");
    let got = super::reach(&d.reads, &v);
    d.reader.end(v).unwrap();
    let ours = super::Reach::Series([a.0].into());
    assert_eq!(got, (ours, super::Reach::Series(Default::default())));
    block_on(s.shutdown()).unwrap();
}
