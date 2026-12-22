//! Calendar periods at and past the ends of the time range (spec §5.7, §6 Windows; Q-13043).

mod common;

use common::{BACKENDS, at, block_on, store_on};
use kvik::{
    Aggregate, CalendarPeriod, CalendarWindow, Kind, LiveOptions, LocalDate, Query, QueryError,
    Reading, SeriesId, SeriesSpec, Store, Timestamp, Value, ValueType, Window, ZoneName,
};

const DAY: i64 = 86_400_000_000_000;

fn day(year: i16, month: u8, day: u8) -> CalendarPeriod {
    CalendarPeriod::Day(LocalDate::new(year, month, day))
}

fn month(year: i16, month: u8) -> CalendarPeriod {
    CalendarPeriod::Month { year, month }
}

fn zones() -> [Option<ZoneName>; 2] {
    [None, Some(ZoneName::new("Pacific/Kiritimati"))]
}

fn filled(s: &Store) -> SeriesId {
    let gauge = Kind::Gauge {
        value: ValueType::F64,
    };
    let id = block_on(s.define_series(SeriesSpec::new("site/a/power", gauge, "W"))).unwrap();
    block_on(s.emit(&[Reading::new(id, at(1), Value::F64(1.5))])).unwrap();
    id
}

#[track_caller]
fn refused<T: std::fmt::Debug>(r: Result<T, QueryError>, of: &str) {
    assert!(matches!(r, Err(QueryError::Invalid { .. })), "{of}: {r:?}");
}

#[test]
fn a_calendar_period_outside_the_time_range_is_an_invalid_query() {
    let outside = [
        day(1600, 1, 1),
        day(1677, 9, 20),
        day(2262, 4, 12),
        day(2300, 1, 1),
        month(1600, 1),
        month(1677, 9),
        month(2262, 4),
        month(2300, 1),
    ];
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "calendar-outside");
        let id = filled(&s);
        let r = s.reader();
        let mut session = r.session();
        for period in outside {
            for zone in zones() {
                let of = format!("{b:?} {period:?} {zone:?}");
                let window = Window::Calendar {
                    window: CalendarWindow::Period(period),
                    zone: zone.clone(),
                };
                refused(r.window(id, window, Aggregate::Avg), &of);
                let live = Query::Calendar {
                    series: id,
                    period,
                    zone,
                    aggregate: Aggregate::Avg,
                };
                refused(session.open(live, LiveOptions::default()).map(drop), &of);
            }
            refused(r.calendar(id, period, Aggregate::Avg), "the site zone");
        }
        for w in [
            CalendarWindow::Day(i32::MAX),
            CalendarWindow::Day(-200_000),
            CalendarWindow::Month(i32::MIN),
            CalendarWindow::Month(4_000),
        ] {
            refused(
                r.window(id, Window::calendar(w), Aggregate::Avg),
                &format!("{b:?} {w:?}"),
            );
        }
        drop(session);
        block_on(s.shutdown()).unwrap();
    }
}

#[test]
fn the_first_and_last_whole_days_of_the_time_range_are_answered() {
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "calendar-whole");
        let id = filled(&s);
        let r = s.reader();
        for period in [
            day(1677, 9, 22),
            day(2262, 4, 10),
            month(1677, 10),
            month(2262, 3),
        ] {
            let window = Window::Calendar {
                window: CalendarWindow::Period(period),
                zone: Some(ZoneName::new("Etc/UTC")),
            };
            let got = r.window(id, window, Aggregate::Count).unwrap();
            let (from, to): (Timestamp, Timestamp) = (got.from, got.to);
            let days = match period {
                CalendarPeriod::Day(_) => 1,
                _ => 31,
            };
            assert_eq!((to.0 - from.0) / DAY, days, "{b:?} {period:?}");
        }
        block_on(s.shutdown()).unwrap();
    }
}
