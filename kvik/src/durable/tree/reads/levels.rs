//! QE-8 (query-engine design A1.6): charts at steps that are whole multiples of 2 h or of a day merge the stored 2 h
//! and day nodes, and are byte-equal to the 15-minute path and to the fact path.

use super::*;

const DAY: i64 = 24 * HOUR;

fn reader_of(rig: &Rig) -> Arc<DurableReader> {
    let mut env = crate::env::Env::test(rig.clock.clone());
    env.fs = Arc::new(rig.fs.clone());
    env.background_timers = false;
    let hour = Duration::from_secs(3_600);
    Arc::new(DurableReader::open(&rig.dir, &env, hour, hour).unwrap())
}

/// Every series' charts over each range at each resolution, and the stored nodes they used.
fn charts_and_nodes(
    r: &Arc<DurableReader>,
    rig: &Rig,
    ranges: &[(i64, i64)],
    resolutions: &[Resolution],
) -> (Vec<String>, u64) {
    let ids: Vec<SeriesId> = rig.ids.iter().map(|(id, _)| *id).collect();
    let before = NODES_USED.with(std::cell::Cell::get);
    let mut out = Vec::new();
    for &(a, b) in ranges {
        let range = TimeRange::new(Timestamp(a), Timestamp(b));
        for &res in resolutions {
            out.push(format!("{:?}", buckets_of(r, &ids, range, res)));
        }
    }
    (out, NODES_USED.with(std::cell::Cell::get) - before)
}

/// A merged history whose days and two hours are rolled up; the start of a rolled-up day well before the stretch.
fn rolled_up() -> (Rig, i64) {
    let mut rig = Rig::new_in("levels", true, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..3_000i64)
        .map(|k| (k * 71 * S, (k % 251) as u8))
        .collect();
    history(&mut rig, &first, &[], true);
    rig.checkpoint();
    let params = rig.node_params();
    let now = rig.now();
    rig.w.shutdown().unwrap();
    assert!(rig.merge_all(&params, now + 30 * DAY) > 0);
    let root = rig.newest_root();
    for level in [3, 4] {
        assert!(
            root.covered.iter().any(|c| c.level == level),
            "level {level} covered"
        );
    }
    let day = (now - 30 * HOUR) - (now - 30 * HOUR).rem_euclid(DAY);
    (rig, day)
}

fn steps(hours: &[u64]) -> Vec<Resolution> {
    hours
        .iter()
        .map(|h| Resolution::Step(Duration::from_secs(h * 3_600)))
        .collect()
}

#[test]
fn charts_at_two_hour_and_day_multiples_use_the_roll_ups_and_equal_the_fifteen_minute_path() {
    let (rig, day) = rolled_up();
    let ranges = [
        (day - DAY, day + DAY),
        (day - DAY + 7 * MIN, day + DAY - 3 * S),
        (day + 2 * HOUR, day + 6 * HOUR),
    ];
    let mut res = steps(&[2, 4, 6, 24, 48]);
    let wide = (2 * DAY / (2 * HOUR)) as usize;
    res.push(Resolution::Auto { max_points: wide });
    res.push(Resolution::Auto {
        max_points: wide - 1,
    });
    let r = reader_of(&rig);
    assert!(assert_t7_at(&r, &rig, &ranges, &res) > 0);
    let (rolled, rolled_nodes) = charts_and_nodes(&r, &rig, &ranges, &res);
    let covered: Vec<Covered> = rig
        .newest_root()
        .covered
        .into_iter()
        .filter(|c| c.level <= 2)
        .collect();
    rig.narrow(covered);
    let (quarters, quarter_nodes) = charts_and_nodes(&reader_of(&rig), &rig, &ranges, &res);
    assert_eq!(rolled, quarters);
    assert!(
        rolled_nodes * 4 <= quarter_nodes,
        "roll-ups used: {rolled_nodes} nodes against {quarter_nodes} at 15 minutes"
    );
}

#[test]
fn a_day_step_takes_one_stored_node_per_clean_whole_day() {
    let (rig, day) = rolled_up();
    let r = reader_of(&rig);
    let range = [(day - DAY, day + DAY)];
    let (_, nodes) = charts_and_nodes(&r, &rig, &range, &steps(&[24]));
    assert_eq!(nodes, 2 * rig.ids.len() as u64);
    let (_, nodes) = charts_and_nodes(&r, &rig, &range, &steps(&[2]));
    assert_eq!(nodes, 24 * rig.ids.len() as u64);
}

#[test]
fn steps_off_the_two_hour_multiples_never_take_a_node_across_a_bucket_edge() {
    let (rig, day) = rolled_up();
    let ranges = [
        (day - DAY, day + DAY),
        (day + HOUR + 15 * MIN, day + 23 * HOUR),
    ];
    let res = steps(&[1, 3, 5, 7, 25]);
    assert!(assert_t7_at(&reader_of(&rig), &rig, &ranges, &res) > 0);
    let r = reader_of(&rig);
    let (rolled, _) = charts_and_nodes(&r, &rig, &ranges, &res);
    let covered: Vec<Covered> = rig
        .newest_root()
        .covered
        .into_iter()
        .filter(|c| c.level <= 2)
        .collect();
    rig.narrow(covered);
    assert_eq!(
        rolled,
        charts_and_nodes(&reader_of(&rig), &rig, &ranges, &res).0
    );
}

#[test]
fn a_dirty_quarter_hour_inside_a_rolled_up_day_is_read_from_facts_not_the_day_node() {
    let (mut rig, day) = rolled_up();
    rig.w = open_hand(&rig.fs, &rig.clock, &rig.dir);
    let r = reader_of(&rig);
    let now = rig.now();
    rig.emit(Intent::Normal, &[(now - (day + 5 * HOUR + 7 * S), 9)]);
    let range = [(day - DAY, day + DAY)];
    let res = steps(&[2, 24]);
    assert!(assert_t7_at(&r, &rig, &range, &res) > 0);
    let (_, nodes) = charts_and_nodes(&r, &rig, &range, &steps(&[24]));
    assert!(
        nodes > 2 * rig.ids.len() as u64,
        "the dirty day is split: {nodes}"
    );
}

/// The generated roll-up property's parts, each a deep shard of its own (`.github/deep-shards.sh`).
pub(super) const PARTS: u32 = 2;

/// Up to every level kept: all four, the 2 h roll-up without the day, the 15-minute path.
fn up_to(rig: &Rig, level: u8) {
    let covered: Vec<Covered> = rig
        .newest_root()
        .covered
        .into_iter()
        .filter(|c| c.level <= level)
        .collect();
    rig.narrow(covered);
}

/// The steps a case charts at: whole multiples of 2 h and of a day, a whole-minute step off them, and `Auto` one
/// below, at and one above the 2 h and day `max_points` boundaries of `len`.
fn roll_up_steps(len: i64, two_hours: u64, days: u64, minutes: u64) -> Vec<Resolution> {
    let mut res = steps(&[2 * two_hours, 24 * days]);
    res.push(Resolution::Step(Duration::from_secs(minutes * 60)));
    for width in [2 * HOUR, DAY] {
        let fit = (len / width) as usize;
        for points in [fit.saturating_sub(1), fit, fit + 1, fit + 2] {
            res.push(Resolution::Auto {
                max_points: points.max(1),
            });
        }
    }
    res
}

/// QE-8 on generated histories: once the days and 2 h are rolled up, charts at roll-up steps, off them and at the
/// `max_points` boundaries equal the fact path and are byte-equal with the day level dropped, then the 2 h level;
/// series with or without the minute level, optionally with dirty readings inside rolled-up days; part `part` of
/// [`PARTS`].
fn charts_at_roll_up_steps_equal_every_level_and_the_fact_path(part: u32) {
    use proptest::test_runner::{RngSeed, TestRunner};
    let config = ProptestConfig::default();
    let rng_seed = match config.rng_seed {
        RngSeed::Fixed(s) => RngSeed::Fixed(s.wrapping_add(u64::from(part) + 0x51e8)),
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
    let cases = (
        prop::collection::vec((any::<u16>(), any::<u8>()), 500..900),
        any::<bool>(),
        prop::option::of(prop::collection::vec(
            (0i64..2 * DAY / S, any::<u8>()),
            1..4,
        )),
        (0i64..3 * DAY / S, 0u8..3, 1i64..3 * DAY / S),
        (1u64..13, 1u64..3, 1u64..2_000),
    );
    runner
        .run(
            &cases,
            |(gaps, minutes, dirty, (from, align, len), (two_hours, days, step))| {
                let every = if minutes { WITH_MINUTES } else { QUARTERS_ONLY };
                let mut rig = Rig::new_in("levels-generated", true, every);
                let mut ago = 0;
                let first: Vec<(i64, u8)> = gaps
                    .iter()
                    .map(|&(g, c)| {
                        ago += i64::from(g % 900 + 1) * S;
                        (ago, c)
                    })
                    .collect();
                history(&mut rig, &first, &[], false);
                rig.checkpoint();
                let params = rig.node_params();
                let now = rig.now();
                rig.w.shutdown().unwrap();
                assert!(rig.merge_all(&params, now + 30 * DAY) > 0);
                let root = rig.newest_root();
                assert!(
                    [3, 4]
                        .iter()
                        .all(|&l| root.covered.iter().any(|c| c.level == l))
                );
                let day = (now - 30 * HOUR) - (now - 30 * HOUR).rem_euclid(DAY);
                let clean = dirty.is_none();
                if let Some(dirty) = dirty {
                    rig.w = open_hand(&rig.fs, &rig.clock, &rig.dir);
                    let at: Vec<(i64, u8)> = dirty
                        .into_iter()
                        .map(|(t, c)| (now - (day - DAY + t * S), c))
                        .collect();
                    rig.emit(Intent::Normal, &at);
                }
                let mut a = day - 2 * DAY + from * S;
                a -= match align {
                    0 => 0,
                    1 => a.rem_euclid(MIN),
                    _ => a.rem_euclid(2 * HOUR),
                };
                let ranges = [(a, a + len * S)];
                let res = roll_up_steps(len * S, two_hours, days, step);
                let mut charts = Vec::new();
                let mut whole_days = Vec::new();
                for level in [4, 3, 2] {
                    if level < 4 {
                        up_to(&rig, level);
                    }
                    let r = reader_of(&rig);
                    assert_t7_at(&r, &rig, &ranges, &res);
                    charts.push(charts_and_nodes(&r, &rig, &ranges, &res).0);
                    whole_days.push(
                        charts_and_nodes(&r, &rig, &[(day - DAY, day + DAY)], &steps(&[24])).1,
                    );
                }
                if clean {
                    assert!(
                        whole_days[0] < whole_days[1] && whole_days[1] < whole_days[2],
                        "nodes used over two whole days per level: {whole_days:?}"
                    );
                }
                assert_eq!(charts[0], charts[1], "day level against 2 h");
                assert_eq!(charts[1], charts[2], "2 h level against 15 minutes");
                Ok(())
            },
        )
        .unwrap();
}

#[test]
fn charts_at_roll_up_steps_equal_every_level_and_the_fact_path_on_generated_histories_part_1() {
    charts_at_roll_up_steps_equal_every_level_and_the_fact_path(1);
}

#[test]
fn charts_at_roll_up_steps_equal_every_level_and_the_fact_path_on_generated_histories_part_2() {
    charts_at_roll_up_steps_equal_every_level_and_the_fact_path(2);
}
