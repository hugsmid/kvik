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
fn last_released(r: &Rig) -> Position {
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

fn history(r: &Rig, id: SeriesId) -> Vec<Fact> {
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
