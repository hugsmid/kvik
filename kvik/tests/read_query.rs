//! `read(&Query)` beyond the snapshot property: one cut under a concurrent writer, `NotLive`, a named calendar zone.

mod common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use common::{BACKENDS, block_on, reader_on, start, store_on};
use kvik::{
    Aggregate, Backend, CalendarPeriod, Kind, Live, LiveOptions, LocalDate, Query, QueryError,
    ReadAnswer, Reader, Reading, Resolution, Select, Selection, SeriesId, SeriesSpec, Span, Store,
    TimeRange, Timestamp, Value, ValueType, View, Window, ZoneName,
};

fn at(secs: i64) -> Timestamp {
    start() + Span::from_secs(secs)
}

fn gauge(name: &str) -> SeriesSpec {
    SeriesSpec::new(
        name,
        Kind::Gauge {
            value: ValueType::F64,
        },
        "",
    )
}

fn unique(b: Backend, name: &str) -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!("rq-{b:?}-{name}-{}", N.fetch_add(1, Ordering::Relaxed))
}

fn all() -> TimeRange {
    TimeRange::from(at(-86_400)..at(86_400))
}

fn readings(ids: &[SeriesId], batch: &[(usize, i64, i32)]) -> Vec<Reading> {
    batch
        .iter()
        .map(|&(k, secs, v)| Reading::new(ids[k % ids.len()], at(secs), Value::F64(f64::from(v))))
        .collect()
}

fn open(b: Backend, name: &str) -> (Store, kvik::env::ManualClock, Vec<SeriesId>) {
    let (s, clock) = store_on(b, name);
    let ids = ["a/b/one", "a/b/two"]
        .iter()
        .map(|n| block_on(s.define_series(gauge(n))).unwrap())
        .collect();
    (s, clock, ids)
}

fn latest(r: &Reader, sel: Selection) -> Vec<(SeriesId, Live)> {
    match r.read(&Query::Latest(sel)).unwrap() {
        ReadAnswer::Latest(v) => v,
        other => panic!("Latest answered {other:?}"),
    }
}

#[test]
fn reader_read_of_latest_equals_select_then_live_at_one_snapshot() {
    for b in BACKENDS {
        let name = unique(b, "latest");
        let (s, clock, ids) = open(b, &name);
        block_on(s.emit(&readings(&ids, &[(0, 10, 1), (1, 20, 2)]))).unwrap();
        let r = Reader::open(reader_on(b, &name, &clock)).unwrap();
        r.refresh().unwrap();
        let snap = r.snapshot().unwrap();
        for sel in [Selection::all(), Selection::from(Select::Ids(vec![ids[1]]))] {
            let typed: Vec<(SeriesId, Live)> = snap
                .select(&sel)
                .unwrap()
                .into_iter()
                .map(|id| (id, snap.live(id).unwrap()))
                .collect();
            assert!(!typed.is_empty());
            assert_eq!(latest(&r, sel), typed, "{b:?}");
        }
        drop((snap, r, s));
        common::forget_env(&name);
    }
}

/// Event times stay at or before `now`, or live state never moves and the test has no power.
#[test]
fn reader_read_of_latest_never_mixes_two_cuts_under_a_concurrent_writer() {
    let b = Backend::Durable;
    let name = unique(b, "torn");
    let (s, clock, ids) = open(b, &name);
    block_on(s.emit(&readings(&ids, &[(0, -4_000, 0), (1, -4_000, 0)]))).unwrap();
    let r = Reader::open(reader_on(b, &name, &clock)).unwrap();
    r.refresh().unwrap();
    let done = AtomicBool::new(false);
    let mut torn = 0u64;
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for k in 1..=300i32 {
                let secs = i64::from(k) - 4_000;
                block_on(s.emit(&readings(&ids, &[(0, secs, k), (1, secs, k)]))).unwrap();
            }
            done.store(true, Ordering::SeqCst);
        });
        scope.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                r.refresh().unwrap();
            }
        });
        while !done.load(Ordering::SeqCst) {
            let values: Vec<_> = latest(&r, Selection::all())
                .into_iter()
                .map(|(_, l)| match l {
                    Live::Value(x) => Some(x.fact.value),
                    _ => None,
                })
                .collect();
            if values[0] != values[1] {
                torn += 1;
            }
        }
    });
    assert_eq!(torn, 0, "a Latest answer mixed two cuts");
    drop((r, s));
    common::forget_env(&name);
}

#[test]
fn not_live_names_the_shape_and_the_direction_in_its_fields_and_message() {
    for b in BACKENDS {
        let name = unique(b, "notlive");
        let (s, clock, ids) = open(b, &name);
        let r = Reader::open(reader_on(b, &name, &clock)).unwrap();
        let tail = Query::Tail {
            sel: Selection::all(),
            start: kvik::Start::Now,
        };
        for e in [
            r.read(&tail).unwrap_err(),
            r.snapshot().unwrap().read(&tail).unwrap_err(),
        ] {
            assert!(
                matches!(
                    e,
                    QueryError::NotLive {
                        shape: "Tail",
                        how: "by a static read"
                    }
                ),
                "{b:?}: {e:?}"
            );
            assert_eq!(e.to_string(), "Tail is not served by a static read");
        }
        let id = ids[0];
        let statics = [
            (
                "At",
                Query::At {
                    series: id,
                    t: at(0),
                    view: View::AsOf(kvik::Position::ORIGIN),
                },
            ),
            (
                "Facts",
                Query::Facts {
                    sel: Selection::all(),
                    range: all(),
                    view: View::AsOf(kvik::Position::ORIGIN),
                },
            ),
            (
                "Window",
                Query::Window {
                    series: id,
                    window: Window::rolling(Duration::from_secs(60)),
                    aggregate: Aggregate::Avg,
                },
            ),
            (
                "Buckets",
                Query::Buckets {
                    series: id,
                    range: all(),
                    resolution: Resolution::Auto { max_points: 3 },
                },
            ),
            (
                "Calendar",
                Query::Calendar {
                    series: id,
                    period: CalendarPeriod::Day(LocalDate::new(2026, 1, 5)),
                    zone: None,
                    aggregate: Aggregate::Avg,
                },
            ),
        ];
        let mut session = r.session();
        for (shape, q) in statics {
            let e = session.open(q, LiveOptions::default()).unwrap_err();
            assert!(
                matches!(e, QueryError::NotLive { shape: s, how: "live" } if s == shape),
                "{b:?}: {e:?}"
            );
            assert_eq!(e.to_string(), format!("{shape} is not served live"));
        }
        drop((session, r, s));
        common::forget_env(&name);
    }
}

#[test]
fn calendar_with_a_named_zone_answers_as_calendar_in() {
    for b in BACKENDS {
        let name = unique(b, "zone");
        let (s, clock, ids) = open(b, &name);
        let batch: Vec<_> = (0..48).map(|h| (0, h * 3_600 - 86_400, h as i32)).collect();
        block_on(s.emit(&readings(&ids, &batch))).unwrap();
        clock.advance(Duration::from_secs(86_400));
        let r = Reader::open(reader_on(b, &name, &clock)).unwrap();
        r.refresh().unwrap();
        let day = CalendarPeriod::Day(LocalDate::new(2026, 1, 5));
        let zone = ZoneName::new("Asia/Kolkata");
        let typed = r.calendar_in(ids[0], day, &zone, Aggregate::Avg);
        let site = r.calendar(ids[0], day, Aggregate::Avg);
        assert_ne!(
            format!("{typed:?}"),
            format!("{site:?}"),
            "{b:?}: the zone has no effect here"
        );
        let q = |zone| Query::Calendar {
            series: ids[0],
            period: day,
            zone,
            aggregate: Aggregate::Avg,
        };
        let asked = [
            r.read(&q(Some(zone.clone()))),
            r.snapshot().unwrap().read(&q(Some(zone.clone()))),
        ];
        for a in asked {
            match a {
                Ok(ReadAnswer::Calendar(w)) => {
                    assert_eq!(
                        format!("{:?}", Ok::<_, QueryError>(w)),
                        format!("{typed:?}"),
                        "{b:?}"
                    )
                }
                other => assert_eq!(format!("{other:?}"), format!("{typed:?}"), "{b:?}"),
            }
        }
        match r.read(&q(None)) {
            Ok(ReadAnswer::Calendar(w)) => {
                assert_eq!(
                    format!("{:?}", Ok::<_, QueryError>(w)),
                    format!("{site:?}"),
                    "{b:?}"
                )
            }
            other => panic!("{b:?}: {other:?}"),
        }
        drop((r, s));
        common::forget_env(&name);
    }
}
