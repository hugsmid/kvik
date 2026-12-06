//! T7 on generated histories.

use super::*;

/// The generated-histories property's parts: each runs a share of the cases on its own stream, so that the deep run
/// gives each part a shard of its own (`.github/deep-shards.sh`).
pub(super) const PARTS: u32 = 4;

/// T7 on generated histories: readings at any spacing and quality, late readings and revisions, one or two
/// checkpoints, a stretch above K, series with or without the minute level, optionally a covered list with holes at
/// either level, and a chart at a random whole-minute step over random edges; part `part` of [`PARTS`].
fn charts_equal_the_fact_path_on_generated_histories(part: u32) {
    use proptest::test_runner::{RngSeed, TestRunner};
    let config = ProptestConfig::default();
    let rng_seed = match config.rng_seed {
        RngSeed::Fixed(s) => RngSeed::Fixed(s.wrapping_add(u64::from(part))),
        random => random,
    };
    // Q-2131: 24 cases unless `PROPTEST_CASES` says otherwise, at most 1,024 a run (Q-2113) over all parts; Q-2132.
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(24u32)
        .min(1024);
    let mut runner = TestRunner::new(ProptestConfig {
        cases: (cases / PARTS).max(1),
        max_shrink_iters: 64,
        rng_seed,
        ..config
    });
    let histories = (
        prop::collection::vec((any::<u16>(), any::<u8>()), 1..300),
        prop::collection::vec((0i64..40 * 3_600, any::<u8>()), 0..30),
        (any::<bool>(), any::<bool>()),
        prop::option::of((1i64..40, 1i64..10)),
        prop::option::of((0i64..40 * 60, 1i64..600)),
        (0i64..50 * 3_600, 1i64..30 * 3_600, 1u64..40),
    );
    runner
        .run(
            &histories,
            |(gaps, late, (twice, minutes), holes, minute_holes, (ago, len, step))| {
                let every = if minutes { WITH_MINUTES } else { QUARTERS_ONLY };
                let mut rig = Rig::new_in("generated", true, every);
                let late: Vec<(i64, u8)> =
                    late.into_iter().map(|(s, c)| (HOUR + s * S, c)).collect();
                history(&mut rig, &spaced(&gaps), &late, twice);
                let now = rig.now();
                if holes.is_some() || minute_holes.is_some() {
                    let mut covered = rig.newest_root().covered;
                    if let Some((from, len)) = holes {
                        let at = |t: i64| t - t.rem_euclid(15 * MIN);
                        covered.retain(|c| c.level != 2);
                        covered.push(Covered {
                            level: 2,
                            from: at(now - from * HOUR),
                            to: at(now - from * HOUR) + len * HOUR,
                        });
                    }
                    if let Some((from, len)) = minute_holes {
                        let at = |t: i64| t - t.rem_euclid(MIN);
                        covered.retain(|c| c.level != 1);
                        covered.push(Covered {
                            level: 1,
                            from: at(now - from * MIN),
                            to: at(now - from * MIN) + len * MIN,
                        });
                    }
                    rig.narrow(covered);
                }
                let mut rs = ranges(now);
                rs.push((now - ago * S, now - ago * S + len * S));
                assert_t7(&rig, &rs);
                let edges = [(now - ago * S, now - ago * S + len * S)];
                let at = [Resolution::Step(Duration::from_secs(step * 60))];
                assert_t7_at(&rig.reader(), &rig, &edges, &at);
                Ok(())
            },
        )
        .unwrap();
}

#[test]
fn charts_through_the_tree_equal_the_fact_path_on_generated_histories_part_1() {
    charts_equal_the_fact_path_on_generated_histories(1);
}

#[test]
fn charts_through_the_tree_equal_the_fact_path_on_generated_histories_part_2() {
    charts_equal_the_fact_path_on_generated_histories(2);
}

#[test]
fn charts_through_the_tree_equal_the_fact_path_on_generated_histories_part_3() {
    charts_equal_the_fact_path_on_generated_histories(3);
}

#[test]
fn charts_through_the_tree_equal_the_fact_path_on_generated_histories_part_4() {
    charts_equal_the_fact_path_on_generated_histories(4);
}
