use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use kvik_chunk::file::{Class, CompactedFile, Level, Position};
use kvik_log::content::Item;
use kvik_log::entries::Entry;
use kvik_log::facts::{FactFlags, FactRow, Quality};
use kvik_log::setaside::SetAside;
use kvik_model::compaction::Placed;
use proptest::prelude::*;

use super::super::final_path;
use super::super::merge::{MergeInput, merge, merge_capped};
use super::super::reference::merge::take;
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
        if entry == 1 {
            return Item::Entry(Box::new(super::label_change(series, v)));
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
    pub(super) fn segments()(shape in prop::collection::vec(prop::collection::vec(prop::collection::vec(item(), 1..6), 1..4), 2..6))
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

pub(super) fn with_first<'a>(i: &RunInput<'a>, first_file_id: u64) -> RunInput<'a> {
    RunInput {
        first_file_id,
        run_id: None,
        ..*i
    }
}

/// Moves `outputs` to their final names, as a publish does.
pub(super) fn settle(dir: &Path, outputs: &[Output]) -> Vec<(MergeInput, (i64, i64))> {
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

pub(super) type Held = BTreeMap<Position, Vec<(super::Content, Placed)>>;

pub(super) fn classes(outputs: &[Output]) -> Held {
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

pub(super) fn reading(series: u32, t: i64, v: u16) -> Item {
    Item::Fact(FactRow {
        series_id: series,
        t,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: value_for(series, v, false),
        changed_at: None,
    })
}

pub(super) fn batch(first: u64, commit: i64, items: Vec<Item>) -> TestBatch {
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

#[test]
fn a_week_merge_takes_day_inputs_inside_its_week_and_places_its_outputs_in_the_week() {
    let dir = temp_dir("merge-week");
    let (sa, weeks) = (SetAside::new(vec![]), BTreeSet::new());
    let base = input(&dir, &sa, &weeks);
    let (files, period) = two_runs(&dir, &base);
    let week = (period.0.div_euclid(7 * DAY) * 7 * DAY, 7 * DAY);
    assert_ne!(
        week.0 + week.1,
        period.0 + period.1,
        "the day is not the week's last"
    );
    let straddles = (period.0 + 1, 7 * DAY);
    let e = merge(&with_first(&base, 900), &files, Level::Week, straddles).unwrap_err();
    assert!(matches!(e, RunError::Stalled(_)), "{e:?}");
    let out = merge(&with_first(&base, 900), &files, Level::Week, week).unwrap();
    assert!(!out.is_empty());
    for o in &out {
        assert_eq!((o.layout.period_start, o.layout.period_len), week);
        assert_eq!(o.layout.level, Level::Week);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Two settled runs of one day, the first over series 1 to `n` and a tzdata entry, the second over the first half, and the
/// merge's input; series `s` is named `s/(1000 - s)`, so name order is the reverse of id order.
fn many_series(dir: &Path, base: &RunInput<'_>, n: u32) -> (Vec<MergeInput>, (i64, i64)) {
    let t = 30 * DAY;
    let rows = |v: u16, k: u32| (1..=k).map(|s| reading(s, t, v)).collect::<Vec<_>>();
    let mut first_rows = rows(1, n);
    // An entry is placed by its commit time: both commits stay in the facts' day.
    first_rows.push(Item::Entry(Box::new(Entry::Tzdata {
        version: "2026a".into(),
    })));
    first_rows.push(Item::Entry(Box::new(super::label_change(1, 0))));
    let a = put_segment(
        dir,
        0,
        1,
        &segment_bytes(0, 1, &[batch(1, 30 * DAY + 1_000, first_rows)]),
    );
    let first = 3 + u64::from(n);
    let later = &[batch(first, 30 * DAY + 2_000, rows(2, n.div_ceil(2)))];
    let b = put_segment(dir, 0, 2, &segment_bytes(0, 2, later));
    let mut files = settle(dir, &run(&with_first(base, 100), &[a]).unwrap());
    files.extend(settle(dir, &run(&with_first(base, 200), &[b]).unwrap()));
    let period = files[0].1;
    (files.into_iter().map(|f| f.0).collect(), period)
}

pub(super) fn named(s: u32) -> Option<kvik_log::entries::Definition> {
    Some(super::gauge(&format!("s/{:04}", 1000 - s)))
}

thread_local! {
    /// The directories `capped` made on this thread, removed when it ends.
    static DIRS: Dirs = const { Dirs(std::cell::RefCell::new(Vec::new())) };
}

struct Dirs(std::cell::RefCell<Vec<std::path::PathBuf>>);

impl std::ops::Deref for Dirs {
    type Target = std::cell::RefCell<Vec<std::path::PathBuf>>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        for d in self.0.get_mut().drain(..) {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

/// The bytes of an output's chunks.
fn output_chunk_bytes(o: &Output) -> u64 {
    let f = CompactedFile::open(std::fs::read(&o.path).unwrap(), &o.id, None).unwrap();
    let index = f.index().unwrap();
    index.iter().map(|e| u64::from(e.chunk_len)).sum()
}

/// The capped merge of `n` series at a cap of a `divisor`th of the uncapped current output, beside the uncapped one.
fn capped(tag: &str, n: u32, divisor: u64) -> (Vec<Output>, Vec<Output>, u64) {
    let dir = temp_dir(tag);
    DIRS.with(|d| d.borrow_mut().push(dir.clone()));
    let (sa, weeks) = (SetAside::new(vec![]), BTreeSet::new());
    let mut base = input(&dir, &sa, &weeks);
    base.registry = &named;
    let (files, period) = many_series(&dir, &base, n);
    let whole = merge(&with_first(&base, 900), &files, Level::Day, period).unwrap();
    let biggest = whole.iter().map(|o| o.len).max().unwrap();
    let cap = biggest / divisor;
    let parts = merge_capped(
        &with_first(&base, 950),
        &files,
        Level::Day,
        period,
        Some(cap),
    )
    .unwrap();
    (whole, parts, cap)
}

#[test]
fn a_merge_output_above_the_cap_is_split_into_parts_within_it_holding_the_same_rows() {
    let (whole, parts, cap) = capped("merge-cap", 24, 3);
    assert_eq!(classes(&parts), classes(&whole));
    assert!(parts.len() > whole.len(), "split: {} parts", parts.len());
    // Q-12867: the cap bounds the series' chunk bytes in the inputs, so an output is within it but for its index,
    // description and commit times.
    for o in &parts {
        let chunks = output_chunk_bytes(o);
        assert!(chunks <= cap, "a part of {chunks} chunk bytes above {cap}");
        assert_eq!(o.layout.run_count as usize, parts.len());
        assert!(
            o.layout.fact_count > 0 || o.layout.has_entries,
            "an empty part"
        );
    }
    let ids: Vec<u64> = parts.iter().map(|o| o.id.file_id).collect();
    assert_eq!(ids, (950..950 + parts.len() as u64).collect::<Vec<_>>());
}

#[test]
fn the_parts_of_a_split_output_carry_disjoint_name_ranges_in_name_order() {
    let (_, parts, _) = capped("merge-cap-ranges", 24, 3);
    // A revision part's range is that of its own series, inside its current part's.
    let mut ranges: Vec<(u32, u32)> = parts
        .iter()
        .filter(|o| o.layout.class == Class::Current)
        .map(|o| {
            let (a, b) = o
                .layout
                .name_range
                .clone()
                .expect("a part records its range");
            (a[2..].parse().unwrap(), b[2..].parse().unwrap())
        })
        .collect();
    ranges.dedup();
    for w in ranges.windows(2) {
        assert!(w[0].0 <= w[0].1 && w[0].1 < w[1].0, "{ranges:?}");
    }
    assert_eq!(ranges, [(976, 988), (989, 995), (996, 999)]);
}

#[test]
fn an_output_within_the_cap_is_not_split_and_records_no_name_range() {
    let (whole, parts, _) = capped("merge-cap-within", 24, 1);
    assert_eq!(parts.len(), whole.len());
    assert!(parts.iter().all(|o| o.layout.name_range.is_none()));
}

#[test]
fn a_single_series_above_the_cap_stays_one_file() {
    let (whole, parts, cap) = capped("merge-cap-one", 1, 4);
    assert_eq!(parts.len(), whole.len());
    assert!(parts.iter().any(|o| o.len > cap));
    assert!(parts.iter().all(|o| o.layout.name_range.is_none()));
}

#[test]
fn a_split_merge_is_deterministic() {
    let (_, a, _) = capped("merge-cap-det-a", 24, 3);
    let (_, b, _) = capped("merge-cap-det-b", 24, 3);
    let digests = |v: &[Output]| v.iter().map(|o| o.sha256).collect::<Vec<_>>();
    assert_eq!(digests(&a), digests(&b));
}

#[test]
fn the_entries_of_a_split_output_stay_in_its_first_part() {
    let (whole, parts, _) = capped("merge-cap-entries", 24, 3);
    assert_eq!(classes(&parts), classes(&whole));
    let with: Vec<_> = parts
        .iter()
        .filter(|o| o.layout.has_entries)
        .map(|o| o.layout.name_range.clone())
        .collect();
    assert_eq!(with.len(), 1, "{with:?}");
    assert_eq!(with[0].as_ref().unwrap().0, "s/0976");
    let labels = |v: &[Output]| {
        output_contents(v)
            .into_values()
            .flatten()
            .filter(|((item, _, _), _)| matches!(item, Item::Entry(e) if matches!(**e, Entry::Label(_))))
            .count()
    };
    assert_eq!((labels(&whole), labels(&parts)), (1, 1));
}

#[test]
fn a_merge_carries_label_changes_as_one_run_over_their_segments_does() {
    let label = |s, v| Item::Entry(Box::new(super::label_change(s, v)));
    let segs = vec![
        vec![batch(
            1,
            31 * DAY,
            vec![reading(1, 30 * DAY, 1), label(1, 0)],
        )],
        vec![batch(
            3,
            31 * DAY + 1_000,
            vec![label(2, 1), reading(2, 31 * DAY, 2)],
        )],
        vec![batch(5, 31 * DAY + 2_000, vec![label(1, 2)])],
    ];
    let held = merged_equals_one_run(&segs, &[Level::Hour, Level::Day]);
    let labels = held
        .values()
        .filter(|v| matches!(&v[0].0.0, Item::Entry(e) if matches!(**e, Entry::Label(_))))
        .count();
    assert_eq!(labels, 3);
}

#[test]
fn a_merge_of_files_made_before_a_restore_sets_aside_the_rows_past_the_end_and_reranks_the_key() {
    let t = 30 * DAY;
    let dir = temp_dir("merge-restored");
    let weeks = BTreeSet::new();
    let none = SetAside::new(vec![]);
    let before = input(&dir, &none, &weeks);
    let segs = [
        vec![batch(1, 31 * DAY, vec![reading(1, t, 1)])],
        vec![batch(
            2,
            31 * DAY + 1,
            vec![reading(1, t, 2), reading(2, t, 3)],
        )],
    ];
    let mut files = Vec::new();
    for (i, b) in segs.iter().enumerate() {
        let id = i as u64 + 1;
        let c = put_segment(&dir, 0, id, &segment_bytes(0, id, b));
        let outs = run(&with_first(&before, 100 * id), std::slice::from_ref(&c)).unwrap();
        files.extend(settle(&dir, &outs));
    }
    let sa = SetAside::new(vec![kvik_log::setaside::RestoredEnd {
        generation: 1,
        end: (0, 1),
    }]);
    let after = input(&dir, &sa, &weeks);
    let period = files[0].1;
    let fs: Vec<MergeInput> = files.into_iter().map(|f| f.0).collect();
    let got = classes(&merge(&with_first(&after, 10_000), &fs, Level::Hour, period).unwrap());
    for p in [(0, 2), (0, 3)] {
        assert_eq!(got[&p][0].1, Placed::SetAside, "{p:?}");
    }
    assert_eq!(got[&(0, 1)][0].1, Placed::Current);
    std::fs::remove_dir_all(&dir).unwrap();
}
