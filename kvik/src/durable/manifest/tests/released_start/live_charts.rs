//! Live `Buckets` and `Calendar` across a release under the session (query design I6, I7; QE-6).

use super::*;
use crate::config::ReaderConfig;
use crate::read::{
    Aggregate, Answer, CalendarPeriod, ChartData, LiveEvent, LiveOptions, Query, ReadAnswer,
    Resolution, Updated, WindowResult,
};
use crate::store::Reader;
use crate::time::{LocalDate, TimeRange};

fn queries(id: SeriesId) -> [Query; 2] {
    [
        Query::Buckets {
            series: id,
            range: TimeRange::new(Timestamp(0), Timestamp(3_000)),
            resolution: Resolution::Step(Duration::from_nanos(500)),
        },
        Query::Calendar {
            series: id,
            period: CalendarPeriod::Day(LocalDate::new(1970, 1, 1)),
            zone: None,
            aggregate: Aggregate::Count,
        },
    ]
}

/// What the consumer of a `Buckets` and a `Calendar` holds after every batch until a call brings none.
fn drain(
    r: &Rig,
    s: &mut crate::LiveSession,
    held: &mut (Option<ChartData>, Option<WindowResult>),
) {
    for _ in 0..64 {
        r.clock.advance(Duration::from_millis(200));
        let Some(b) = s.next(Duration::ZERO).unwrap() else {
            return;
        };
        for (_, e) in b.events {
            match e {
                LiveEvent::Opened(Answer::Buckets(c))
                | LiveEvent::Updated(Updated::Chart { chart: c, .. }) => held.0 = Some(c),
                LiveEvent::Opened(Answer::Calendar(w))
                | LiveEvent::Updated(Updated::Window { result: w, .. }) => held.1 = Some(w),
                LiveEvent::Updated(Updated::Buckets { buckets, .. }) => {
                    let Some(ChartData::Buckets { buckets: h, .. }) = held.0.as_mut() else {
                        panic!("buckets held");
                    };
                    for b in buckets {
                        let from = b.from;
                        *h.iter_mut().find(|x| x.from == from).expect("held") = b;
                    }
                }
                LiveEvent::Reset { .. } | LiveEvent::Gap { .. } => {}
                e => panic!("{e:?}"),
            }
        }
    }
    panic!("no end of batches");
}

fn statics(r: &Rig, id: SeriesId) -> (Option<ChartData>, Option<WindowResult>) {
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let snap = reader.snapshot().unwrap();
    let [b, c] = queries(id);
    let (ReadAnswer::Buckets(b), ReadAnswer::Calendar(c)) =
        (snap.read(&b).unwrap(), snap.read(&c).unwrap())
    else {
        unreachable!()
    };
    (Some(b), Some(c))
}

#[test]
fn a_live_buckets_and_calendar_read_across_a_release_under_the_session_equal_the_static_reads() {
    let (r, w, id) = sealed_store("live-charts-release", 3);
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let mut s = reader.session();
    for q in queries(id) {
        s.open(q, LiveOptions::default()).unwrap();
    }
    let mut held = (None, None);
    drain(&r, &mut s, &mut held);
    assert_eq!(held, statics(&r, id));
    let gone = compact_and_release(&r, &w, 2, true);
    emit(&w, id, 1_000, "ABOVE");
    emit(&w, id, 12, "LATE");
    drain(&r, &mut s, &mut held);
    assert_eq!(held, statics(&r, id));
    unlink(&r, &gone);
    emit(&w, id, 5, "LATER");
    emit(&w, id, 2_000, "NEWEST");
    drain(&r, &mut s, &mut held);
    assert_eq!(held, statics(&r, id));
    w.shutdown().unwrap();
}
