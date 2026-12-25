//! The stepped merge against the whole one (Q-7672), and the inputs it refuses.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kvik_chunk::file::Level;
use kvik_log::setaside::{RestoredEnd, SetAside};
use kvik_log::writer::share::{Background, Next};
use kvik_model::compaction::Placed;
use proptest::prelude::*;

use super::super::merge::{Merge, MergeInput, cut};
use super::super::reference::merge::merge_whole;
use super::super::run::{MINIMAL_MEMORY, RunInput, run};
use super::super::segment::PIECE;
use super::super::task::RunTask;
use super::super::{Output, RunError, VerifyError};
use super::merge::{batch, classes, named, reading, segments, settle, with_first};
use super::task::file_bytes;
use super::{DAY, TestBatch, input, put_segment, segment_bytes, temp_dir};

const WEEK: i64 = 7 * DAY;

/// Memory under which a group is each series cut finely by `t`, one or more series, and everything.
const MEMORIES: [u64; 3] = [0, 1 << 20, MINIMAL_MEMORY];

fn streamed(input: RunInput<'_>, merge: &Merge, memory: u64) -> Result<Vec<Output>, RunError> {
    let mut task = RunTask::merging(input, merge.clone(), memory);
    while !task.step_run() {}
    task.outcome().unwrap()
}

fn whole(input: &RunInput<'_>, m: &Merge) -> Result<Vec<Output>, RunError> {
    merge_whole(input, &m.files, m.level, m.period, m.cap)
}

/// An output's identity, layout, length, hash and bytes; a refusal's text.
type Made = Result<Vec<(String, Vec<u8>)>, String>;

/// What a merge made, its files removed.
fn made(r: Result<Vec<Output>, RunError>) -> Made {
    let out = r.map_err(|e| format!("{e:?}"))?;
    let bytes = file_bytes(&out);
    Ok(out
        .iter()
        .zip(bytes)
        .map(|(o, (_, b))| {
            std::fs::remove_file(&o.path).unwrap();
            (
                format!("{:?}{:?}{}{:?}", o.id, o.layout, o.len, o.sha256),
                b,
            )
        })
        .collect())
}

fn ended(end: u64) -> SetAside {
    SetAside::new(vec![RestoredEnd {
        generation: 1,
        end: (0, end),
    }])
}

/// Each segment compacted by its own run under `sa`, at their final names.
fn runs(dir: &Path, segs: &[Vec<TestBatch>], sa: &SetAside) -> Vec<(MergeInput, (i64, i64))> {
    let weeks = BTreeSet::new();
    let mut base = input(dir, sa, &weeks);
    base.registry = &named;
    let mut files = Vec::new();
    for (i, b) in segs.iter().enumerate() {
        let id = i as u64 + 1;
        let c = put_segment(dir, 0, id, &segment_bytes(0, id, b));
        // A run refuses an entry past a restored end (Q-1413); its files are then made before the restore.
        let outs = run(&with_first(&base, 100 * id), std::slice::from_ref(&c)).or_else(|_| {
            let none = SetAside::new(vec![]);
            let before = RunInput {
                set_aside: &none,
                ..with_first(&base, 100 * id)
            };
            run(&before, std::slice::from_ref(&c))
        });
        files.extend(settle(dir, &outs.unwrap()));
    }
    files
}

/// Merges by period at `level`, each streamed at every memory and whole, to the same bytes or the same refusal;
/// returns the whole merges' files, settled.
fn same_as_the_whole_merge(
    dir: &Path,
    files: &[(MergeInput, (i64, i64))],
    level: Level,
    sa: &SetAside,
    cap: Option<u64>,
    first: u64,
) -> Vec<(MergeInput, (i64, i64))> {
    let weeks = BTreeSet::new();
    let mut base = input(dir, sa, &weeks);
    base.registry = &named;
    let mut by_period: BTreeMap<(i64, i64), Vec<MergeInput>> = BTreeMap::new();
    for (f, p) in files {
        let p = match level {
            Level::Week => (p.0.div_euclid(WEEK) * WEEK, WEEK),
            _ => *p,
        };
        by_period.entry(p).or_default().push(*f);
    }
    let mut out = Vec::new();
    for (k, (period, files)) in by_period.into_iter().enumerate() {
        let inp = with_first(&base, first + 100 * k as u64);
        let m = Merge {
            files,
            level,
            period,
            cap,
        };
        let want = made(whole(&inp, &m));
        for memory in MEMORIES {
            assert_eq!(made(streamed(inp, &m, memory)), want, "memory {memory}");
        }
        if want.is_ok() {
            out.extend(settle(dir, &whole(&inp, &m).unwrap()));
        }
    }
    out
}

proptest! {
    #[test]
    fn a_streamed_merge_writes_the_bytes_the_whole_merge_writes(
        segs in segments(),
        before in prop::option::of(0u64..30),
        after in prop::option::of(0u64..30),
        cap in prop_oneof![Just(None), Just(Some(0u64)), (300u64..3_000).prop_map(Some)],
    ) {
        let dir = temp_dir("merge-stream");
        let sa = |e: Option<u64>| e.map_or_else(|| SetAside::new(vec![]), ended);
        let made_under = sa(before);
        let files = runs(&dir, &segs, &made_under);
        // A restore made later holds more rows aside; one that ended below the first holds them all.
        let merged_under = sa(match (before, after) {
            (Some(b), Some(a)) => Some(b.min(a)),
            (b, a) => b.or(a),
        });
        let hour = same_as_the_whole_merge(&dir, &files, Level::Hour, &merged_under, cap, 10_000);
        prop_assert!(!hour.is_empty());
        let day = same_as_the_whole_merge(&dir, &hour, Level::Day, &merged_under, cap, 20_000);
        prop_assert!(!day.is_empty());
        let week = same_as_the_whole_merge(&dir, &day, Level::Week, &merged_under, cap, 30_000);
        prop_assert!(!week.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

const T: i64 = 30 * DAY;

fn one_batch(first: u64, rows: u16) -> Vec<TestBatch> {
    let items = (0..rows).map(|k| reading(1, T + i64::from(k), k)).collect();
    vec![batch(first, T + 1_000, items)]
}

/// The outcomes of `m` streamed at every memory.
fn at_every_memory(dir: &Path, sa: &SetAside, m: &Merge) -> Vec<Result<Vec<Output>, RunError>> {
    let weeks = BTreeSet::new();
    let base = input(dir, sa, &weeks);
    MEMORIES
        .iter()
        .enumerate()
        .map(|(i, memory)| streamed(with_first(&base, 900 + 10 * i as u64), m, *memory))
        .collect()
}

fn day_merge(files: &[(MergeInput, (i64, i64))]) -> Merge {
    Merge {
        files: files.iter().map(|f| f.0).collect(),
        level: Level::Day,
        period: files[0].1,
        cap: None,
    }
}

/// No output of a refused merge stays under `data/`.
fn left_over(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir.join("data"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "tmp"))
        .collect()
}

#[test]
fn a_streamed_merge_refuses_a_position_two_inputs_hold() {
    let dir = temp_dir("stream-twice");
    let none = SetAside::new(vec![]);
    let mut files = runs(&dir, &[one_batch(1, 9)], &none);
    let weeks = BTreeSet::new();
    let base = input(&dir, &none, &weeks);
    let c = put_segment(&dir, 0, 1, &segment_bytes(0, 1, &one_batch(1, 9)));
    files.extend(settle(&dir, &run(&with_first(&base, 500), &[c]).unwrap()));
    for r in at_every_memory(&dir, &none, &day_merge(&files)) {
        let e = r.unwrap_err();
        assert!(matches!(e, RunError::Verify(VerifyError::Counts)), "{e:?}");
    }
    assert_eq!(left_over(&dir), Vec::<PathBuf>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_streamed_merge_refuses_an_input_of_another_period() {
    let dir = temp_dir("stream-period");
    let none = SetAside::new(vec![]);
    let files = runs(&dir, &[one_batch(1, 3), one_batch(4, 3)], &none);
    let mut m = day_merge(&files);
    for off in [DAY, -DAY, 1] {
        m.period.0 = T + off;
        for r in at_every_memory(&dir, &none, &m) {
            let e = r.unwrap_err();
            assert!(matches!(e, RunError::Stalled(_)), "{e:?}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_restored_row_in_an_unflagged_chunk_stays_set_aside_when_streamed() {
    let dir = temp_dir("stream-restored");
    let segs = [
        one_batch(1, 1),
        vec![batch(
            2,
            T + 2_000,
            vec![reading(1, T, 7), reading(1, T + 50, 8)],
        )],
    ];
    let files = runs(&dir, &segs, &SetAside::new(vec![]));
    for r in at_every_memory(&dir, &ended(1), &day_merge(&files)) {
        let got = classes(&r.unwrap());
        assert_eq!(got[&(0, 1)][0].1, Placed::Current);
        for p in [(0, 2), (0, 3)] {
            assert_eq!(got[&p][0].1, Placed::SetAside, "{p:?}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_chunk_flagged_set_aside_with_no_restored_end_in_force_is_not_merged_as_current() {
    let dir = temp_dir("stream-flagged");
    let files = runs(&dir, &[one_batch(1, 1), one_batch(2, 2)], &ended(1));
    let none = SetAside::new(vec![]);
    for r in at_every_memory(&dir, &none, &day_merge(&files)) {
        let e = r.unwrap_err();
        assert!(
            matches!(e, RunError::Verify(VerifyError::Placement(_))),
            "{e:?}"
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn each_step_of_a_merge_declares_at_most_one_piece_of_device_work() {
    let dir: &'static Path = Box::leak(temp_dir("stream-steps").into_boxed_path());
    let none: &'static SetAside = Box::leak(Box::new(SetAside::new(vec![])));
    let weeks: &'static BTreeSet<i64> = Box::leak(Box::new(BTreeSet::new()));
    let segs: Vec<Vec<TestBatch>> = (0..4u64)
        .map(|s| {
            // Fixed-width values: a block of long texts is one read above a piece, as it is for a run.
            let items = (0..20_000u64)
                .map(|k| reading((k % 7) as u32 + 4, T + (k * 4 + s) as i64, (k * 31) as u16))
                .collect();
            vec![batch(1 + s * 20_000, T + 1_000 + s as i64, items)]
        })
        .collect();
    let files = runs(dir, &segs, none);
    let mut task = RunTask::merging(
        with_first(&input(dir, none, weeks), 900),
        day_merge(&files),
        MINIMAL_MEMORY,
    );
    let (mut device, mut steps) = (0u64, 0u64);
    loop {
        match task.next() {
            Next::Idle => break,
            Next::Device(n) => {
                assert!(n <= PIECE as u64, "a step of {n} bytes");
                device += 1;
            }
            Next::Cpu => {}
        }
        task.step();
        steps += 1;
    }
    task.outcome().unwrap().unwrap();
    assert!(
        device > 20 && steps > device,
        "{device} device steps of {steps}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_cut_takes_series_until_the_next_would_pass_the_cap() {
    let cut = |sizes: &[u64], cap| -> Vec<(usize, usize)> {
        cut(sizes, cap).iter().map(|r| (r.start, r.end)).collect()
    };
    assert_eq!(
        cut(&[3, 3, 3, 9, 1], Some(6)),
        [(0, 2), (2, 3), (3, 4), (4, 5)]
    );
    assert_eq!(cut(&[3, 3], Some(6)), [(0, 2)]);
    assert_eq!(cut(&[3, 3], None), [(0, 2)]);
    assert_eq!(cut(&[], Some(1)), [(0, 0)]);
    assert_eq!(cut(&[5, 5], Some(0)), [(0, 1), (1, 2)]);
}
