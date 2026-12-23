//! A `Tail` from a start below the kept log (query design A1.6 QE-4; Q-8305).

use super::*;
use crate::config::ReaderConfig;
use crate::read::{Appended, LiveEvent, LiveOptions, Query, Selection, View};
use crate::store::Reader;
use crate::types::{Fact, Position, SavedPoint};

/// What a `Tail` of every series from `start` is sent until a call brings nothing: its `Lagged` spans and facts.
fn tail(r: &Rig, start: crate::Start) -> (Vec<(Position, Position)>, Vec<Fact>) {
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let mut s = reader.session();
    s.open(
        Query::Tail {
            sel: Selection::all(),
            start,
        },
        LiveOptions::default().max_rows(2),
    )
    .unwrap();
    let (mut lagged, mut facts) = (Vec::new(), Vec::new());
    while let Some(b) = s.next(Duration::ZERO).unwrap() {
        for (_, e) in b.events {
            match e {
                LiveEvent::Lagged { from, to } => lagged.push((from, to)),
                LiveEvent::Appended(Appended::Facts(f)) => facts.extend(f),
                _ => {}
            }
        }
    }
    (lagged, facts)
}

/// The position below the kept log's first batch: the last released.
pub(super) fn last_released(r: &Rig) -> Position {
    let mut reader = log_reader(&r.dir, &r.config.env).unwrap();
    let first = reader
        .refresh()
        .unwrap()
        .events
        .into_iter()
        .find_map(|e| match e {
            kvik_log::reader::ReadEvent::Batch(b) => Some(b.first),
            _ => None,
        })
        .unwrap();
    Position::new(first.generation, first.sequence - 1)
}

pub(super) fn history(r: &Rig, id: SeriesId) -> Vec<Fact> {
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let all = Timestamp(i64::MIN)..Timestamp(i64::MAX);
    reader
        .facts(id, all, View::History)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn a_tail_from_below_the_kept_log_is_lagged_once_to_the_last_released_and_goes_on_above_it() {
    let r = released_store("tail-from-released");
    let to = last_released(&r);
    let id = SeriesId(1);
    let above: Vec<Fact> = history(&r, id)
        .into_iter()
        .filter(|f| f.position > to)
        .collect();
    assert!(!above.is_empty());
    let first = Position::new(to.generation, 1);
    let stamp = log_reader(&r.dir, &r.config.env).unwrap().state().stamp;
    let point = SavedPoint {
        position: first,
        stamp: crate::types::ResetStamp {
            sequence: stamp.sequence,
            nonce: stamp.nonce,
        },
    };
    for start in [
        crate::Start::Time(Timestamp(0)),
        crate::Start::Position(point),
    ] {
        let (lagged, facts) = tail(&r, start);
        let from = match start {
            crate::Start::Position(p) => {
                Position::new(p.position.generation, p.position.sequence + 1)
            }
            _ => lagged[0].0,
        };
        assert_eq!(lagged, [(from, to)], "{start:?}");
        assert_eq!(facts, above, "{start:?}");
    }
}

#[test]
fn a_release_during_catch_up_is_lagged_once_and_loses_nothing_untold() {
    let (r, w, id) = sealed_store("probe-release-during", 3);
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let mut s = reader.session();
    s.open(
        Query::Tail {
            sel: Selection::all(),
            start: crate::Start::Time(Timestamp(0)),
        },
        LiveOptions::default().max_rows(2),
    )
    .unwrap();
    let (mut lagged, mut facts, mut gaps) = (Vec::new(), Vec::<Fact>::new(), Vec::new());
    let mut take = |b: crate::read::UpdateBatch, lagged: &mut Vec<(Position, Position)>| {
        for (_, e) in b.events {
            match e {
                LiveEvent::Lagged { from, to } => lagged.push((from, to)),
                LiveEvent::Appended(Appended::Facts(f)) => facts.extend(f),
                LiveEvent::Gap { first, last } => gaps.push((first, last)),
                _ => {}
            }
        }
    };
    take(s.next(Duration::ZERO).unwrap().unwrap(), &mut lagged);
    let gone = compact_and_release(&r, &w, 2, true);
    emit(&w, id, 1_000, "ABOVE");
    unlink(&r, &gone);
    let mut idle = 0;
    let mut errors = Vec::new();
    while idle < 6 {
        match s.next(Duration::ZERO) {
            Ok(Some(b)) => {
                idle = 0;
                take(b, &mut lagged);
            }
            Ok(None) => idle += 1,
            Err(e) => {
                idle += 1;
                errors.push(format!("{e:?}"));
            }
        }
    }
    w.shutdown().unwrap();
    drop(w);
    let to = last_released(&r);
    let all = history(&r, id);
    let pos: Vec<Position> = facts.iter().map(|f| f.position).collect();
    assert!(errors.is_empty(), "{errors:?}");
    assert!(pos.windows(2).all(|p| p[0] < p[1]));
    assert_eq!(lagged.len(), 1);
    assert_eq!(lagged[0].1, to);
    let told = |p: Position| lagged.iter().any(|(a, b)| *a <= p && p <= *b);
    let owed: Vec<Position> = all
        .iter()
        .map(|f| f.position)
        .filter(|p| !told(*p))
        .collect();
    assert_eq!(pos, owed);
}

/// Three sealed segments with a series `a/c/late` defined in the second.
fn late_store(name: &str) -> (Rig, Arc<Writer>, SeriesId) {
    let (r, w, id) = sealed_store(name, 1);
    let late = w
        .define(&SeriesSpec::new("a/c/late", Kind::Text, ""))
        .unwrap();
    for k in 1..3 {
        emit(&w, late, 10 * k, &format!("LATE-{k}"));
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, id, 10 * k + 1, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k as u64
        });
    }
    (r, w, late)
}

#[test]
fn a_tail_from_above_the_release_selects_by_pattern_a_series_defined_in_the_released_span() {
    let (r, w, late) = late_store("tail-names-released");
    let gone = compact_and_release(&r, &w, 2, true);
    emit(&w, late, 1_000, "ABOVE");
    w.shutdown().unwrap();
    drop(w);
    unlink(&r, &gone);
    let to = last_released(&r);
    let above: Vec<Fact> = history(&r, late)
        .into_iter()
        .filter(|f| f.position > to)
        .collect();
    assert!(!above.is_empty());
    let stamp = log_reader(&r.dir, &r.config.env).unwrap().state().stamp;
    let point = SavedPoint {
        position: to,
        stamp: crate::types::ResetStamp {
            sequence: stamp.sequence,
            nonce: stamp.nonce,
        },
    };
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let mut s = reader.session();
    let opts = LiveOptions::default().max_rows(2);
    s.open(
        Query::Tail {
            sel: Selection::all(),
            start: crate::Start::Time(Timestamp(0)),
        },
        opts,
    )
    .unwrap();
    let named = s
        .open(
            Query::Tail {
                sel: crate::consume::Select::Names("a/c/*".into()).into(),
                start: crate::Start::Position(point),
            },
            opts,
        )
        .unwrap();
    let mut facts = Vec::new();
    while let Some(b) = s.next(Duration::ZERO).unwrap() {
        for (t, e) in b.events {
            match e {
                LiveEvent::Appended(Appended::Facts(f)) if t == named => facts.extend(f),
                LiveEvent::Lagged { .. } if t == named => {
                    panic!("a start at the release is lagged")
                }
                _ => {}
            }
        }
    }
    assert_eq!(facts, above);
}

#[test]
fn a_tail_above_a_release_met_mid_catch_up_selects_by_pattern_a_series_defined_below_it() {
    let (r, w, late) = late_store("tail-names-mid");
    r.clock.advance(Duration::from_secs(1));
    let since = r.clock.wall();
    emit(&w, late, 1_000, "ABOVE");
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let mut s = reader.session();
    let opts = LiveOptions::default().max_rows(1);
    s.open(
        Query::Tail {
            sel: Selection::all(),
            start: crate::Start::Time(Timestamp(0)),
        },
        opts,
    )
    .unwrap();
    let named = s
        .open(
            Query::Tail {
                sel: crate::consume::Select::Names("a/c/*".into()).into(),
                start: crate::Start::Time(since),
            },
            opts,
        )
        .unwrap();
    let mut facts = Vec::new();
    let mut take = |b: crate::read::UpdateBatch| {
        for (t, e) in b.events {
            if let (true, LiveEvent::Appended(Appended::Facts(f))) = (t == named, e) {
                facts.extend(f);
            }
        }
    };
    take(s.next(Duration::ZERO).unwrap().unwrap());
    let gone = compact_and_release(&r, &w, 2, true);
    unlink(&r, &gone);
    while let Some(b) = s.next(Duration::ZERO).unwrap() {
        take(b);
    }
    w.shutdown().unwrap();
    let texts: Vec<Value> = facts.into_iter().map(|f| f.value).collect();
    assert_eq!(texts, [Value::Text("ABOVE".into())]);
}

#[test]
fn a_loss_above_a_release_during_catch_up_is_named_once() {
    let (r, w, id) = sealed_store("tail-gap-released", 3);
    emit(&w, id, 500, "HIGH-1");
    emit(&w, id, 501, "HIGH-2");
    w.shutdown().unwrap();
    drop(w);
    damage(&r.fs, &r.dir, b"HIGH-1");
    let w = Writer::open(&r.config).unwrap();
    emit(&w, id, 1_000, "ABOVE");
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let mut s = reader.session();
    s.open(
        Query::Tail {
            sel: Selection::all(),
            start: crate::Start::Time(Timestamp(0)),
        },
        LiveOptions::default().max_rows(1),
    )
    .unwrap();
    let mut gaps = Vec::new();
    let take = |b: crate::read::UpdateBatch, gaps: &mut Vec<(Position, Position)>| {
        for (_, e) in b.events {
            if let LiveEvent::Gap { first, last } = e {
                gaps.push((first, last));
            }
        }
    };
    take(s.next(Duration::ZERO).unwrap().unwrap(), &mut gaps);
    let gone = compact_and_release(&r, &w, 2, true);
    unlink(&r, &gone);
    while let Some(b) = s.next(Duration::ZERO).unwrap() {
        take(b, &mut gaps);
    }
    w.shutdown().unwrap();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
}

#[test]
fn a_loss_just_above_a_release_met_mid_catch_up_is_named_as_a_fresh_tail_names_it() {
    let (r, w, id) = sealed_store("tail-gap-floor", 3);
    emit(&w, id, 500, "HIGH-1");
    emit(&w, id, 501, "HIGH-2");
    w.shutdown().unwrap();
    drop(w);
    damage(&r.fs, &r.dir, b"HIGH-1");
    let w = Writer::open(&r.config).unwrap();
    emit(&w, id, 1_000, "ABOVE");
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let mut s = reader.session();
    s.open(
        Query::Tail {
            sel: Selection::all(),
            start: crate::Start::Time(Timestamp(0)),
        },
        LiveOptions::default().max_rows(1),
    )
    .unwrap();
    let mut gaps = Vec::new();
    let take = |b: crate::read::UpdateBatch, gaps: &mut Vec<(Position, Position)>| {
        for (_, e) in b.events {
            if let LiveEvent::Gap { first, last } = e {
                gaps.push((first, last));
            }
        }
    };
    take(s.next(Duration::ZERO).unwrap().unwrap(), &mut gaps);
    let gone = compact_and_release(&r, &w, 3, true);
    unlink(&r, &gone);
    while let Some(b) = s.next(Duration::ZERO).unwrap() {
        take(b, &mut gaps);
    }
    let mut fresh = reader.session();
    fresh
        .open(
            Query::Tail {
                sel: Selection::all(),
                start: crate::Start::Time(Timestamp(0)),
            },
            LiveOptions::default(),
        )
        .unwrap();
    let mut seeded = Vec::new();
    while let Some(b) = fresh.next(Duration::ZERO).unwrap() {
        take(b, &mut seeded);
    }
    w.shutdown().unwrap();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps, seeded, "below {:?}", last_released(&r));
}
