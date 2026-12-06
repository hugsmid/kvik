use kvik_chunk::file::Level;
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use proptest::prelude::*;

use super::super::merge_plan::{HOUR_FILES, Live, MergePlan, next_due, next_merge};

const HOUR: i64 = 3_600_000_000_000;
const DAY: i64 = 24 * HOUR;
const D: i64 = 20_000 * DAY;

fn file(id: u64, level: Level, day: i64, at: i64) -> Live {
    Live {
        description: FileDescription {
            kind: kind::COMPACTED,
            class: FileClass::Current,
            generation: 1,
            file_id: id,
            range: None,
            hash: [0; 32],
            inputs: vec![FileRef {
                kind: kind::LOG_SEGMENT,
                file_id: id,
            }],
        },
        level,
        period: (day, DAY),
        first_commit_time: at,
    }
}

fn ids(p: &MergePlan) -> Vec<u64> {
    p.files.iter().map(|f| f.file_id).collect()
}

/// A name, the live files and the merge wanted.
type Case = (&'static str, Vec<Live>, Option<(Level, Vec<u64>)>);

#[test]
fn hour_and_day_triggers_are_as_the_table_says() {
    let now = D + 12 * HOUR;
    let young = now - HOUR + 1;
    let old = now - HOUR;
    let l0 = |n: u64, at| {
        (1..=n)
            .map(|i| file(i, Level::L0, D, at))
            .collect::<Vec<_>>()
    };
    let cases: Vec<Case> = vec![
        ("one L0, old", l0(1, old), None),
        ("two L0, young", l0(2, young), None),
        (
            "two L0, oldest an hour old",
            l0(2, old),
            Some((Level::Hour, vec![1, 2])),
        ),
        ("eleven young", l0(11, young), None),
        (
            "twelve young",
            l0(HOUR_FILES as u64, young),
            Some((Level::Hour, (1..=12).collect())),
        ),
        (
            "an ended day with two files merges them all to a day",
            vec![
                file(1, Level::Hour, D - DAY, young),
                file(2, Level::L0, D - DAY, young),
            ],
            Some((Level::Day, vec![1, 2])),
        ),
        (
            "an ended day that has a day file is not merged again",
            vec![
                file(1, Level::Day, D - DAY, young),
                file(2, Level::Hour, D - DAY, young),
            ],
            None,
        ),
        (
            "hour files of today are not merged to a day",
            vec![file(1, Level::Hour, D, old), file(2, Level::Hour, D, old)],
            None,
        ),
        (
            "an hour merge takes only the L0 files",
            vec![
                file(1, Level::Hour, D, old),
                file(2, Level::L0, D, old),
                file(3, Level::L0, D, old),
            ],
            Some((Level::Hour, vec![2, 3])),
        ),
    ];
    for (name, files, want) in cases {
        let got = next_merge(&files, now).map(|p| (p.level, ids(&p)));
        assert_eq!(got, want, "{name}");
    }
}

#[test]
fn the_earliest_partition_is_merged_first_and_its_inputs_are_retired() {
    let now = D + 12 * HOUR;
    let files = vec![
        file(5, Level::L0, D, now - 2 * HOUR),
        file(6, Level::L0, D, now - 2 * HOUR),
        file(1, Level::L0, D - DAY, now),
        file(2, Level::L0, D - DAY, now),
    ];
    let p = next_merge(&files, now).unwrap();
    assert_eq!(
        (p.level, p.period, ids(&p)),
        (Level::Day, (D - DAY, DAY), vec![1, 2])
    );
    assert_eq!(
        p.retired.iter().map(|d| d.file_id).collect::<Vec<_>>(),
        vec![1, 2]
    );
}

#[test]
fn the_next_due_time_is_the_oldest_l0_file_plus_an_hour_or_the_days_end() {
    let now = D + 12 * HOUR;
    let files = vec![file(1, Level::L0, D, now - 10), file(2, Level::L0, D, now)];
    assert_eq!(next_due(&files, now), Some(now - 10 + HOUR));
    let ended = vec![file(1, Level::Hour, D, now), file(2, Level::Hour, D, now)];
    assert_eq!(next_due(&ended, now), Some(D + DAY));
    assert_eq!(next_due(&[file(1, Level::L0, D, now)], now), None);
}

/// Applies plans until none is left, as published merges would: inputs leave, one output of the plan's level comes.
fn settle(mut files: Vec<Live>, now: i64) -> Vec<Live> {
    let mut next = 1_000;
    while let Some(p) = next_merge(&files, now) {
        let taken = ids(&p);
        let at = files
            .iter()
            .filter(|f| taken.contains(&f.description.file_id))
            .map(|f| f.first_commit_time)
            .min()
            .unwrap();
        files.retain(|f| !taken.contains(&f.description.file_id));
        next += 1;
        files.push(Live {
            level: p.level,
            period: p.period,
            ..file(next, p.level, p.period.0, at)
        });
    }
    files
}

proptest! {
    #[test]
    fn the_planner_is_deterministic_and_plans_only_live_files_of_one_partition(
        spec in prop::collection::vec((0u8..3, 0i64..3, 0i64..48), 0..40),
        now_h in 0i64..96,
    ) {
        let now = D + now_h * HOUR;
        let files: Vec<Live> = spec.iter().enumerate().map(|(i, (l, d, h))| {
            let level = [Level::L0, Level::Hour, Level::Day][usize::from(*l)];
            file(i as u64 + 1, level, D + (d - 1) * DAY, D + h * HOUR)
        }).collect();
        let a = next_merge(&files, now);
        let mut rev = files.clone();
        rev.reverse();
        prop_assert_eq!(&a, &next_merge(&rev, now));
        if let Some(p) = a {
            let mut seen = std::collections::BTreeSet::new();
            for f in &p.files {
                prop_assert!(seen.insert(f.file_id), "a file planned twice");
                let live = files.iter().find(|x| x.description.file_id == f.file_id).unwrap();
                prop_assert_eq!(live.period, p.period);
            }
        }
    }

    #[test]
    fn g6_a_settled_ended_day_holds_one_file_and_today_at_most_24_hour_and_12_l0_files(
        hours in prop::collection::vec(0i64..24, 0..60),
    ) {
        let now = D + DAY + 30 * 60_000_000_000;
        let mut files = Vec::new();
        for (i, h) in hours.iter().enumerate() {
            files.push(file(i as u64 + 1, Level::L0, D, D + h * HOUR));
            files.push(file(i as u64 + 500, Level::L0, D + DAY, now - 59 * 60_000_000_000));
        }
        let left = settle(files, now);
        let of = |day: i64, level: Level| left.iter().filter(|f| f.period.0 == day && f.level == level).count();
        prop_assert!(left.iter().filter(|f| f.period.0 == D).count() <= 1);
        prop_assert!(of(D + DAY, Level::Hour) <= 24);
        prop_assert!(of(D + DAY, Level::L0) < HOUR_FILES);
    }
}
