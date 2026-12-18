//! Live `Facts` and `At` across a release under the session (query design I6, I7; QE-5).

use super::*;
use crate::config::ReaderConfig;
use crate::read::{Answer, Appended, LiveEvent, LiveOptions, Query, Selection, View, row_key};
use crate::store::Reader;
use crate::types::Fact;

/// What the consumer of a `Facts` and an `At` holds after every batch until a call brings none.
fn drain(r: &Rig, s: &mut crate::LiveSession, rows: &mut Vec<Fact>, at: &mut Option<Fact>) {
    for _ in 0..64 {
        r.clock.advance(Duration::from_millis(200));
        let Some(b) = s.next(Duration::ZERO).unwrap() else {
            return;
        };
        for (id, e) in b.events {
            match (id.0, e) {
                (_, LiveEvent::Opened(Answer::Facts)) => rows.clear(),
                (_, LiveEvent::Opened(Answer::At(f))) => *at = f,
                (_, LiveEvent::Appended(Appended::Facts(f))) => rows.extend(f),
                (
                    1,
                    LiveEvent::Corrected {
                        series,
                        span,
                        rows: new,
                    },
                ) => {
                    rows.retain(|f| !(f.series == series && span.from <= f.t && f.t < span.to));
                    rows.extend(new);
                    rows.sort_by_key(row_key);
                }
                (2, LiveEvent::Corrected { rows: new, .. }) => *at = new.into_iter().next(),
                (_, e) => panic!("{e:?}"),
            }
        }
    }
    panic!("no end of batches");
}

fn statics(r: &Rig, id: SeriesId, t: Timestamp) -> (Vec<Fact>, Option<Fact>) {
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let all = Timestamp(i64::MIN)..Timestamp(i64::MAX);
    let rows = reader
        .facts(id, all, View::History)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    (rows, reader.at(id, t, View::Current).unwrap())
}

#[test]
fn a_live_facts_and_at_read_across_a_release_under_the_session_equal_the_static_reads() {
    let (r, w, id) = sealed_store("live-rows-release", 3);
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let mut s = reader.session();
    let q = Query::Facts {
        sel: Selection::all(),
        range: (Timestamp(i64::MIN)..Timestamp(i64::MAX)).into(),
        view: View::History,
    };
    s.open(q, LiveOptions::default().max_rows(1)).unwrap();
    let t = Timestamp(15);
    s.open(
        Query::At {
            series: id,
            t,
            view: View::Current,
        },
        LiveOptions::default(),
    )
    .unwrap();
    let (mut rows, mut at) = (Vec::new(), None);
    drain(&r, &mut s, &mut rows, &mut at);
    assert_eq!((rows.clone(), at.clone()), statics(&r, id, t));
    let gone = compact_and_release(&r, &w, 2, true);
    emit(&w, id, 1_000, "ABOVE");
    emit(&w, id, 12, "LATE");
    drain(&r, &mut s, &mut rows, &mut at);
    assert_eq!((rows.clone(), at.clone()), statics(&r, id, t));
    assert_eq!(at.as_ref().map(|f| f.t), Some(Timestamp(12)));
    unlink(&r, &gone);
    emit(&w, id, 5, "LATER");
    emit(&w, id, 2_000, "NEWEST");
    drain(&r, &mut s, &mut rows, &mut at);
    assert_eq!((rows, at), statics(&r, id, t));
    w.shutdown().unwrap();
}
