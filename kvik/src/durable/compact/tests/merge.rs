use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use kvik_chunk::file::{Level, Position};
use kvik_log::content::Item;
use kvik_log::entries::Entry;
use kvik_log::facts::{FactFlags, FactRow, Quality};
use kvik_log::setaside::SetAside;
use kvik_model::compaction::Placed;
use proptest::prelude::*;

use super::super::final_path;
use super::super::merge::{MergeInput, merge, take};
use super::super::reference::{place, verified_or_removed, write};
use super::super::run::{RunInput, run};
use super::super::{Output, RunError, VerifyError};
use super::{
    DAY, TestBatch, input, input_contents, output_contents, put_segment, segment_bytes, temp_dir,
    value_for,
};

prop_compose! {
    fn item()(series in 1u32..=4, day in 0i64..2, slot in 0i64..3, v in any::<u16>(), changed in 0u64..3,
              entry in 0u8..10) -> Item {
        if entry == 0 {
            return Item::Entry(Box::new(Entry::Tzdata { version: format!("2026{}", char::from(b'a' + (v % 26) as u8)) }));
        }
        Item::Fact(FactRow {
            series_id: series,
            t: 30 * DAY + day * DAY + slot * 1_000,
            quality: Quality::Good,
            flags: FactFlags::default(),
            value: value_for(series, v, false),
            changed_at: (series == 4).then_some(changed),
        })
    }
}

prop_compose! {
    /// Two to five segments of generation 0, one to three batches each, committed within two days of the data.
    fn segments()(shape in prop::collection::vec(prop::collection::vec(prop::collection::vec(item(), 1..6), 1..4), 2..6))
                 -> Vec<Vec<TestBatch>> {
        let (mut seq, mut commit) = (1u64, 31 * DAY);
        shape.into_iter().map(|batches| batches.into_iter().map(|items| {
            commit += 1_000;
            let len: u64 = items.iter().map(Item::sequences).sum();
            let b = TestBatch { first: seq, received_at: commit, commit_time: commit, items };
            seq += len;
            b
        }).collect()).collect()
    }
}

fn with_first<'a>(i: &RunInput<'a>, first_file_id: u64) -> RunInput<'a> {
    RunInput {
        first_file_id,
        run_id: None,
        ..*i
    }
}

/// Moves `outputs` to their final names, as a publish does.
fn settle(dir: &Path, outputs: &[Output]) -> Vec<(MergeInput, (i64, i64))> {
    outputs
        .iter()
        .map(|o| {
            std::fs::rename(&o.path, final_path(dir, o.id.generation, o.id.file_id)).unwrap();
            let f = MergeInput {
                generation: o.id.generation,
                file_id: o.id.file_id,
            };
            (f, (o.layout.period_start, o.layout.period_len))
        })
        .collect()
}

type Held = BTreeMap<Position, Vec<(super::Content, Placed)>>;

fn classes(outputs: &[Output]) -> Held {
    output_contents(outputs)
        .into_iter()
        .map(|(p, v)| (p, v.into_iter().map(|(c, pl)| (c, pl.class)).collect()))
        .collect()
}

fn merged_equals_one_run(segs: &[Vec<TestBatch>], levels: &[Level]) -> Held {
    merged_equals_one_run_with(segs, levels, &SetAside::new(vec![]))
}

/// Merges every period's `files` at `level`, the outputs' ids from `first`.
fn merge_round(
    base: &RunInput<'_>,
    files: Vec<(MergeInput, (i64, i64))>,
    level: Level,
    first: u64,
) -> Vec<Output> {
    let mut by_period: BTreeMap<(i64, i64), Vec<MergeInput>> = BTreeMap::new();
    for (f, p) in files {
        by_period.entry(p).or_default().push(f);
    }
    let mut merged = Vec::new();
    for (k, (period, fs)) in by_period.into_iter().enumerate() {
        let outs = merge(&with_first(base, first + 10 * k as u64), &fs, level, period).unwrap();
        for o in &outs {
            assert_eq!(o.layout.level, level);
            assert_eq!((o.layout.period_start, o.layout.period_len), period);
            let named: BTreeSet<u64> = o.layout.inputs.iter().map(|i| i.file_id).collect();
            assert_eq!(named, fs.iter().map(|f| f.file_id).collect());
        }
        merged.extend(outs);
    }
    merged
}

/// Each segment compacted by its own run, then every period's files merged at each of `levels` in turn, against one
/// run over all of them: the same positions, content and class (G-2, G-3), and every fact as the segments hold it.
fn merged_equals_one_run_with(segs: &[Vec<TestBatch>], levels: &[Level], sa: &SetAside) -> Held {
    let dir = temp_dir("merge");
    let weeks = BTreeSet::new();
    let base = input(&dir, sa, &weeks);
    let cands: Vec<_> = segs
        .iter()
        .enumerate()
        .map(|(i, b)| put_segment(&dir, 0, i as u64 + 1, &segment_bytes(0, i as u64 + 1, b)))
        .collect();
    let mut files = Vec::new();
    for (i, c) in cands.iter().enumerate() {
        let outs = run(
            &with_first(&base, 100 * (i as u64 + 1)),
            std::slice::from_ref(c),
        )
        .unwrap();
        files.extend(settle(&dir, &outs));
    }
    let mut merged = Vec::new();
    for (round, level) in levels.iter().enumerate() {
        merged = merge_round(&base, files, *level, 10_000 * (round as u64 + 1));
        files = settle(&dir, &merged);
        for o in &mut merged {
            o.path = final_path(&dir, o.id.generation, o.id.file_id);
        }
    }
    let joint = run(&with_first(&base, 50_000), &cands).unwrap();
    let got = classes(&merged);
    assert!(got.values().all(|v| v.len() == 1), "a position held twice");
    assert_eq!(got, classes(&joint));
    let written = input_contents(&segs.iter().map(|b| (0, b.clone())).collect::<Vec<_>>());
    let held: BTreeMap<_, _> = got.iter().map(|(p, v)| (*p, v[0].0.clone())).collect();
    assert_eq!(
        held, written,
        "the merged files hold every fact as written, once"
    );
    std::fs::remove_dir_all(&dir).unwrap();
    got
}

proptest! {
    #[test]
    fn a_merge_of_runs_holds_what_one_run_over_their_segments_holds(segs in segments()) {
        merged_equals_one_run(&segs, &[Level::Hour, Level::Day]);
    }
}

fn reading(series: u32, t: i64, v: u16) -> Item {
    Item::Fact(FactRow {
        series_id: series,
        t,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: value_for(series, v, false),
        changed_at: None,
    })
}

fn batch(first: u64, commit: i64, items: Vec<Item>) -> TestBatch {
    TestBatch {
        first,
        received_at: commit,
        commit_time: commit,
        items,
    }
}

#[test]
fn a_key_written_in_two_runs_keeps_only_the_later_row_current_after_the_merge() {
    let t = 30 * DAY;
    let segs = vec![
        vec![batch(1, 31 * DAY, vec![reading(1, t, 1), reading(2, t, 5)])],
        vec![batch(3, 31 * DAY + 1, vec![reading(1, t, 2)])],
    ];
    merged_equals_one_run(&segs, &[Level::Day]);
}

#[test]
fn set_aside_facts_stay_set_aside_through_a_merge() {
    let t = 30 * DAY;
    let segs = vec![
        vec![batch(1, 31 * DAY, vec![reading(1, t, 1)])],
        vec![batch(
            2,
            31 * DAY + 1,
            vec![reading(1, t, 2), reading(2, t, 3)],
        )],
    ];
    let sa = SetAside::new(vec![kvik_log::setaside::RestoredEnd {
        generation: 1,
        end: (0, 1),
    }]);
    let got = merged_equals_one_run_with(&segs, &[Level::Hour, Level::Day], &sa);
    for p in [(0, 2), (0, 3)] {
        assert_eq!(got[&p][0].1, Placed::SetAside, "{p:?}");
    }
    assert_eq!(got[&(0, 1)][0].1, Placed::Current);
}

/// Two settled runs of one day and the merge's input.
fn two_runs(dir: &Path, base: &RunInput<'_>) -> (Vec<MergeInput>, (i64, i64)) {
    let t = 30 * DAY;
    let a = put_segment(
        dir,
        0,
        1,
        &segment_bytes(
            0,
            1,
            &[batch(1, 31 * DAY, vec![reading(1, t, 1), reading(2, t, 3)])],
        ),
    );
    let b = put_segment(
        dir,
        0,
        2,
        &segment_bytes(0, 2, &[batch(3, 31 * DAY + 1, vec![reading(1, t, 2)])]),
    );
    let mut files = settle(dir, &run(&with_first(base, 100), &[a]).unwrap());
    files.extend(settle(dir, &run(&with_first(base, 200), &[b]).unwrap()));
    let period = files[0].1;
    assert!(files.iter().all(|f| f.1 == period));
    (files.into_iter().map(|f| f.0).collect(), period)
}

#[test]
fn rule_3_refuses_a_merge_whose_outputs_drop_a_row_and_removes_them() {
    let dir = temp_dir("merge-short");
    let (sa, weeks) = (SetAside::new(vec![]), BTreeSet::new());
    let base = input(&dir, &sa, &weeks);
    let (files, period) = two_runs(&dir, &base);
    let m = with_first(&base, 900);
    let taken = take(&m, &files, Level::Hour, period).unwrap();
    let mut parts = place(&m, &taken).unwrap();
    let part = parts.values_mut().next().unwrap();
    assert!(part.current.remove(&2).is_some());
    let written = write(&m, &taken, parts).unwrap();
    let e = verified_or_removed(&m, &taken, &written).unwrap_err();
    assert!(
        matches!(
            e,
            RunError::Verify(VerifyError::Counts | VerifyError::Checksum(_))
        ),
        "{e:?}"
    );
    assert!(
        written.iter().all(|w| !w.path.exists()),
        "an output of a refused merge is left"
    );
    for f in &files {
        assert!(
            final_path(&dir, f.generation, f.file_id).exists(),
            "an input was touched"
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_merge_refuses_an_input_of_another_period() {
    let dir = temp_dir("merge-period");
    let (sa, weeks) = (SetAside::new(vec![]), BTreeSet::new());
    let base = input(&dir, &sa, &weeks);
    let (files, period) = two_runs(&dir, &base);
    let other = (period.0 + DAY, period.1);
    let e = merge(&with_first(&base, 900), &files, Level::Hour, other).unwrap_err();
    assert!(matches!(e, RunError::Stalled(_)), "{e:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}
