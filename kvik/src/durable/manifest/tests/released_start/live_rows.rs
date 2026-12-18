//! Live `Facts` and `At` across a release under the session (query design I6, I7; QE-5).

use super::*;
use crate::config::ReaderConfig;
use crate::read::{
    Answer, Appended, LiveEvent, LiveId, LiveOptions, Query, Selection, View, row_key,
};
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

/// Every event of every batch until six calls in a row bring none.
fn events_to_rest(r: &Rig, s: &mut crate::LiveSession) -> Vec<(LiveId, LiveEvent)> {
    let (mut out, mut idle) = (Vec::new(), 0);
    while idle < 6 {
        r.clock.advance(Duration::from_millis(200));
        match s.next(Duration::ZERO).unwrap() {
            Some(b) => {
                idle = 0;
                out.extend(b.events);
            }
            None => idle += 1,
        }
    }
    out
}

/// A `Tail` from time 0 at one row a batch keeps the session catching up while two segments are released (Q-11490).
fn catching_session(reader: &Reader) -> (crate::LiveSession, LiveId) {
    let mut s = reader.session();
    let tail = s
        .open(
            Query::Tail {
                sel: Selection::all(),
                start: crate::Start::Time(Timestamp(0)),
            },
            LiveOptions::default().max_rows(1),
        )
        .unwrap();
    (s, tail)
}

#[test]
fn a_release_met_mid_catch_up_opens_a_facts_again_and_reads_an_at_again_at_the_cut() {
    let (r, w, id) = sealed_store("live-rows-release-mid-catch-up", 3);
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let (mut s, tail) = catching_session(&reader);
    let range: crate::time::TimeRange = (Timestamp(0)..Timestamp(11)).into();
    let f = s
        .open(
            Query::Facts {
                sel: Selection::all(),
                range,
                view: View::History,
            },
            LiveOptions::default(),
        )
        .unwrap();
    let t = Timestamp(10);
    let a = s
        .open(
            Query::At {
                series: id,
                t,
                view: View::Current,
            },
            LiveOptions::default(),
        )
        .unwrap();
    let first = s.next(Duration::ZERO).unwrap().unwrap();
    let gone = compact_and_release(&r, &w, 2, true);
    emit(&w, id, 1_000, "ABOVE");
    unlink(&r, &gone);
    let later = events_to_rest(&r, &mut s);
    let (mut rows, mut at) = (Vec::new(), None);
    for (x, e) in first.events.into_iter().chain(later.iter().cloned()) {
        match e {
            LiveEvent::Opened(Answer::Facts) if x == f => rows.clear(),
            LiveEvent::Appended(Appended::Facts(new)) if x == f => rows.extend(new),
            LiveEvent::Opened(Answer::At(new)) if x == a => at = new,
            LiveEvent::Corrected { rows: new, .. } if x == a => at = new.into_iter().next(),
            _ => {}
        }
    }
    let told =
        |id: LiveId, want: fn(&LiveEvent) -> bool| later.iter().any(|(x, e)| *x == id && want(e));
    assert!(told(tail, |e| matches!(e, LiveEvent::Lagged { .. })));
    assert!(told(f, |e| matches!(e, LiveEvent::Opened(Answer::Facts))));
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let want: Vec<Fact> = reader
        .facts_of(&[id], range, View::History)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(want.iter().map(|x| x.t.0).collect::<Vec<_>>(), [0, 1, 10]);
    assert_eq!(rows, want);
    assert_eq!(at, reader.at(id, t, View::Current).unwrap());
    assert_eq!(at.map(|x| x.t), Some(t));
    w.shutdown().unwrap();
}

#[test]
fn a_latest_joins_a_series_defined_in_a_release_met_mid_catch_up() {
    let (r, w, id) = sealed_store("live-latest-release-mid-catch-up", 1);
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
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let (mut s, _) = catching_session(&reader);
    let l = s
        .open(Query::Latest(Selection::all()), LiveOptions::default())
        .unwrap();
    let first = s.next(Duration::ZERO).unwrap().unwrap();
    let gone = compact_and_release(&r, &w, 2, true);
    emit(&w, id, 1_000, "ABOVE");
    unlink(&r, &gone);
    let later = events_to_rest(&r, &mut s);
    let shown = first.events.into_iter().chain(later).any(|(x, e)| {
        x == l
            && match e {
                LiveEvent::Opened(Answer::Latest(v)) => v.iter().any(|(y, _)| *y == late),
                LiveEvent::Joined { series, .. } => series == late,
                _ => false,
            }
    });
    assert!(
        reader
            .snapshot()
            .unwrap()
            .select(&Selection::all())
            .unwrap()
            .contains(&late)
    );
    assert!(
        shown,
        "the Latest never showed the series defined in the released span"
    );
    w.shutdown().unwrap();
}

/// A release (compact, release, unlink or not) landing between any two calls of a session that holds a `Tail` from
/// the start, a `Facts` and an `At`, with facts before it and late and new ones after.
#[derive(Clone, Debug)]
struct Case {
    rows: (usize, usize),
    at: i64,
    before: Vec<i64>,
    calls: usize,
    released: usize,
    unlinked: bool,
    after: Vec<i64>,
}

fn case() -> impl proptest::strategy::Strategy<Value = Case> {
    use proptest::prelude::*;
    let t = prop_oneof![0i64..40, Just(1_000i64)];
    (
        (1usize..4, 1usize..5),
        prop::sample::select(vec![0i64, 5, 10, 15, 25, i64::MAX]),
        prop::collection::vec(t.clone(), 0..4),
        0usize..6,
        (1usize..3, any::<bool>()),
        prop::collection::vec(t, 0..4),
    )
        .prop_map(
            |(rows, at, before, calls, (released, unlinked), after)| Case {
                rows,
                at,
                before,
                calls,
                released,
                unlinked,
                after,
            },
        )
}

fn release_case(c: &Case) {
    let (r, w, id) = sealed_store("live-rows-release-property", 3);
    for (k, t) in c.before.iter().enumerate() {
        emit(&w, id, *t, &format!("BEFORE-{k}"));
    }
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let mut s = reader.session();
    let start = crate::Start::Time(Timestamp(0));
    let q = Query::Tail {
        sel: Selection::all(),
        start,
    };
    s.open(q, LiveOptions::default().max_rows(c.rows.0))
        .unwrap();
    let range: crate::time::TimeRange = (Timestamp(0)..Timestamp(i64::MAX)).into();
    let fq = Query::Facts {
        sel: Selection::all(),
        range,
        view: View::History,
    };
    let f = s
        .open(fq, LiveOptions::default().max_rows(c.rows.1))
        .unwrap();
    let t = Timestamp(c.at);
    let aq = Query::At {
        series: id,
        t,
        view: View::Current,
    };
    let a = s.open(aq, LiveOptions::default()).unwrap();
    let (mut rows, mut at) = (Vec::new(), None);
    let mut take = |x: LiveId, e: LiveEvent| match e {
        LiveEvent::Opened(Answer::Facts) if x == f => rows.clear(),
        LiveEvent::Appended(Appended::Facts(new)) if x == f => rows.extend(new),
        LiveEvent::Corrected {
            series,
            span,
            rows: new,
        } if x == f => {
            rows.retain(|r: &Fact| !(r.series == series && span.from <= r.t && r.t < span.to));
            rows.extend(new);
            rows.sort_by_key(row_key);
        }
        LiveEvent::Opened(Answer::At(new)) if x == a => at = new,
        LiveEvent::Corrected { rows: new, .. } if x == a => at = new.into_iter().next(),
        _ => {}
    };
    for _ in 0..c.calls {
        r.clock.advance(Duration::from_millis(200));
        if let Some(b) = s.next(Duration::ZERO).unwrap() {
            b.events.into_iter().for_each(|(x, e)| take(x, e));
        }
    }
    let gone = compact_and_release(&r, &w, c.released, true);
    for (k, t) in c.after.iter().enumerate() {
        emit(&w, id, *t, &format!("AFTER-{k}"));
    }
    if c.unlinked {
        unlink(&r, &gone);
    }
    events_to_rest(&r, &mut s)
        .into_iter()
        .for_each(|(x, e)| take(x, e));
    let fresh = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let want: Vec<Fact> = fresh
        .facts_of(&[id], range, View::History)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    w.shutdown().unwrap();
    assert_eq!(rows, want, "{c:?}");
    assert_eq!(at, fresh.at(id, t, View::Current).unwrap(), "{c:?}");
}

#[test]
fn a_live_facts_and_at_across_a_release_landing_between_any_two_calls_equal_the_static_reads() {
    use proptest::test_runner::{Config, TestRunner};
    // Each case seals three segments and compacts two: an eighth of the configured cases.
    let cases = (Config::default().cases / 8).max(8);
    let mut runner = TestRunner::new(Config {
        cases,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&case(), |c| {
            release_case(&c);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_release_after_one_catch_up_call_of_one_row_brings_the_facts_and_at_to_the_static_reads() {
    release_case(&Case {
        rows: (1, 1),
        at: 5,
        before: vec![],
        calls: 1,
        released: 1,
        unlinked: true,
        after: vec![],
    });
}

/// The gaps told to a `Tail` from the start at one row a batch in a reader process, with a loss above the lowest two
/// segments and their release landed at the `at`-th mark read of the reader.
fn gaps_with_a_release_landed_at(at: u64) -> Vec<(crate::Position, crate::Position)> {
    let (r, w, id) = sealed_store(&format!("live-rows-landed-{at}"), 3);
    emit(&w, id, 500, "HIGH-1");
    emit(&w, id, 501, "HIGH-2");
    w.shutdown().unwrap();
    drop(w);
    damage(&r.fs, &r.dir, b"HIGH-1");
    let w = Writer::open(&r.config).unwrap();
    emit(&w, id, 1_000, "ABOVE");
    let twin = Rig {
        fs: r.fs.clone(),
        clock: r.clock.clone(),
        dir: r.dir.clone(),
        config: r.config.clone(),
    };
    let writer = w.clone();
    let release = Box::new(move || {
        let gone = compact_and_release(&twin, &writer, 2, true);
        unlink(&twin, &gone);
    });
    let mut env = r.config.env.clone();
    env.fs = crate::durable::read::live::discards::hooked(env.fs.clone(), at, release);
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(env)).unwrap();
    let (mut s, _) = catching_session(&reader);
    let gaps = events_to_rest(&r, &mut s)
        .into_iter()
        .filter_map(|(_, e)| match e {
            LiveEvent::Gap { first, last } => Some((first, last)),
            _ => None,
        })
        .collect();
    w.shutdown().unwrap();
    gaps
}

#[test]
fn a_loss_above_a_release_landed_at_any_mark_read_of_a_catch_up_is_named_once() {
    for at in 1..=16 {
        assert_eq!(
            gaps_with_a_release_landed_at(at).len(),
            1,
            "release at mark read {at}"
        );
    }
}
