//! Window results through the tree (design 7.1b A1.5) against the fact path at the same cut.

use super::*;
use crate::durable::windows::nodes::{TREE_MIN, spans_now};
use crate::read::{Aggregate, Window};

pub(super) fn aggregates() -> Vec<Aggregate> {
    vec![
        Aggregate::Avg,
        Aggregate::Sum,
        Aggregate::Integral,
        Aggregate::Min,
        Aggregate::Max,
        Aggregate::Count,
        Aggregate::Increase,
        Aggregate::Rate,
        Aggregate::Last,
        Aggregate::TimeInState(Value::State(1)),
        Aggregate::TimeInState(Value::Bool(true)),
    ]
}

/// Windows from one nanosecond to ten years: edges on and off minutes and quarter-hours, the credit limit inside,
/// forecast spans past `now`, either side of [`TREE_MIN`].
fn windows_at(now: i64) -> Vec<(i64, i64)> {
    let odd = now - 20 * HOUR + 13 * S + 17;
    vec![
        (now - 5 * HOUR, now - 5 * HOUR + 1),
        (
            now - 26 * HOUR + 7 * MIN + 3 * S + 17,
            now - 2 * HOUR - 11 * S,
        ),
        (now - 48 * HOUR, now - 24 * HOUR),
        (now - 30 * HOUR + 7 * MIN, now - 3 * HOUR - 2 * MIN),
        (now - 3 * HOUR - 29 * MIN, now - 20 * MIN + S),
        (now - 10 * HOUR, now + 24 * HOUR),
        (now + HOUR, now + 5 * HOUR),
        (odd, odd + TREE_MIN),
        (odd, odd + TREE_MIN - 1),
        (now - 3_650 * 24 * HOUR, now),
    ]
}

/// Asserts every series' window results through the tree equal the fact path's for every aggregate, one series a call
/// and all in one call; the stored nodes used.
fn assert_windows(r: &Arc<DurableReader>, rig: &Rig, spans: &[(i64, i64)]) -> u64 {
    let before = NODES_USED.with(std::cell::Cell::get);
    let all: Vec<SeriesId> = rig.ids.iter().map(|(id, _)| *id).collect();
    let mut calls: Vec<(Vec<SeriesId>, Aggregate)> = Vec::new();
    for (id, _) in &rig.ids {
        for agg in aggregates() {
            calls.push((vec![*id], agg));
        }
    }
    calls.push((all, Aggregate::Count));
    for &(a, b) in spans {
        let w = Window::Absolute(TimeRange::new(Timestamp(a), Timestamp(b)));
        for (ids, agg) in &calls {
            r.no_tree.store(true, std::sync::atomic::Ordering::Relaxed);
            let want = windows::window_of(r, ids, &w, agg);
            r.no_tree.store(false, std::sync::atomic::Ordering::Relaxed);
            let got = windows::window_of(r, ids, &w, agg);
            assert_eq!(
                format!("{got:?}"),
                format!("{want:?}"),
                "{:?} {agg:?} {:?}",
                ids,
                (a - rig.now(), b - rig.now())
            );
        }
    }
    NODES_USED.with(std::cell::Cell::get) - before
}

#[test]
fn windows_through_the_tree_equal_the_fact_path_for_every_kind_aggregate_and_edge() {
    for every in [QUARTERS_ONLY, WITH_MINUTES] {
        let mut rig = Rig::new_in("windows", false, every);
        let first: Vec<(i64, u8)> = (0..2_000i64)
            .map(|k| (k * 83 * S + (k % 7) * S, (k * 37 % 251) as u8))
            .collect();
        let late: Vec<(i64, u8)> = (0..60i64)
            .map(|k| (HOUR + k * 1_931 * S, (k * 13) as u8))
            .collect();
        history(&mut rig, &first, &late, false);
        let used = assert_windows(&rig.reader(), &rig, &windows_at(rig.now()));
        assert!(used > 1_000, "the tree served whole quarter-hours: {used}");
    }
}

#[test]
fn a_window_shorter_than_tree_min_reads_facts_and_one_of_tree_min_reads_nodes() {
    let mut rig = Rig::new_in("windows-min", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..1_000i64).map(|k| (k * 89 * S, k as u8)).collect();
    history(&mut rig, &first, &[], true);
    rig.checkpoint();
    let at = rig.now() - 20 * HOUR + 13 * S;
    let r = rig.reader();
    assert_eq!(assert_windows(&r, &rig, &[(at, at + TREE_MIN - 1)]), 0);
    assert!(assert_windows(&r, &rig, &[(at, at + TREE_MIN)]) > 0);
}

#[test]
fn a_damaged_part_sends_a_window_to_facts_and_it_still_equals_the_fact_path() {
    for every in [QUARTERS_ONLY, WITH_MINUTES] {
        let mut rig = Rig::new_in("windows-damaged", true, every);
        let first: Vec<(i64, u8)> = (0..1_500i64)
            .map(|k| (k * 97 * S, (k % 251) as u8))
            .collect();
        history(&mut rig, &first, &[], true);
        for k in 0..rig.newest_root().parts.len() {
            rig.damage(k);
        }
        assert_windows(&rig.reader(), &rig, &windows_at(rig.now()));
        assert!(rig.reader().tree_counts().damaged > 0);
    }
}

#[test]
fn a_window_whose_edge_quarter_hour_is_in_a_second_process_readers_stretch_equals_the_fact_path() {
    for every in [QUARTERS_ONLY, WITH_MINUTES] {
        let mut rig = Rig::new_in("windows-second", false, every);
        let first: Vec<(i64, u8)> = (0..1_500i64)
            .map(|k| (k * 89 * S, (k % 251) as u8))
            .collect();
        history(&mut rig, &first, &[], true);
        rig.checkpoint();
        let mut env = crate::env::Env::test(rig.clock.clone());
        env.fs = Arc::new(rig.fs.clone());
        env.background_timers = false;
        let hour = Duration::from_secs(3_600);
        let other = Arc::new(DurableReader::open(&rig.dir, &env, hour, hour).unwrap());
        let now = rig.now();
        let (a, b) = (now - 30 * HOUR + 7 * MIN + 3 * S, now - 3 * HOUR - 2 * MIN);
        assert!(assert_windows(&other, &rig, &[(a, b)]) > 0);
        // Revisions and new readings in both edge quarter-hours, after the tree's cut.
        let edge: Vec<(i64, u8)> = [now - a - 2 * MIN, now - a + 4 * MIN, now - b - 3 * MIN]
            .iter()
            .map(|&ago| (ago, 201))
            .collect();
        rig.emit(Intent::Normal, &edge);
        let count = |r: &Arc<DurableReader>| {
            let w = Window::Absolute(TimeRange::new(Timestamp(a), Timestamp(b)));
            format!(
                "{:?}",
                windows::window_of(r, &[rig.ids[0].0], &w, &Aggregate::Count)
            )
        };
        let seen = count(&other);
        assert_windows(&other, &rig, &[(a, b)]);
        assert_eq!(
            count(&rig.reader()),
            seen,
            "the other reader sees the edge readings"
        );
    }
}

#[test]
fn a_cover_of_facts_only_is_versioned_by_its_highest_fact_and_a_revision_raises_it() {
    let mut rig = Rig::new_in("windows-version", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..1_000i64).map(|k| (k * 89 * S, k as u8)).collect();
    history(&mut rig, &first, &[], true);
    rig.checkpoint();
    let now = rig.now();
    let q = now - 20 * HOUR - (now - 20 * HOUR).rem_euclid(15 * MIN);
    let facts_only = [(q + MIN, q + 9 * MIN)];
    let id = rig.ids[0].0.0;
    let version = |rig: &Rig| {
        spans_now(&rig.reader(), &[id], &facts_only)[0]
            .as_ref()
            .unwrap()[0]
            .version
    };
    let v0 = version(&rig);
    rig.emit(Intent::Revise, &[(now - q - 4 * MIN, 99)]);
    let v1 = version(&rig);
    assert!(v1 > v0, "{v0:?} {v1:?}");
    rig.emit(Intent::Normal, &[(now - q - 7 * MIN - 5 * S, 98)]);
    let v2 = version(&rig);
    assert!(v2 > v1, "{v1:?} {v2:?}");
}

/// 24 cases unless `PROPTEST_CASES` says otherwise, at most 1,024 (Q-2131).
fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(24u32)
        .clamp(1, 1024)
}

/// A1.5: `spans` over a random tiling of a range merges to the node of the range: whole for an interval series; for a
/// point series its readings, as a stretch held across a tile's end is cut there.
#[test]
fn spans_over_a_random_tiling_of_a_range_merge_to_the_node_of_the_range() {
    let mut rig = Rig::new_in("windows-tiling", false, WITH_MINUTES);
    let first: Vec<(i64, u8)> = (0..1_200i64)
        .map(|k| (k * 97 * S, (k % 251) as u8))
        .collect();
    history(&mut rig, &first, &[], true);
    rig.checkpoint();
    let now = rig.now();
    let params = rig.node_params();
    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: cases(),
        max_shrink_iters: 32,
        ..ProptestConfig::default()
    });
    let draw = (
        prop::collection::vec(1i64..30 * 3_600 * 1_000, 1..12),
        (2i64..40, 3i64..30),
    );
    runner
        .run(&draw, |(cuts, (ago, len))| {
            let (a, b) = (
                now - ago * HOUR + 7 * S,
                now - ago * HOUR + len * HOUR - 3 * MIN,
            );
            let mut at: Vec<i64> = cuts.iter().map(|c| a + c * 1_000_000 % (b - a)).collect();
            at.extend([a, b]);
            at.sort_unstable();
            at.dedup();
            let tiles: Vec<(i64, i64)> = at.windows(2).map(|w| (w[0], w[1])).collect();
            for (id, shape) in &rig.ids {
                let np = &params[&u64::from(id.0)];
                let parts = spans_now(&rig.reader(), &[id.0], &tiles).remove(0).unwrap();
                let merged = parts
                    .into_iter()
                    .map(|x| x.node)
                    .reduce(|x, y| kvik_tree::merge(np, &x, &y))
                    .unwrap();
                let whole = spans_now(&rig.reader(), &[id.0], &[(a, b)])
                    .remove(0)
                    .unwrap();
                let w = &whole[0].node;
                if matches!(shape, Shape::Observed | Shape::Scheduled) {
                    // A tile's end may cut a reading the whole range holds, so only the tiles may be apportioned.
                    let flat = |mut n: kvik_tree::Node| {
                        if let kvik_tree::Body::Interval { apportioned, .. } = &mut n.body {
                            *apportioned = false;
                        }
                        n
                    };
                    prop_assert_eq!(flat(merged), flat(w.clone()), "{:?}", shape);
                } else {
                    let key = |n: &kvik_tree::Node| format!("{:?}", (n.count, &n.first, &n.last));
                    prop_assert_eq!(key(&merged), key(w), "{:?}", shape);
                }
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_window_past_the_credit_limit_takes_the_minutes_of_its_last_evaluated_edge() {
    let mut rig = Rig::new_in("windows-limit", false, WITH_MINUTES);
    let first: Vec<(i64, u8)> = (0..1_500i64)
        .map(|k| (k * 89 * S, (k % 251) as u8))
        .collect();
    history(&mut rig, &first, &[], true);
    rig.checkpoint();
    let now = rig.now();
    assert!(assert_windows(&rig.reader(), &rig, &[(now - 10 * HOUR, now + 24 * HOUR)]) > 0);
}

fn dense_rig(name: &str, hand: bool, every: Duration) -> Rig {
    let mut rig = Rig::new_in(name, hand, every);
    let first: Vec<(i64, u8)> = (0..1_500i64)
        .map(|k| (k * 89 * S, (k % 251) as u8))
        .collect();
    history(&mut rig, &first, &[], true);
    rig.checkpoint();
    rig
}

/// The version of the first series' span over `bounds`.
fn version_of(rig: &Rig, k: usize, bounds: &[(i64, i64)]) -> kvik_tree::set::Version {
    spans_now(&rig.reader(), &[rig.ids[k].0.0], bounds)[0]
        .as_ref()
        .unwrap()[0]
        .version
}

#[test]
fn a_cover_of_whole_stored_quarter_hours_is_versioned_by_their_nodes() {
    let rig = dense_rig("windows-version-stored", false, QUARTERS_ONLY);
    let now = rig.now();
    let q = now - 20 * HOUR - (now - 20 * HOUR).rem_euclid(15 * MIN);
    let v = version_of(&rig, 0, &[(q - 8 * HOUR, q - 4 * HOUR)]);
    assert!(v.as_of > Default::default(), "{v:?}");
}

#[test]
fn a_new_reading_in_the_reach_of_an_interval_facts_piece_raises_its_version() {
    let rig = dense_rig("windows-version-reach", false, QUARTERS_ONLY);
    let k = rig.ids.iter().position(|x| x.1 == Shape::Observed).unwrap();
    let now = rig.now();
    let q = now - 20 * HOUR - (now - 20 * HOUR).rem_euclid(15 * MIN);
    let facts_only = [(q + MIN + 30 * S, q + 9 * MIN + 30 * S)];
    let v0 = version_of(&rig, k, &facts_only);
    rig.emit(Intent::Revise, &[(now - q - MIN, 99)]);
    let v1 = version_of(&rig, k, &facts_only);
    assert!(v1 > v0, "{v0:?} {v1:?}");
}

/// A point series' span inside one quarter-hour on a minute-keeping rig: the ranges of its edges overlap.
#[test]
fn a_point_span_inside_one_quarter_hour_counts_the_readings_it_holds() {
    let mut rig = Rig::new_in("windows-one-quarter", false, WITH_MINUTES);
    let ago = |k: i64| 2 * MIN + k * 20 * S;
    let first: Vec<(i64, u8)> = (0..5_400i64).map(|k| (ago(k), (k % 200) as u8)).collect();
    rig.emit(Intent::Normal, &first);
    rig.checkpoint();
    let now = rig.now();
    let q = now - 6 * HOUR - (now - 6 * HOUR).rem_euclid(15 * MIN);
    for (lo, hi) in [
        (q + 2 * MIN + 3 * S + 17, q + 11 * MIN + 5 * S),
        (q + 9 * MIN + 7 * S, q + 13 * MIN + 11 * S + 3),
    ] {
        let want = first
            .iter()
            .filter(|&&(g, _)| (lo..hi).contains(&(now - g)))
            .count();
        let spans = spans_now(&rig.reader(), &[rig.ids[0].0.0], &[(lo, hi)]);
        let got = &spans[0].as_ref().unwrap()[0].node;
        assert_eq!(got.count as usize, want, "{:?}", (lo - q, hi - q));
    }
}

#[test]
fn windows_over_uncovered_stretches_and_past_the_minute_level_equal_the_fact_path() {
    let rig = dense_rig("windows-uncovered", true, WITH_MINUTES);
    let now = rig.now();
    let quarter = |t: i64| t - t.rem_euclid(15 * MIN);
    let mut covered: Vec<Covered> = rig
        .newest_root()
        .covered
        .into_iter()
        .filter(|c| c.level == 2 && c.to <= quarter(now - 12 * HOUR))
        .collect();
    covered.push(Covered {
        level: 1,
        from: quarter(now - 9 * HOUR),
        to: quarter(now - 6 * HOUR),
    });
    rig.narrow(covered);
    assert_windows(&rig.reader(), &rig, &windows_at(now));
}

#[test]
fn windows_of_a_series_under_rebuild_equal_the_fact_path_and_read_no_node() {
    let rig = dense_rig("windows-rebuild", true, WITH_MINUTES);
    let now = rig.now();
    for (id, _) in &rig.ids {
        crate::durable::read::chunk_rig::moving(&rig.clock, || {
            rig.w.retire(*id, Timestamp(now - 30 * HOUR)).unwrap()
        });
    }
    assert_eq!(assert_windows(&rig.reader(), &rig, &windows_at(now)), 0);
}

#[test]
fn a_window_over_a_stale_minute_entry_equals_the_fact_path() {
    let rig = super::minutes::dense("windows-stale");
    let now = rig.now();
    let m = super::minutes::quarter(now - 6 * HOUR) + 4 * MIN;
    let root = super::minutes::stale_minute_root(&rig, m);
    let r = rig.reader();
    r.pin_tree_root(root);
    assert_windows(&r, &rig, &[(m - 3 * HOUR - 11 * S, m + 2 * HOUR + 5 * S)]);
}

/// 73-1a review S3: `spans` takes adjacent bounds only; a gap would take a point series' prior reading from the span
/// before it. No caller passes a gap (a window passes one span, a chart its adjacent buckets), so the debug check
/// stays rather than a second prior-reading lookup per gap.
#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "w[0].1 == w[1].0")]
fn spans_over_gapped_bounds_are_refused() {
    let mut rig = Rig::new_in("windows-gapped", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..400i64).map(|k| (k * 97 * S, k as u8)).collect();
    history(&mut rig, &first, &[], true);
    rig.checkpoint();
    let at = rig.now() - 10 * HOUR;
    let id = rig.ids[0].0.0;
    spans_now(
        &rig.reader(),
        &[id],
        &[(at, at + HOUR), (at + 2 * HOUR, at + 3 * HOUR)],
    );
}
