//! Query budgets and light units on every call kind (the query design's §3.4).

#![forbid(unsafe_code)]

mod common;

use std::time::{Duration, Instant};

use common::durable::{World, gauge, num};
use common::{at, block_on};
use kvik::{Aggregate, Reader, ReaderConfig, SavedPoint, SeriesId, Store, View, Window};

const SLOW: Duration = Duration::from_millis(1_900);
const FAST: Duration = Duration::from_millis(500);

fn store(name: &str) -> (World, Store, SeriesId) {
    let w = World::new(name);
    let s = block_on(Store::open(w.config().query_slots(1))).unwrap();
    let g = block_on(s.define_series(gauge("a/b/c"))).unwrap();
    let readings: Vec<_> = (0..100).map(|i| num(g, i, i as f64)).collect();
    block_on(s.emit(&readings)).unwrap();
    (w, s, g)
}

fn light(w: &World) -> Reader {
    Reader::open(ReaderConfig::new(&w.dir).env(w.env()).light_units(1)).unwrap()
}

fn rows(w: &World) -> Reader {
    Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .query_budgets(1 << 40, 50),
    )
    .unwrap()
}

/// Three calls at one unit a second: the second and third wait about a second each.
fn three_take(mut call: impl FnMut()) -> Duration {
    let t = Instant::now();
    for _ in 0..3 {
        call();
    }
    t.elapsed()
}

#[test]
fn live_past_the_light_rate_waits() {
    let (w, _s, g) = store("light-live");
    let r = light(&w);
    assert!(three_take(|| drop(r.live(g).unwrap())) >= SLOW);
}

#[test]
fn at_past_the_light_rate_waits() {
    let (w, _s, g) = store("light-at");
    let r = light(&w);
    assert!(three_take(|| drop(r.at(g, at(50), View::History).unwrap())) >= SLOW);
}

#[test]
fn series_past_the_light_rate_waits() {
    let (w, _s, g) = store("light-series");
    let r = light(&w);
    assert!(three_take(|| drop(r.series(g).unwrap())) >= SLOW);
}

#[test]
fn interval_past_the_light_rate_waits() {
    let (w, _s, g) = store("light-interval");
    let r = light(&w);
    assert!(
        three_take(|| {
            let _ = r.interval(g, at(50));
        }) >= SLOW
    );
}

#[test]
fn check_past_the_light_rate_waits() {
    let (w, _s, _) = store("light-check");
    let r = light(&w);
    let p = SavedPoint {
        position: r.refresh().unwrap().durable,
        stamp: kvik::ResetStamp::default(),
    };
    assert!(
        three_take(|| {
            r.check(p).unwrap();
        }) >= SLOW
    );
}

#[test]
fn a_one_shot_window_waits_on_an_empty_row_budget_and_reports_the_wait() {
    let (w, _s, g) = store("budget-window");
    let r = rows(&w);
    let t = Instant::now();
    r.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg)
        .unwrap();
    assert!(t.elapsed() >= Duration::from_millis(900));
    let waited = r.last_query_stats().unwrap().waited;
    assert!(waited >= Duration::from_millis(900), "{waited:?}");
}

#[test]
fn a_one_shot_call_through_a_statements_snapshot_is_charged() {
    let (w, _s, g) = store("budget-stmt-window");
    let r = rows(&w);
    let st = r.statement().unwrap();
    let t = Instant::now();
    st.snapshot()
        .window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg)
        .unwrap();
    assert!(t.elapsed() >= Duration::from_millis(900));
}

#[test]
fn a_stream_from_a_statements_snapshot_is_charged() {
    let (w, _s, g) = store("budget-stmt-stream");
    let r = rows(&w);
    let st = r.statement().unwrap();
    let t = Instant::now();
    let n = st
        .snapshot()
        .facts_of(&[g], at(0)..at(100), View::History)
        .unwrap()
        .count();
    assert_eq!(n, 100);
    assert!(t.elapsed() >= Duration::from_millis(900));
}

#[test]
fn light_calls_with_no_light_rate_do_not_wait() {
    let (w, _s, g) = store("light-none");
    let r = rows(&w);
    assert!(three_take(|| drop(r.live(g).unwrap())) < FAST);
}

#[test]
fn opening_a_snapshot_past_the_light_rate_waits() {
    let (w, _s, _) = store("light-snapshot");
    let r = light(&w);
    assert!(three_take(|| drop(r.snapshot().unwrap())) >= SLOW);
}
