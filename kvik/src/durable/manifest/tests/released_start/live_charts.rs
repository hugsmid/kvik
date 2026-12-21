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

#[test]
fn a_release_met_mid_catch_up_reopens_buckets_and_calendar_equal_to_the_static_reads() {
    use crate::read::Selection;
    let (r, w, id) = sealed_store("probe-live-charts-release-mid-catch-up", 3);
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
    let narrow = Query::Buckets {
        series: id,
        range: TimeRange::new(Timestamp(0), Timestamp(3_000)),
        resolution: Resolution::Step(Duration::from_nanos(10)),
    };
    let ids: Vec<_> = [narrow.clone(), queries(id)[1].clone()]
        .into_iter()
        .map(|q| s.open(q, LiveOptions::default()).unwrap())
        .collect();
    let first = s.next(Duration::ZERO).unwrap().unwrap();
    let gone = compact_and_release(&r, &w, 2, true);
    emit(&w, id, 1_000, "ABOVE");
    unlink(&r, &gone);
    let mut events = first.events;
    let mut idle = 0;
    while idle < 6 {
        r.clock.advance(Duration::from_millis(200));
        match s.next(Duration::ZERO).unwrap() {
            Some(b) => {
                idle = 0;
                events.extend(b.events);
            }
            None => idle += 1,
        }
    }
    let mut held = (None, None);
    let mut opened = [0, 0];
    for (x, e) in events {
        if !ids.contains(&x) {
            continue;
        }
        match e {
            LiveEvent::Opened(Answer::Buckets(c)) => {
                opened[0] += 1;
                held.0 = Some(c)
            }
            LiveEvent::Updated(Updated::Chart { chart: c, .. }) => held.0 = Some(c),
            LiveEvent::Opened(Answer::Calendar(w)) => {
                opened[1] += 1;
                held.1 = Some(w)
            }
            LiveEvent::Updated(Updated::Window { result: w, .. }) => held.1 = Some(w),
            LiveEvent::Updated(Updated::Buckets { buckets, .. }) => {
                let Some(ChartData::Buckets { buckets: h, .. }) = held.0.as_mut() else {
                    panic!("buckets held");
                };
                for b in buckets {
                    let from = b.from;
                    *h.iter_mut().find(|x| x.from == from).expect("held") = b;
                }
            }
            _ => {}
        }
    }
    assert_eq!(opened, [2, 2]);
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let ReadAnswer::Buckets(want) = reader.snapshot().unwrap().read(&narrow).unwrap() else {
        unreachable!()
    };
    assert_eq!(held.0, Some(want));
    assert_eq!(held.1, statics(&r, id).1);
    w.shutdown().unwrap();
}

#[test]
fn a_live_rolling_window_across_a_release_under_the_session_equals_the_static_read() {
    let (r, w, id) = sealed_store("live-window-release", 3);
    let q = Query::Window {
        series: id,
        window: crate::read::Window::rolling(Duration::from_secs(600)),
        aggregate: Aggregate::Count,
    };
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let mut s = reader.session();
    s.open(q.clone(), LiveOptions::default()).unwrap();
    let now = || r.clock.wall().0;
    let mut held = None;
    let mut at = 0;
    let mut step = |s: &mut crate::LiveSession| {
        for _ in 0..64 {
            r.clock.advance(Duration::from_millis(200));
            let Some(b) = s.next(Duration::ZERO).unwrap() else {
                break;
            };
            at = b.now.0;
            for (_, e) in b.events {
                match e {
                    LiveEvent::Opened(Answer::Window(x))
                    | LiveEvent::Updated(Updated::Window { result: x, .. }) => held = Some(x),
                    LiveEvent::Reset { .. } | LiveEvent::Gap { .. } => {}
                    e => panic!("{e:?}"),
                }
            }
        }
        let snap = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone()))
            .unwrap()
            .snapshot()
            .unwrap();
        // The window as of the last batch's `now`, which a consumer holds until the next (Q-11830).
        let fixed = Query::Window {
            series: id,
            window: crate::read::Window::Absolute(TimeRange::new(
                Timestamp(at - 600_000_000_000),
                Timestamp(at),
            )),
            aggregate: Aggregate::Count,
        };
        let ReadAnswer::Window(want) = snap.read(&fixed).unwrap() else {
            unreachable!()
        };
        assert_eq!(held.as_ref(), Some(&want));
    };
    emit(&w, id, now() - 5_000_000_000, "INSIDE");
    step(&mut s);
    let gone = compact_and_release(&r, &w, 2, true);
    emit(&w, id, now() - 1_000_000_000, "ABOVE");
    emit(&w, id, now() - 9_000_000_000, "LATE");
    step(&mut s);
    unlink(&r, &gone);
    emit(&w, id, now() - 2_000_000_000, "NEWEST");
    step(&mut s);
    w.shutdown().unwrap();
}
