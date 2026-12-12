//! Window results through the tree (design 7.1b A1.5) against the fact path at the same cut.

use super::*;
use crate::durable::windows::nodes::{TREE_MIN, spans_now};
use crate::read::{Aggregate, Window};

fn aggregates() -> Vec<Aggregate> {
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

proptest! {
    #![proptest_config(ProptestConfig { cases: 8, max_shrink_iters: 32, ..ProptestConfig::default() })]

    /// A1.5: `spans` over a random tiling of a range merges to the node of the range: whole for an interval series;
    /// for a point series its readings, as a stretch held across a tile's end is cut there.
    #[test]
    fn spans_over_a_random_tiling_of_a_range_merge_to_the_node_of_the_range(
        cuts in prop::collection::vec(1i64..30 * 3_600 * 1_000, 1..12),
        (ago, len) in (2i64..40, 3i64..30),
    ) {
        let mut rig = Rig::new_in("windows-tiling", false, WITH_MINUTES);
        let first: Vec<(i64, u8)> = (0..1_200i64).map(|k| (k * 97 * S, (k % 251) as u8)).collect();
        history(&mut rig, &first, &[], true);
        rig.checkpoint();
        let now = rig.now();
        let (a, b) = (now - ago * HOUR + 7 * S, now - ago * HOUR + len * HOUR - 3 * MIN);
        let mut at: Vec<i64> = cuts.iter().map(|c| a + c * 1_000_000 % (b - a)).collect();
        at.extend([a, b]);
        at.sort_unstable();
        at.dedup();
        let tiles: Vec<(i64, i64)> = at.windows(2).map(|w| (w[0], w[1])).collect();
        let params = rig.node_params();
        for (id, shape) in &rig.ids {
            let np = &params[&u64::from(id.0)];
            let parts = spans_now(&rig.reader(), &[id.0], &tiles).remove(0).unwrap();
            let merged = parts
                .into_iter()
                .map(|x| x.node)
                .reduce(|x, y| kvik_tree::merge(np, &x, &y))
                .unwrap();
            let whole = spans_now(&rig.reader(), &[id.0], &[(a, b)]).remove(0).unwrap();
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
    }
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
