//! The label calls of the engine (spec §2.1 Labels; design series-labels
//! A1.4 item 11, A1.6 L2b): label entries in the log, `define_many`
//! (Q-9997, Q-1041), labels folded from origin and unavailable while
//! restoring.

mod common;

use std::collections::BTreeMap;

use common::*;
use kvik_model::engine::{Defined, EntryBody, Error, FileClass, Held, Model, SeriesSpec};
use kvik_model::labels::{
    Effective, LabelChange, LabelError, LabelLimits, LabelLog, LabelView, StoreLimit,
};
use kvik_model::types::{HOUR, Kind, MINUTE, Position, Reading, SECOND, SeriesId, ValueType};

fn model() -> Model {
    Model::new(kvik_model::engine::Config::default(), vec![], T0 + HOUR)
}

fn spec(name: &str) -> SeriesSpec {
    SeriesSpec::new(name, Kind::Gauge, ValueType::Number, "degC")
}

fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// The fold of every label entry in the log from origin: the oracle.
fn from_origin(m: &Model) -> LabelLog {
    LabelLog::replay(
        m.disk
            .live_entries()
            .into_values()
            .filter_map(|e| match &e.body {
                EntryBody::Label(b) => Some(b.at(e.position, e.received_at)),
                _ => None,
            }),
    )
}

fn entry_count(m: &Model) -> usize {
    m.disk.live_entries().len()
}

#[test]
fn define_many_writes_each_definition_then_its_always_label_entry_in_one_batch() {
    let mut m = model();
    let got = m
        .define_many(&[
            spec("plant/a/temperature").label("room", "hall"),
            spec("plant/b/temperature"),
        ])
        .unwrap();
    let ids: Vec<SeriesId> = got.iter().map(|d| d.id).collect();
    assert_eq!(ids, vec![SeriesId(1), SeriesId(2)]);
    assert!(got.iter().all(|d| !d.labels_ignored));
    let entries = m.disk.live_entries();
    let bodies: Vec<_> = entries.values().map(|e| &e.body).collect();
    assert!(matches!(bodies[0], EntryBody::Registry(_)));
    let EntryBody::Label(l) = bodies[1] else {
        panic!("label entry after its definition")
    };
    assert_eq!((l.series, l.from), (SeriesId(1), Effective::Always));
    assert!(matches!(bodies[2], EntryBody::Registry(_)));
    assert_eq!(bodies.len(), 3);
    let commit: Vec<_> = entries.values().map(|e| e.received_at).collect();
    assert!(commit.iter().all(|c| *c == commit[0]));
    assert_eq!(m.labels(SeriesId(1)).unwrap(), labels(&[("room", "hall")]));
    assert_eq!(
        m.labels_at(SeriesId(1), i64::MIN, LabelView::Current)
            .unwrap(),
        labels(&[("room", "hall")])
    );
}

#[test]
fn define_many_refuses_a_name_repeated_in_the_call_and_appends_nothing() {
    let mut m = model();
    let err = m
        .define_many(&[
            spec("plant/a/temperature"),
            spec("plant/b/temperature"),
            spec("plant/a/temperature"),
        ])
        .unwrap_err();
    assert_eq!(err, Error::NameRepeated("plant/a/temperature".into()));
    assert_eq!(entry_count(&m), 0);
}

#[test]
fn define_many_returns_an_existing_series_with_labels_ignored_and_appends_nothing_for_it() {
    let mut m = model();
    let a = m.define_many(&[spec("plant/a/temperature")]).unwrap()[0].id;
    let before = entry_count(&m);
    let got = m
        .define_many(&[
            spec("plant/a/temperature").label("room", "hall"),
            spec("plant/c/temperature"),
        ])
        .unwrap();
    assert_eq!(
        got,
        vec![
            Defined {
                id: a,
                labels_ignored: true
            },
            Defined {
                id: SeriesId(2),
                labels_ignored: false
            },
        ]
    );
    assert_eq!(entry_count(&m), before + 1);
    assert!(m.labels(a).unwrap().is_empty());
    let again = m.define_many(&[spec("plant/a/temperature")]).unwrap();
    assert_eq!(
        again,
        vec![Defined {
            id: a,
            labels_ignored: false
        }]
    );
    assert_eq!(entry_count(&m), before + 1);
}

#[test]
fn define_many_with_a_bad_label_refuses_every_definition_q1041() {
    let mut m = model();
    let err = m
        .define_many(&[
            spec("plant/a/temperature"),
            spec("plant/b/temperature").label("site", "x"),
        ])
        .unwrap_err();
    assert_eq!(
        err,
        Error::DefineLabels(LabelError::Reserved { key: "site".into() })
    );
    assert_eq!(entry_count(&m), 0);
    assert!(
        m.registry()
            .unwrap()
            .resolve("plant/a/temperature")
            .is_none()
    );
}

#[test]
fn define_many_over_a_label_limit_refuses_the_call_as_label_limit_q1041() {
    let mut m = model();
    m.config.label_limits = LabelLimits {
        versions_per_series: 100,
        versions: 2,
        bytes: 1 << 20,
    };
    let err = m
        .define_many(&[
            spec("plant/a/temperature")
                .label("room", "hall")
                .label("floor", "1"),
            spec("plant/b/temperature").label("room", "attic"),
        ])
        .unwrap_err();
    assert_eq!(
        err,
        Error::LabelLimit(LabelError::StoreLimit {
            which: StoreLimit::Versions,
            limit: 2
        })
    );
    assert_eq!(entry_count(&m), 0);
    m.config.label_limits.versions_per_series = 1;
    let err = m
        .define_many(&[spec("plant/a/temperature")
            .label("room", "hall")
            .label("floor", "1")])
        .unwrap_err();
    assert_eq!(err, Error::LabelLimit(LabelError::SeriesLimit { limit: 1 }));
    assert_eq!(entry_count(&m), 0);
}

#[test]
fn set_labels_many_writes_one_batch_and_a_refused_call_appends_nothing() {
    let mut m = model();
    let ids: Vec<SeriesId> = m
        .define_many(&[spec("plant/a/temperature"), spec("plant/b/temperature")])
        .unwrap()
        .iter()
        .map(|d| d.id)
        .collect();
    let before = entry_count(&m);
    let out = m
        .set_labels_many(&[
            (
                ids[0],
                Effective::Always,
                LabelChange::new().set("room", "hall"),
            ),
            (
                ids[1],
                Effective::At(5),
                LabelChange::new().set("room", "attic"),
            ),
        ])
        .unwrap();
    assert_eq!((out.recorded, out.duplicates), (2, 0));
    assert_eq!(out.position, Some(Position::new(0, 4)));
    assert_eq!(entry_count(&m), before + 2);
    let err = m
        .set_labels_many(&[
            (
                ids[0],
                Effective::At(9),
                LabelChange::new().set("floor", "1"),
            ),
            (
                SeriesId(7),
                Effective::Always,
                LabelChange::new().set("room", "x"),
            ),
        ])
        .unwrap_err();
    assert_eq!(err, Error::Label(LabelError::UnknownSeries(SeriesId(7))));
    assert_eq!(entry_count(&m), before + 2);
    let dup = m
        .set_labels(
            ids[0],
            Effective::Always,
            LabelChange::new().set("room", "hall"),
        )
        .unwrap();
    assert_eq!(
        (dup.position, dup.duplicates, dup.resolves_at),
        (None, 1, Some(Position::new(0, 3)))
    );
    assert_eq!(entry_count(&m), before + 2);
    assert_eq!(
        m.label_keys().unwrap(),
        BTreeMap::from([("room".to_string(), 2)])
    );
    assert_eq!(
        m.label_values("room").unwrap(),
        BTreeMap::from([("attic".to_string(), 1), ("hall".to_string(), 1)])
    );
}

#[test]
fn declare_labels_sets_from_now_only_what_differs() {
    let mut m = model();
    let a = m
        .define_many(&[spec("plant/a/temperature").label("room", "hall")])
        .unwrap()[0]
        .id;
    let out = m
        .declare_labels(a, &[("room", "hall"), ("floor", "1")])
        .unwrap();
    assert_eq!((out.recorded, out.duplicates), (1, 1));
    let h = m.label_history(a).unwrap();
    assert_eq!(h.len(), 2);
    assert_eq!(h[1].from, Effective::At(m.now));
}

#[test]
fn define_many_refuses_a_bad_label_on_an_existing_series_q10175() {
    let mut m = model();
    m.define_many(&[spec("plant/a/temperature")]).unwrap();
    let before = entry_count(&m);
    let err = m
        .define_many(&[spec("plant/a/temperature").label("site", "x")])
        .unwrap_err();
    assert_eq!(
        err,
        Error::DefineLabels(LabelError::Reserved { key: "site".into() })
    );
    assert_eq!(entry_count(&m), before);
}

#[test]
fn declare_labels_takes_now_from_the_engine_clock_when_the_wall_jumps_back_q10081() {
    let mut m = model();
    let a = m
        .define_many(&[spec("plant/a/temperature").label("room", "hall")])
        .unwrap()[0]
        .id;
    m.wall -= HOUR;
    m.declare_labels(a, &[("floor", "1")]).unwrap();
    let h = m.label_history(a).unwrap();
    assert_eq!(h[1].from, Effective::At(m.now));
    assert_ne!(h[1].from, Effective::At(m.wall));
}

#[test]
fn labels_survive_a_restart_and_equal_the_fold_from_origin() {
    let mut m = model();
    let a = m
        .define_many(&[spec("plant/a/temperature").label("room", "hall")])
        .unwrap()[0]
        .id;
    m.set_labels(
        a,
        Effective::At(T0),
        LabelChange::new().set("room", "attic"),
    )
    .unwrap();
    m.crash();
    assert!(m.labels(a).is_err());
    m.restart();
    let log = from_origin(&m);
    assert_eq!(log.entries().len(), 2);
    assert_eq!(
        m.label_history(a).unwrap(),
        log.history(m.registry().unwrap(), a)
    );
    assert_eq!(m.labels(a).unwrap(), labels(&[("room", "attic")]));
    assert_eq!(m.orphaned_label_entries().unwrap(), 0);
}

/// A model whose labels sit below and above its checkpoint, uploaded.
fn labelled_checkpointed_model() -> (Model, SeriesId) {
    let mut m = Model::new(kvik_model::engine::Config::default(), vec![], T0 + HOUR);
    let s = m
        .define_many(&[spec("plant/line-1/temperature").label("room", "hall")])
        .unwrap()[0]
        .id;
    for (t, v) in [(0, 0.0), (20, 1.0), (40, 2.0), (130, 3.0)] {
        m.ingest(vec![Reading::num(s, T0 + t * SECOND, v)]).unwrap();
    }
    m.set_labels(s, Effective::At(T0), LabelChange::new().set("floor", "1"))
        .unwrap();
    m.seal_active();
    m.compact(None).unwrap();
    m.checkpoint().unwrap();
    for (t, v) in [(150, 4.0), (200, 5.0)] {
        m.ingest(vec![Reading::num(s, T0 + t * SECOND, v)]).unwrap();
    }
    m.set_labels(
        s,
        Effective::At(T0 + MINUTE),
        LabelChange::new().remove("room"),
    )
    .unwrap();
    m.seal_active();
    assert_eq!(m.upload_checkpoints(), 1);
    (m, s)
}

#[test]
fn labels_are_unavailable_while_restoring_and_folded_from_origin_after() {
    let (mut m, s) = labelled_checkpointed_model();
    let want = m.label_history(s).unwrap();
    assert_eq!(want.len(), 3);
    let mut r = restore_in_progress(&mut m, &BTreeMap::new());
    assert!(r.restoring());
    assert_eq!(r.labels(s), Err(Error::LabelsUnavailable));
    assert_eq!(r.label_history(s), Err(Error::LabelsUnavailable));
    assert_eq!(r.label_keys(), Err(Error::LabelsUnavailable));
    let before = r.disk.live_entries().len();
    assert_eq!(
        r.set_labels(s, Effective::Always, LabelChange::new().set("a", "b")),
        Err(Error::LabelsUnavailable)
    );
    assert_eq!(
        r.define_many(&[spec("plant/x/temperature").label("a", "b")]),
        Err(Error::LabelsUnavailable)
    );
    assert_eq!(
        r.define_many(&[spec("plant/line-1/temperature").label("a", "b")]),
        Err(Error::LabelsUnavailable)
    );
    assert_eq!(r.disk.live_entries().len(), before);
    assert_eq!(
        r.define_many(&[spec("plant/line-1/temperature")]).unwrap(),
        vec![Defined {
            id: s,
            labels_ignored: false
        }]
    );
    while r.restore_step().unwrap().is_some() {}
    assert!(!r.restoring());
    assert!(r.disk.restore.as_ref().unwrap().checkpoint.is_some());
    assert_eq!(r.label_history(s).unwrap(), want);
    let log = from_origin(&r);
    assert_eq!(
        r.label_history(s).unwrap(),
        log.history(r.registry().unwrap(), s)
    );
    assert_eq!(
        r.labels_at(s, T0, LabelView::Current).unwrap(),
        labels(&[("floor", "1"), ("room", "hall")])
    );
}

#[test]
fn labels_are_unchanged_by_compaction_and_release() {
    let mut m = model();
    m.clock_synchronised = true;
    let s = m
        .define_many(&[spec("plant/a/temperature").label("room", "hall")])
        .unwrap()[0]
        .id;
    for k in 0..3 {
        m.ingest(vec![Reading::num(s, T0 + k * SECOND, 1.0)])
            .unwrap();
        m.set_labels(
            s,
            Effective::At(T0 + k),
            LabelChange::new().set("floor", &k.to_string()),
        )
        .unwrap();
        m.seal_active();
    }
    let want = m.label_history(s).unwrap();
    assert_eq!(want.len(), 4);
    m.compact(None).unwrap();
    m.advance(8 * 24 * HOUR);
    assert!(m.release().is_empty());
    assert_eq!(m.label_history(s).unwrap(), want);
    m.crash();
    m.restart();
    assert_eq!(m.label_history(s).unwrap(), want);
    assert_eq!(from_origin(&m).history(m.registry().unwrap(), s), want);
}

/// Q-11535: spec §7 Release holds a segment holding a label change until a label part covers it.
#[test]
fn a_sealed_segment_holding_a_label_change_is_held_from_release() {
    let mut m = model();
    m.clock_synchronised = true;
    let s = m.define_many(&[spec("plant/a/temperature")]).unwrap()[0].id;
    for k in 0..3 {
        m.ingest(vec![Reading::num(s, T0 + k * SECOND, 1.0)])
            .unwrap();
        if k == 1 {
            m.set_labels(
                s,
                Effective::At(T0 + k),
                LabelChange::new().set("floor", "1"),
            )
            .unwrap();
        }
        m.seal_active();
    }
    m.compact(None).unwrap();
    m.advance(8 * 24 * HOUR);
    let labelled = *m
        .disk
        .files
        .iter()
        .find(|(_, f)| {
            f.class == FileClass::Segment
                && f.entries().any(|e| matches!(e.body, EntryBody::Label(_)))
        })
        .unwrap()
        .0;
    let released = m.release();
    assert_eq!(released.len(), 1, "{released:?}");
    assert!(released[0] < labelled);
    assert!(m.release_holds(labelled).contains(&Held::NoLabelPart));
}
