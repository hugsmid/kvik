//! The tree at either end of time, where a span does not lie whole in [`Nanos`] (Q-13442).

use super::*;
use crate::types::{Kind, SECOND};

fn params() -> Params {
    Params {
        expected_interval: Some(5 * SECOND),
        ..Params::new(Kind::Gauge, 600 * SECOND)
    }
}

/// Readings within two days of either end of time, and edges of spans among them.
fn at_the_ends() -> [Vec<Nanos>; 2] {
    let first = ceil_to(Nanos::MIN, MINUTE).unwrap();
    let last = floor_to(Nanos::MAX, MINUTE);
    let quarter = ceil_to(Nanos::MIN, QUARTER).unwrap();
    let day = ceil_to(Nanos::MIN, DAY).unwrap();
    let low = [
        Nanos::MIN,
        Nanos::MIN + 1,
        first - 1,
        first,
        first + MINUTE - 1,
        first + MINUTE,
        quarter - 1,
        quarter,
        quarter + 7 * SECOND,
        day,
        day + DAY - 1,
    ];
    let high = [
        Nanos::MAX - 2 * DAY + 1,
        floor_to(Nanos::MAX, DAY) - 1,
        floor_to(Nanos::MAX, DAY),
        floor_to(Nanos::MAX, QUARTER) - 1,
        floor_to(Nanos::MAX, QUARTER),
        last - 1,
        last,
        last + 1,
        Nanos::MAX - 1,
        Nanos::MAX,
    ];
    [low.to_vec(), high.to_vec()]
}

fn numbered(ts: &[Nanos]) -> Vec<(Nanos, Value)> {
    let mut out: Vec<_> = ts.iter().map(|t| (*t, *t)).collect();
    out.sort_unstable();
    out.dedup();
    let value = |i: usize| Value::Num((i * 7 % 11) as f64);
    let number = |(i, (t, _)): (usize, (Nanos, Nanos))| (t, value(i));
    out.into_iter().enumerate().map(number).collect()
}

#[test]
fn windows_at_either_end_of_time_equal_the_direct_computation() {
    let interval = |length| Params {
        timing: Timing::Forecast,
        ..Params::interval(length, 0)
    };
    let ahead = |kind| Params {
        expected_interval: Some(5 * SECOND),
        timing: Timing::Scheduled,
        ..Params::new(kind, 600 * SECOND)
    };
    let all = [
        ahead(Kind::Gauge),
        ahead(Kind::Counter),
        Params {
            expected_interval: Some(60 * SECOND),
            ..ahead(Kind::Gauge)
        },
        interval(5 * SECOND),
        interval(MINUTE),
        interval(HOUR),
    ];
    for ts in at_the_ends() {
        for p in all {
            let ts: Vec<Nanos> = match p.interval {
                Some(iv) => ts.iter().filter_map(|t| ceil_to(*t, iv.length)).collect(),
                None => ts.clone(),
            };
            let rs = numbered(&ts);
            let built = SeriesTree::build(p, &rs);
            let mut grown = SeriesTree::new(p);
            for (i, (t, _)) in rs.iter().enumerate().rev() {
                let m = floor_to(*t, MINUTE);
                let of = rs[i..].iter().filter(|(t, _)| floor_to(*t, MINUTE) == m);
                grown.update_minute(m, &of.cloned().collect::<Vec<_>>());
            }
            assert!(grown.same_summaries(&built));
            assert_eq!(grown.readings(), rs);
            let edges = ts
                .iter()
                .flat_map(|t| [Some(*t), t.checked_add(1)])
                .flatten();
            let mut edges: Vec<Nanos> = edges.chain([Nanos::MIN, 0, Nanos::MAX]).collect();
            edges.sort_unstable();
            for (i, start) in edges.iter().enumerate() {
                for end in &edges[i..] {
                    assert_eq!(
                        built.window(*start, *end, 0),
                        crate::oracle::window(&p, &rs, *start, *end, 0),
                        "{:?} {start} {end}",
                        p.kind
                    );
                }
            }
        }
    }
}

#[test]
fn a_window_over_two_readings_centuries_apart_skips_the_empty_time() {
    for p in [params(), Params::interval(MINUTE, 0)] {
        let rs = numbered(&[
            ceil_to(Nanos::MIN, MINUTE).unwrap(),
            0,
            floor_to(Nanos::MAX, DAY),
        ]);
        let tree = SeriesTree::build(p, &rs);
        let got = tree.window(Nanos::MIN, Nanos::MAX, Nanos::MAX);
        assert_eq!(
            got,
            crate::oracle::window(&p, &rs, Nanos::MIN, Nanos::MAX, Nanos::MAX)
        );
        assert_eq!(got.count, 3);
    }
}
