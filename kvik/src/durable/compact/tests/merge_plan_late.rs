//! C4d2: late data, restored files first and the weeks a run places in (compaction design 3.3, 3.6).

use kvik_chunk::file::Level;
use kvik_files::desc::FileClass;
use kvik_log::setaside::RestoredEnd;

use super::super::merge_plan::{Live, Upper, crosses, next_merge, weeks_merged};
use super::merge_plan::{file, ids};

const HOUR: i64 = 3_600_000_000_000;
const DAY: i64 = 24 * HOUR;
const WEEK: i64 = 7 * DAY;
const D: i64 = 2_600 * WEEK;
const ON: Upper = Upper {
    on: true,
    release: false,
};

/// A day file of day `D` published at `published`, and `n` L0 files of the day each spanning `t` from 0 to `reach`.
fn day_with_late(n: u64, reach: i64, published: i64) -> Vec<Live> {
    let mut top = file(1, Level::Day, D, D);
    top.t_range = (D, D + DAY - 1);
    top.published = published;
    let mut out = vec![top];
    for i in 0..n {
        let mut f = file(10 + i, Level::L0, D, D + 30 * DAY);
        f.t_range = (D, D + reach);
        out.push(f);
    }
    out
}

/// A name, the live files and the inputs wanted.
type Case = (&'static str, Vec<Live>, Option<Vec<u64>>);

#[test]
fn late_data_triggers_are_as_the_table_says() {
    let now = D + 10 * DAY;
    let cases: Vec<Case> = vec![
        (
            "four overlap: no merge",
            day_with_late(3, HOUR, D + DAY),
            None,
        ),
        (
            "top files alone, overlapping: nothing waits",
            (0..5)
                .map(|i| {
                    let mut f = file(1 + i, Level::Day, D, D);
                    f.t_range = (D, D + HOUR);
                    f
                })
                .collect(),
            None,
        ),
        (
            "five overlap: the period's files",
            day_with_late(4, HOUR, D + DAY),
            Some(vec![1, 10, 11, 12, 13]),
        ),
        (
            "five overlap, top published within the day",
            day_with_late(4, HOUR, now - HOUR),
            None,
        ),
        (
            "sixteen waiting merge within the day",
            day_with_late(16, HOUR, now - HOUR),
            Some([1].into_iter().chain(10..26).collect()),
        ),
        (
            "no top file: the day merge, not late data",
            day_with_late(5, HOUR, D + DAY)[1..].to_vec(),
            Some((10..15).collect()),
        ),
        (
            "in-order files do not overlap",
            (0..6)
                .map(|i| {
                    let mut f = file(10 + i, Level::L0, D, D + 30 * DAY);
                    f.t_range = (D + i as i64 * HOUR, D + i as i64 * HOUR + 1);
                    f
                })
                .chain(day_with_late(0, 0, D + DAY).into_iter().map(|mut f| {
                    f.t_range = (D + 20 * HOUR, D + 21 * HOUR);
                    f
                }))
                .collect(),
            None,
        ),
        (
            "revision files are not counted",
            day_with_late(4, HOUR, D + DAY)
                .into_iter()
                .map(|mut f| {
                    if f.description.file_id == 13 {
                        f.description.class = FileClass::Revision;
                    }
                    f
                })
                .collect(),
            None,
        ),
    ];
    for (name, files, want) in cases {
        let got = next_merge(&files, now, ON).map(|p| {
            assert_eq!(p.period, (D, DAY), "{name}");
            assert_eq!(p.level, Level::Day, "{name}");
            ids(&p)
        });
        assert_eq!(got, want, "{name}");
        assert!(
            next_merge(&files, now, Upper::default()).is_none_or(|p| !ids(&p).contains(&1)),
            "{name}: late data merged with the upper levels off"
        );
    }
}

#[test]
fn a_restored_file_is_merged_ahead_of_the_ladder_at_its_periods_top_level() {
    let now = D + HOUR;
    let mut a = file(1, Level::Hour, D, D);
    a.restored = true;
    let ladder = vec![
        file(5, Level::L0, D - DAY, D - 2 * DAY),
        file(6, Level::L0, D - DAY, D - 2 * DAY),
    ];
    let files = [ladder.clone(), vec![a.clone(), file(2, Level::L0, D, D)]].concat();
    let p = next_merge(&files, now, ON).unwrap();
    assert_eq!(
        (p.level, p.period, ids(&p)),
        (Level::Hour, (D, DAY), vec![1, 2])
    );
    let alone = next_merge(
        &[file(3, Level::L0, D, D), {
            let mut f = file(4, Level::L0, D, D);
            f.restored = true;
            f
        }],
        now,
        ON,
    )
    .unwrap();
    assert_eq!(
        (alone.level, ids(&alone)),
        (Level::Hour, vec![3, 4]),
        "an L0 period merges to an hour file"
    );
    let off = next_merge(&files, now, Upper::default()).unwrap();
    assert_eq!(
        ids(&off),
        vec![5, 6],
        "with the upper levels off the ladder goes first"
    );
}

#[test]
fn a_file_crosses_a_restored_end_only_when_made_before_it_and_its_range_spans_it() {
    let mut d = file(1, Level::L0, D, D).description;
    let end = |generation, end| RestoredEnd { generation, end };
    d.generation = 1;
    d.range = Some(((1, 10), (1, 20)));
    assert!(crosses(&d, &[end(2, (1, 15))]));
    assert!(crosses(&d, &[end(2, (1, 10))]));
    assert!(
        !crosses(&d, &[end(2, (1, 20))]),
        "the end is its last position: nothing set aside"
    );
    assert!(!crosses(&d, &[end(2, (1, 9))]));
    assert!(
        !crosses(&d, &[end(1, (1, 15))]),
        "made at the claimed generation: after the restore"
    );
    assert!(!crosses(&d, &[]));
    d.range = None;
    assert!(!crosses(&d, &[end(2, (1, 15))]));
}

#[test]
fn the_weeks_merged_are_those_with_a_live_week_file() {
    let mut w = file(1, Level::Week, D, D);
    w.period = (D, WEEK);
    let files = vec![w, file(2, Level::Day, D + WEEK, D)];
    assert_eq!(weeks_merged(&files), [D / WEEK].into());
    assert_eq!(
        super::super::period(D + DAY, D + DAY, &weeks_merged(&files)),
        Some((D, WEEK))
    );
}

#[test]
fn the_parts_of_a_split_period_count_once_in_the_late_overlap() {
    let now = D + 2 * DAY;
    let split = |late: u64| {
        let mut files = day_with_late(late, HOUR, D + DAY);
        for id in 2..=6 {
            let mut part = files[0].clone();
            part.description.file_id = id;
            files.push(part);
        }
        files
    };
    for late in [1, 3] {
        assert_eq!(next_merge(&split(late), now, ON), None, "{late} late files");
    }
    let p = next_merge(&split(4), now, ON).unwrap();
    assert_eq!((p.level, p.files.len()), (Level::Day, 10));
}
