//! Calendar results through the tree (design 7.1b A1.5, step 73-1b) against the fact path at the same cut and the
//! model: zones off the quarter-hours, both transition days, months across a site zone change entry.

use super::window_reads::aggregates;
use super::*;
use crate::config::{Backend, StoreConfig};
use crate::durable::tests::block_on;
use crate::env::Env;
use crate::read::{CalendarPeriod, CalendarWindow, Window};
use crate::time::{LocalDate, ZoneName};

const DAY: i64 = 24 * HOUR;
/// After the spring transitions of St John's (8 March) and London (29 March) and the autumn ones of Adelaide and
/// Lord Howe (5 April, the latter a 30-minute shift).
const START: &str = "2026-04-10T12:00:00Z";

fn day(y: i16, m: u8, d: u8) -> CalendarPeriod {
    CalendarPeriod::Day(LocalDate::new(y, m, d))
}

fn month(year: i16, month: u8) -> CalendarPeriod {
    CalendarPeriod::Month { year, month }
}

fn site(w: CalendarWindow) -> Window {
    Window::Calendar {
        window: w,
        zone: None,
    }
}

fn named(w: CalendarWindow, zone: &str) -> Window {
    Window::Calendar {
        window: w,
        zone: Some(ZoneName::new(zone)),
    }
}

/// Site-zone results, the zone being Adelaide and from 15 March Kathmandu (+5:45), and named-zone results on each
/// zone's transition day, around it and over its month.
fn windows() -> Vec<Window> {
    let p = CalendarWindow::Period;
    let mut w: Vec<Window> = [-40, -26, -5, -1, 0]
        .into_iter()
        .map(|k| site(CalendarWindow::Day(k)))
        .collect();
    w.extend([
        site(CalendarWindow::Month(0)),
        site(CalendarWindow::Month(-1)),
        site(CalendarWindow::Month(-2)),
        site(CalendarWindow::SinceMidnight),
        site(CalendarWindow::ThisMonth),
        site(p(day(2026, 3, 14))),
        site(p(day(2026, 3, 15))),
        site(p(day(2026, 4, 5))),
        site(p(month(2026, 3))),
    ]);
    for (zone, d) in [
        ("Asia/Kolkata", day(2026, 3, 29)),
        ("Asia/Kathmandu", day(2026, 3, 1)),
        ("America/St_Johns", day(2026, 3, 8)),
        ("Europe/London", day(2026, 3, 29)),
        ("Australia/Adelaide", day(2026, 4, 5)),
        ("Australia/Lord_Howe", day(2026, 4, 5)),
    ] {
        w.extend([
            named(p(d), zone),
            named(p(month(2026, 3)), zone),
            named(CalendarWindow::Day(-1), zone),
            named(CalendarWindow::Month(0), zone),
        ]);
    }
    w
}

fn with_model(rig: &mut Rig, every: Duration) {
    let model = block_on(crate::Store::open(
        StoreConfig::new(format!("model/{}", rig.dir.display()), "Etc/UTC")
            .create_if_missing(true)
            .backend(Backend::Model)
            .env(Env::test(rig.clock.clone())),
    ))
    .unwrap();
    for &(id, shape) in &rig.ids {
        assert_eq!(
            block_on(model.define_series(spec(shape, every))).unwrap(),
            id
        );
    }
    rig.model = Some(model);
}

fn set_zone(rig: &Rig, zone: &str, from: i64) {
    let z = ZoneName::new(zone);
    rig.w.set_site_zone(&z, Timestamp(from)).unwrap();
    block_on(
        rig.model
            .as_ref()
            .unwrap()
            .set_site_zone(&z, Timestamp(from)),
    )
    .unwrap();
}

/// Asserts every series' calendar results through the tree equal the fact path's and the model's for every aggregate;
/// the stored nodes used.
fn assert_calendar(r: &Arc<DurableReader>, rig: &Rig, windows: &[Window]) -> u64 {
    let model = rig.model.as_ref().unwrap().reader();
    let before = NODES_USED.with(std::cell::Cell::get);
    for w in windows {
        for &(id, _) in &rig.ids {
            for agg in aggregates() {
                r.no_tree.store(true, std::sync::atomic::Ordering::Relaxed);
                let facts = windows::window_of(r, &[id], w, &agg).map(|mut v| v.remove(0));
                r.no_tree.store(false, std::sync::atomic::Ordering::Relaxed);
                let got = windows::window_of(r, &[id], w, &agg).map(|mut v| v.remove(0));
                let got = format!("{got:?}");
                assert_eq!(got, format!("{facts:?}"), "facts {id:?} {w:?} {agg:?}");
                let m = model.window(id, w.clone(), agg.clone());
                assert_eq!(got, format!("{m:?}"), "model {id:?} {w:?} {agg:?}");
            }
        }
    }
    NODES_USED.with(std::cell::Cell::get) - before
}

#[test]
fn calendar_results_through_the_tree_equal_the_fact_path_and_the_model_across_zones_and_transition_days()
 {
    for (name, every) in [
        ("calendar-quarters", QUARTERS_ONLY),
        ("calendar-minutes", WITH_MINUTES),
    ] {
        let mut rig = Rig::new_at(name, false, every, START);
        with_model(&mut rig, every);
        let now = rig.now();
        let first: Vec<(i64, u8)> = (0..2_200i64)
            .map(|k| (k * 43 * MIN + (k % 7) * 11 * S, (k * 37 % 251) as u8))
            .collect();
        let late: Vec<(i64, u8)> = (0..60i64)
            .map(|k| (HOUR + k * 1_931 * S, (k * 13) as u8))
            .collect();
        history(&mut rig, &first, &late, true);
        // After the restarts: a store opens only under the zone it was configured with.
        set_zone(&rig, "Australia/Adelaide", now - 80 * DAY);
        set_zone(
            &rig,
            "Asia/Kathmandu",
            "2026-03-14T18:15:00Z".parse::<Timestamp>().unwrap().0,
        );
        let used = assert_calendar(&rig.reader(), &rig, &windows());
        assert!(used > 1_000, "the tree served whole quarter-hours: {used}");
    }
}
