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
