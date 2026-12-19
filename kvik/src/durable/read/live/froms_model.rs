//! `Tail` from a start against the model backend (query design A1.6 QE-4): every fact above the start, once, in
//! position order, across catch-up batches of `max_rows` and the hand-over to the shared tail.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

use super::tests::{TICK, World, gauge};
use crate::config::{Backend, StoreConfig};
use crate::durable::tests::block_on;
use crate::env::Env;
use crate::read::{Appended, LiveEvent, LiveOptions, Query, Selection};
use crate::time::Timestamp;
use crate::types::{Position, Reading, SavedPoint, SeriesId, Value};
use crate::{LiveSession, Start, Store};

static NEXT: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug)]
struct Case {
    before: Vec<(u8, u8)>,
    after: Vec<(u8, u8)>,
    /// Facts start above the `k`-th reading; 0 is the origin.
    k: usize,
    by_time: bool,
    max_rows: usize,
}

fn arb_case() -> impl Strategy<Value = Case> {
    (
        prop::collection::vec((0u8..2, any::<u8>()), 1..24),
        prop::collection::vec((0u8..2, any::<u8>()), 0..4),
        any::<prop::sample::Index>(),
        any::<bool>(),
        1usize..5,
    )
        .prop_map(|(before, after, k, by_time, max_rows)| Case {
            k: k.index(before.len() + 1),
            before,
            after,
            by_time,
            max_rows,
        })
}

type Key = (SeriesId, i64, Value);

/// Every fact the session's one `Tail` is sent until three calls a batch interval apart bring nothing, and whether
/// any batch held more than `max_rows` or a `Lagged`.
fn drain(w: &World, s: &mut LiveSession, max_rows: usize, out: &mut Vec<Key>) -> bool {
    let mut bad = false;
    let mut idle = 0;
    while idle < 3 {
        let Some(b) = s.next(Duration::ZERO).unwrap() else {
            idle += 1;
            w.clock.advance(TICK);
            continue;
        };
        idle = 0;
        for (_, e) in b.events {
            match e {
                LiveEvent::Appended(Appended::Facts(f)) => {
                    bad |= f.len() > max_rows;
                    out.extend(f.into_iter().map(|f| (f.series, f.t.0, f.value)));
                }
                LiveEvent::Lagged { .. } => bad = true,
                _ => {}
            }
        }
    }
    bad
}

fn run(c: Case) -> Result<(), TestCaseError> {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut w = World::new(&format!("froms-model-{n}"));
    // As in the live differential: at the default segment size the case's time is zero-filling segments.
    w.log.segment_size = 16 << 20;
    let durable = w.open();
    let model = block_on(Store::open(
        StoreConfig::new(PathBuf::from(format!("froms-model/{n}")), "Etc/UTC")
            .create_if_missing(true)
            .backend(Backend::Model)
            .env(Env::test(w.clock.clone())),
    ))
    .unwrap();
    let stores = [&durable, &model];
    for s in stores {
        for name in ["a/b/s0", "a/b/s1"] {
            block_on(s.define_series(gauge(name))).unwrap();
        }
    }
    let mut at: [Vec<(Position, i64)>; 2] = [Vec::new(), Vec::new()];
    let emit = |series: u8, v: u8, at: &mut [Vec<(Position, i64)>; 2]| {
        w.clock.advance(Duration::from_secs(1));
        let t = w.clock.wall();
        let r = Reading::new(SeriesId(u32::from(series) + 1), t, Value::F64(f64::from(v)));
        for (k, s) in stores.iter().enumerate() {
            let p = block_on(s.emit(std::slice::from_ref(&r)))
                .unwrap()
                .last()
                .unwrap();
            at[k].push((p, t.0));
        }
    };
    for (s, v) in &c.before {
        emit(*s, *v, &mut at);
    }
    let readers = [w.reader(), model.reader()];
    let mut sessions: Vec<LiveSession> = Vec::new();
    for (k, r) in readers.iter().enumerate() {
        let start = match (c.k, c.by_time) {
            (0, true) => Start::Time(Timestamp(0)),
            (0, false) => Start::Position(SavedPoint {
                position: Position::ORIGIN,
                stamp: r.refresh().unwrap().stamp,
            }),
            (i, true) => Start::Time(Timestamp(at[k][i - 1].1)),
            (i, false) => Start::Position(SavedPoint {
                position: at[k][i - 1].0,
                stamp: r.refresh().unwrap().stamp,
            }),
        };
        let mut s = r.session();
        s.open(
            Query::Tail {
                sel: Selection::all(),
                start,
            },
            LiveOptions::default().max_rows(c.max_rows),
        )
        .unwrap();
        sessions.push(s);
    }
    let mut got = [Vec::new(), Vec::new()];
    for (k, s) in sessions.iter_mut().enumerate() {
        let bad = drain(
            &w,
            s,
            if k == 0 { c.max_rows } else { usize::MAX },
            &mut got[k],
        );
        prop_assert!(!bad, "a batch over max_rows or lagged");
    }
    for (s, v) in &c.after {
        emit(*s, *v, &mut at);
    }
    w.clock.advance(TICK);
    for (k, s) in sessions.iter_mut().enumerate() {
        let bad = drain(
            &w,
            s,
            if k == 0 { c.max_rows } else { usize::MAX },
            &mut got[k],
        );
        prop_assert!(!bad, "a batch over max_rows or lagged");
    }
    let want: Vec<Key> = c
        .before
        .iter()
        .chain(&c.after)
        .enumerate()
        .skip(if c.by_time {
            c.k.saturating_sub(1)
        } else {
            c.k
        })
        .map(|(i, (s, v))| {
            (
                SeriesId(u32::from(*s) + 1),
                at[0][i].1,
                Value::F64(f64::from(*v)),
            )
        })
        .collect();
    prop_assert_eq!(&got[1], &want, "model");
    prop_assert_eq!(&got[0], &want, "durable");
    block_on(durable.shutdown()).unwrap();
    block_on(model.shutdown()).unwrap();
    Ok(())
}

#[test]
fn a_tail_from_a_start_delivers_what_the_model_does_in_max_rows_batches() {
    // Each case opens two stores: a quarter of the configured cases.
    let cases = (ProptestConfig::default().cases / 4).max(16);
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner.run(&arb_case(), run).unwrap();
}
