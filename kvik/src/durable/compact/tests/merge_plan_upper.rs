//! C4d1: the week and sparse rungs of the ladder (compaction design 3.3) and the input rule of Q-3615.

use kvik_chunk::file::Level;
use proptest::prelude::*;

use super::super::merge_plan::{Live, SPARSE_CAP, Upper, next_due, next_merge};
use super::merge_plan::{file, ids};

const HOUR: i64 = 3_600_000_000_000;
const DAY: i64 = 24 * HOUR;
const WEEK: i64 = 7 * DAY;
/// A week start aligned to 13 and to 52 weeks.
const W: i64 = 2_600 * WEEK;
const ON: Upper = Upper {
    on: true,
    release: false,
};

fn at(id: u64, level: Level, period: (i64, i64)) -> Live {
    let mut f = file(id, level, period.0, period.0);
    f.period = period;
    f
}

fn sparse_weeks(first: u64, start: i64, n: i64) -> Vec<Live> {
    (0..n)
        .map(|i| at(first + i as u64, Level::Sparse, (start + i * WEEK, WEEK)))
        .collect()
}

/// A name, the live files, now, and the merge wanted.
type Case = (
    &'static str,
    Vec<Live>,
    i64,
    Option<(Level, (i64, i64), Vec<u64>)>,
);

#[test]
fn week_and_sparse_triggers_are_as_the_table_says() {
    let ended = W + 3 * WEEK;
    let days = vec![
        at(1, Level::Day, (W, DAY)),
        at(2, Level::Day, (W + DAY, DAY)),
    ];
    let thirteen = 13 * WEEK;
    let cases: Vec<Case> = vec![
        (
            "week waits until two weeks after its end",
            days.clone(),
            ended - 1,
            None,
        ),
        (
            "week takes every file inside it",
            days.clone(),
            ended,
            Some((Level::Week, (W, WEEK), vec![1, 2])),
        ),
        (
            "week takes L0, hour and week-partition files",
            vec![
                at(1, Level::Day, (W, DAY)),
                at(2, Level::Hour, (W + 2 * DAY, DAY)),
                at(3, Level::L0, (W, WEEK)),
            ],
            ended,
            Some((Level::Week, (W, WEEK), vec![1, 2, 3])),
        ),
        (
            "one file is not merged",
            vec![at(1, Level::Day, (W, DAY))],
            ended,
            None,
        ),
        (
            "a week with a week file is late data, not a week merge",
            vec![at(1, Level::Week, (W, WEEK)), at(2, Level::L0, (W, WEEK))],
            ended,
            None,
        ),
        (
            "files of the next week are not taken",
            vec![
                at(1, Level::Day, (W, DAY)),
                at(2, Level::Day, (W + 6 * DAY, DAY)),
                at(3, Level::Day, (W + WEEK, DAY)),
            ],
            ended,
            Some((Level::Week, (W, WEEK), vec![1, 2])),
        ),
        (
            "13 sparse weeks make a 13-week file",
            sparse_weeks(1, W, 13),
            W + thirteen + 2 * WEEK,
            Some((Level::Sparse, (W, thirteen), (1..=13).collect())),
        ),
        (
            "12 sparse weeks merge after the wait (Q-7740)",
            sparse_weeks(1, W, 12),
            W + thirteen + 2 * WEEK,
            Some((Level::Sparse, (W, thirteen), (1..=12).collect())),
        ),
        (
            "one sparse week alone waits",
            sparse_weeks(1, W, 1),
            W + thirteen + 2 * WEEK,
            None,
        ),
        (
            "13 sparse weeks wait two weeks",
            sparse_weeks(1, W, 13),
            W + thirteen + 2 * WEEK - 1,
            None,
        ),
        (
            "sparse weeks across a 13-week boundary are two sets: the first block merges its 12",
            sparse_weeks(1, W + WEEK, 13),
            W + 3 * thirteen,
            Some((Level::Sparse, (W, thirteen), (1..=12).collect())),
        ),
        (
            "4 of 13 weeks make a 52-week file",
            (0..4)
                .map(|i| at(i + 1, Level::Sparse, (W + i as i64 * thirteen, thirteen)))
                .collect(),
            W + 4 * thirteen + 2 * WEEK,
            Some((Level::Sparse, (W, 4 * thirteen), vec![1, 2, 3, 4])),
        ),
        (
            "3 of 13 weeks merge after the wait (Q-7740)",
            (0..3)
                .map(|i| at(i + 1, Level::Sparse, (W + i as i64 * thirteen, thirteen)))
                .collect(),
            W + 9 * thirteen,
            Some((Level::Sparse, (W, 4 * thirteen), vec![1, 2, 3])),
        ),
        (
            "a 52-week file is the top",
            vec![
                at(1, Level::Sparse, (W, 52 * WEEK)),
                at(2, Level::Sparse, (W + 52 * WEEK, 52 * WEEK)),
            ],
            W + 200 * WEEK,
            None,
        ),
        (
            "the week merge comes before the sparse one",
            [
                vec![
                    at(100, Level::Day, (W + 13 * WEEK, DAY)),
                    at(101, Level::Day, (W + 13 * WEEK + DAY, DAY)),
                ],
                sparse_weeks(1, W, 13),
            ]
            .concat(),
            W + 20 * WEEK,
            Some((Level::Week, (W + 13 * WEEK, WEEK), vec![100, 101])),
        ),
    ];
    for (name, files, now, want) in cases {
        let got = next_merge(&files, now, ON).map(|p| (p.level, p.period, ids(&p)));
        assert_eq!(got, want, "{name}");
        let off = next_merge(&files, now, Upper::default());
        assert!(
            off.is_none_or(|p| p.level < Level::Week),
            "{name}: planned with the upper levels off"
        );
    }
}

#[test]
fn a_sparse_merge_whose_output_would_reach_64_mib_is_not_planned() {
    let mut files = sparse_weeks(1, W, 13);
    let now = W + 20 * WEEK;
    for f in &mut files {
        f.bytes = SPARSE_CAP / 13;
    }
    assert!(next_merge(&files, now, ON).is_some());
    files[0].bytes += SPARSE_CAP - files.iter().map(|f| f.bytes).sum::<u64>();
    assert_eq!(next_merge(&files, now, ON), None, "exactly the cap");
    files[0].bytes += SPARSE_CAP;
    assert_eq!(next_merge(&files, now, ON), None);
    files[0].bytes = u64::MAX;
    assert_eq!(next_merge(&files, now, ON), None);
}

#[test]
fn with_release_on_an_upper_merge_waits_until_every_input_has_left_the_local_log() {
    let mut files = vec![
        at(1, Level::Day, (W, DAY)),
        at(2, Level::Day, (W + DAY, DAY)),
    ];
    files[1].left_log = false;
    let now = W + 3 * WEEK;
    let release = Upper {
        on: true,
        release: true,
    };
    assert_eq!(next_merge(&files, now, release), None);
    assert_eq!(next_due(&files, release), None);
    assert!(
        next_merge(&files, now, ON).is_some(),
        "release off: the rule does not apply"
    );
    files[1].left_log = true;
    assert_eq!(
        next_merge(&files, now, release).map(|p| ids(&p)),
        Some(vec![1, 2])
    );
}

#[test]
fn the_next_due_time_of_a_week_is_two_weeks_after_its_end() {
    let files = vec![
        at(1, Level::Day, (W, DAY)),
        at(2, Level::Day, (W + DAY, DAY)),
    ];
    assert_eq!(next_due(&files, Upper::default()), None);
    assert_eq!(next_due(&files, ON), Some(W + 3 * WEEK));
}

/// Applies plans until none is left: inputs leave and one output of the plan's level and period comes.
fn settle(files: &mut Vec<Live>, now: i64, next: &mut u64, log: &mut Vec<String>) {
    while let Some(p) = next_merge(files, now, ON) {
        let taken = ids(&p);
        files.retain(|f| !taken.contains(&f.description.file_id));
        *next += 1;
        files.push(at(*next, p.level, p.period));
        log.push(format!(
            "day {:>2}: {:?} of days {}+{} from {} files",
            (now - W) / DAY,
            p.level,
            (p.period.0 - W) / DAY,
            p.period.1 / DAY,
            taken.len()
        ));
    }
}

#[test]
fn a_generated_month_of_hour_files_settles_to_the_plans_in_the_snapshot() {
    let (mut files, mut next, mut log) = (Vec::new(), 0u64, Vec::new());
    for day in 0..35 {
        for h in 0..24 {
            next += 1;
            files.push(at(next, Level::Hour, (W + day * DAY, DAY)));
            let _ = h;
        }
        if day % 7 == 3 {
            next += 1;
            files.push(at(next, Level::Sparse, (W + (day / 7) * WEEK, WEEK)));
        }
        settle(&mut files, W + (day + 1) * DAY, &mut next, &mut log);
    }
    settle(&mut files, W + 60 * DAY, &mut next, &mut log);
    insta::assert_snapshot!(log.join("\n"));
}

proptest! {
    #[test]
    fn the_upper_planner_is_deterministic_and_takes_live_files_inside_its_period_once(
        spec in prop::collection::vec((0u8..5, 0i64..40, 0u8..3), 0..60),
        now_d in 0i64..200,
        release in any::<bool>(),
        left in prop::collection::vec(any::<bool>(), 60),
    ) {
        let levels = [Level::L0, Level::Hour, Level::Day, Level::Week, Level::Sparse];
        let files: Vec<Live> = spec.iter().enumerate().map(|(i, (l, d, len))| {
            let level = levels[usize::from(*l)];
            let len = match (level, len) {
                (Level::Sparse, 0) => WEEK,
                (Level::Sparse, 1) => 13 * WEEK,
                (Level::Week | Level::Sparse, _) => WEEK,
                (_, 0) => WEEK,
                _ => DAY,
            };
            let start = (W + d * DAY).div_euclid(len) * len;
            let mut f = at(i as u64 + 1, level, (start, len));
            f.left_log = left[i];
            f
        }).collect();
        let upper = Upper { on: true, release };
        let now = W + now_d * DAY;
        let a = next_merge(&files, now, upper);
        let mut rev = files.clone();
        rev.reverse();
        prop_assert_eq!(&a, &next_merge(&rev, now, upper));
        if let Some(p) = a {
            let mut seen = std::collections::BTreeSet::new();
            for f in &p.files {
                prop_assert!(seen.insert(f.file_id), "a file planned twice");
                let live = files.iter().find(|x| x.description.file_id == f.file_id).unwrap();
                prop_assert!(live.period.0 >= p.period.0 && live.period.0 + live.period.1 <= p.period.0 + p.period.1);
                if release && p.level >= Level::Week {
                    prop_assert!(live.left_log);
                }
            }
        }
    }
}

#[test]
fn a_quarantined_file_holds_the_week_and_sparse_block_around_it() {
    let now = W + 3 * WEEK;
    let mut files = vec![
        at(1, Level::Day, (W, DAY)),
        at(2, Level::Day, (W + DAY, DAY)),
        at(3, Level::Day, (W + 2 * DAY, DAY)),
    ];
    files[2].held = true;
    assert_eq!(
        next_merge(&files, now, ON),
        None,
        "Q-4580: the week waits for the repair"
    );
    let mut sparse = sparse_weeks(1, W, 13);
    sparse[5].held = true;
    assert_eq!(next_merge(&sparse, W + 20 * WEEK, ON), None);
    let mut day = vec![file(1, Level::L0, W, W), file(2, Level::L0, W, W)];
    day[0].held = true;
    assert_eq!(
        next_merge(&day, W + 2 * DAY, Upper::default()),
        None,
        "the day waits too"
    );
}
