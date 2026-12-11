use kvik_chunk::file::Level;
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use proptest::prelude::*;

use super::super::merge_plan::{HOUR_FILES, Live, MergePlan, Upper, next_due, next_merge};

const HOUR: i64 = 3_600_000_000_000;
const DAY: i64 = 24 * HOUR;
const D: i64 = 20_000 * DAY;

pub(super) fn file(id: u64, level: Level, day: i64, at: i64) -> Live {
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
        bytes: 0,
        left_log: true,
        t_range: (at, at),
        published: 0,
        restored: false,
        held: false,
    }
}

pub(super) fn ids(p: &MergePlan) -> Vec<u64> {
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
        let got = next_merge(&files, now, Upper::default()).map(|p| (p.level, ids(&p)));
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
    let p = next_merge(&files, now, Upper::default()).unwrap();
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
    assert_eq!(next_due(&files, Upper::default()), Some(now - 10 + HOUR));
    let ended = vec![file(1, Level::Hour, D, now), file(2, Level::Hour, D, now)];
    assert_eq!(next_due(&ended, Upper::default()), Some(D + DAY));
    assert_eq!(
        next_due(&[file(1, Level::L0, D, now)], Upper::default()),
        None
    );
}

fn revision(id: u64, day: i64, at: i64) -> Live {
    let mut f = file(id, Level::L0, day, at);
    f.description.class = FileClass::Revision;
    f
}

/// Applies plans until none is left, as published merges would: inputs leave; a current output of the plan's level
/// comes, and a revision output when any input was a revision file.
fn settle(mut files: Vec<Live>, now: i64, next: &mut u64) -> Vec<Live> {
    while let Some(p) = next_merge(&files, now, Upper::default()) {
        let taken = ids(&p);
        let ins: Vec<&Live> = files
            .iter()
            .filter(|f| taken.contains(&f.description.file_id))
            .collect();
        let at = ins.iter().map(|f| f.first_commit_time).min().unwrap();
        let revised = ins
            .iter()
            .any(|f| f.description.class == FileClass::Revision);
        files.retain(|f| !taken.contains(&f.description.file_id));
        *next += 1;
        files.push(file(*next, p.level, p.period.0, at));
        if revised {
            *next += 1;
            let mut r = file(*next, p.level, p.period.0, at);
            r.description.class = FileClass::Revision;
            files.push(r);
        }
    }
    files
}

fn current(files: &[Live], level: Level) -> usize {
    files
        .iter()
        .filter(|f| f.level == level && f.description.class == FileClass::Current)
        .count()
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
        let a = next_merge(&files, now, Upper::default());
        let mut rev = files.clone();
        rev.reverse();
        prop_assert_eq!(&a, &next_merge(&rev, now, Upper::default()));
        if let Some(p) = a {
            let mut seen = std::collections::BTreeSet::new();
            for f in &p.files {
                prop_assert!(seen.insert(f.file_id), "a file planned twice");
                let live = files.iter().find(|x| x.description.file_id == f.file_id).unwrap();
                prop_assert_eq!(live.period, p.period);
            }
        }
    }

    /// A clock stepped through a day at a run every `minutes` (at most twelve runs an hour, Q-4350), each run an L0
    /// current file and sometimes a revision file, the planner settled after each run and once after the day.
    #[test]
    fn g6_at_twelve_runs_an_hour_or_fewer_a_day_holds_at_most_24_hour_and_12_l0_current_files_then_one(
        minutes in prop::sample::select(vec![5i64, 6, 10, 15, 20, 30, 60]),
        revised in prop::collection::vec(any::<bool>(), 288),
    ) {
        let (mut files, mut id, mut next) = (Vec::new(), 0u64, 100_000u64);
        let step = minutes * 60_000_000_000;
        let (mut now, mut k) = (D, 0);
        while now < D + DAY {
            id += 1;
            files.push(file(id, Level::L0, D, now));
            if revised[k] {
                id += 1;
                files.push(revision(id, D, now));
            }
            files = settle(files, now, &mut next);
            prop_assert!(current(&files, Level::Hour) <= 24, "{} hour files after run {}", current(&files, Level::Hour), k);
            prop_assert!(current(&files, Level::L0) < HOUR_FILES);
            now += step;
            k += 1;
        }
        let files = settle(files, D + DAY, &mut next);
        prop_assert_eq!(files.iter().filter(|f| f.description.class == FileClass::Current).count(), 1);
        prop_assert_eq!(current(&files, Level::Day), 1);
    }
}

#[test]
fn publish_times_are_read_only_for_a_period_with_a_top_file_and_files_waiting() {
    use super::super::merge_plan::publish_times_needed;
    let day = 30 * DAY;
    let top = file(1, Level::Day, day, day);
    let waiting = file(2, Level::L0, day, day + 1);
    let elsewhere = file(3, Level::L0, day + DAY, day + DAY);
    assert!(!publish_times_needed(&[]));
    assert!(!publish_times_needed(&[waiting.clone(), elsewhere.clone()]));
    assert!(!publish_times_needed(&[top.clone(), elsewhere]));
    assert!(publish_times_needed(&[top.clone(), waiting.clone()]));
    let mut sparse = top;
    sparse.level = Level::Sparse;
    assert!(!publish_times_needed(&[sparse, waiting]));
}
