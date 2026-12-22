//! §10 invariant 29: the tier rules move files to cold only, so no fill level
//! and no bucket state takes a fact off the local tiers.

use std::collections::BTreeSet;

use kvik_model::engine::{Config, FileClass, FileId, Locality, ManifestOp, Model, Tier};
use kvik_model::registry::{RetentionClass, SeriesOptions};
use kvik_model::types::{DAY, HOUR, Kind, Position, Reading, SECOND, SeriesId, ValueType};
use proptest::prelude::*;
use proptest::sample::Index;

use crate::chunked_model;
use crate::common::*;

/// What the bucket holds and whether it answers.
#[derive(Clone, Copy, Debug)]
enum Bucket {
    Empty,
    /// Every sealed file uploaded.
    Full,
    Unreachable,
    /// Every uploaded object lost.
    Lost,
}

#[derive(Clone, Debug)]
enum TierOp {
    /// `n` readings from key `key` on; a key written twice makes a revision.
    Put {
        series: usize,
        key: i64,
        n: i64,
        value: i32,
    },
    Seal,
    Compact,
    Merge,
    CopyAll,
    CopyOne(Index),
    Advance(i64),
    /// Other files on the hot disk, in per cent of it.
    Fill(u64),
    Bucket(Bucket),
    CheckBucket,
    Housekeeping,
    Restart,
}

fn arb_tier_op() -> impl Strategy<Value = TierOp> {
    prop_oneof![
        8 => (0usize..3, 0i64..4, 1i64..4, 0i32..4)
            .prop_map(|(series, key, n, value)| TierOp::Put { series, key, n, value }),
        3 => Just(TierOp::Seal),
        3 => Just(TierOp::Compact),
        1 => Just(TierOp::Merge),
        1 => Just(TierOp::CopyAll),
        2 => any::<Index>().prop_map(TierOp::CopyOne),
        2 => prop_oneof![Just(2 * HOUR), Just(8 * DAY), Just(31 * DAY), Just(91 * DAY)]
            .prop_map(TierOp::Advance),
        3 => prop_oneof![1 => Just(0u64), 3 => 1u64..=120].prop_map(TierOp::Fill),
        3 => prop_oneof![
            1 => Just(Bucket::Empty), 3 => Just(Bucket::Full),
            1 => Just(Bucket::Unreachable), 1 => Just(Bucket::Lost),
        ]
        .prop_map(TierOp::Bucket),
        1 => Just(TierOp::CheckBucket),
        5 => Just(TierOp::Housekeeping),
        1 => Just(TierOp::Restart),
    ]
}

/// A long-term series, a diagnostic one, and one whose revisions never age.
fn tier_machine() -> (Model, [SeriesId; 3]) {
    let cfg = Config {
        disk_bytes: 64 * 100,
        low_mark: 0,
        critical_mark: 0,
        merge_threshold: 1,
        ..Config::default()
    };
    let mut m = Model::new(cfg, vec![], T0 + HOUR);
    let ids = [NAMES[0], NAMES[1], NAMES[2]].map(|name| {
        m.define_with(
            name,
            Kind::Gauge,
            ValueType::Number,
            "1",
            10 * SECOND,
            SeriesOptions::expected(SECOND),
        )
        .unwrap()
    });
    m.set_retention(ids[1], RetentionClass::diagnostic())
        .unwrap();
    m.config.revision_age.insert(ids[2], None);
    (m, ids)
}

fn apply_tier(m: &mut Model, ids: [SeriesId; 3], op: &TierOp) {
    match op {
        TierOp::Put {
            series,
            key,
            n,
            value,
        } => {
            let rs = (0..*n)
                .map(|i| Reading::num(ids[*series], T0 + (key + i) * SECOND, f64::from(*value)))
                .collect();
            m.ingest(rs).unwrap();
        }
        TierOp::Seal => m.seal_active(),
        TierOp::Compact => {
            m.compact(None).unwrap();
        }
        TierOp::Merge => {
            m.merge_chunks(None).unwrap();
        }
        TierOp::CopyAll => copy_sealed_to_cold(m),
        TierOp::CopyOne(i) => {
            let hot = m.disk.hot.iter().copied();
            let sealed: Vec<FileId> = hot.filter(|f| m.disk.files[f].sealed).collect();
            if !sealed.is_empty() {
                m.copy_to_cold(*i.get(&sealed));
            }
        }
        TierOp::Advance(d) => m.advance(*d),
        TierOp::Fill(pct) => m.disk.other_bytes = m.config.disk_bytes * pct / 100,
        TierOp::Bucket(state) => {
            m.disk.bucket.reachable = !matches!(state, Bucket::Unreachable);
            match state {
                Bucket::Empty => m.disk.bucket.objects.clear(),
                Bucket::Full => {
                    m.disk.bucket.missing.clear();
                    m.upload();
                }
                Bucket::Unreachable => {}
                Bucket::Lost => {
                    let all: Vec<FileId> = m.disk.bucket.objects.keys().copied().collect();
                    m.disk.bucket.missing.extend(all);
                }
            }
        }
        TierOp::CheckBucket => {
            m.check_bucket().unwrap();
        }
        TierOp::Housekeeping => {
            m.housekeeping().unwrap();
        }
        TierOp::Restart => {
            m.crash();
            m.restart();
        }
    }
}

/// Positions of the published files on hot or cold, taken from the tiers'
/// contents and not from the model's own locality.
fn on_local_tiers(m: &Model) -> BTreeSet<Position> {
    m.disk
        .published()
        .iter()
        .filter(|f| m.disk.hot.contains(f) || m.disk.cold.contains(f))
        .flat_map(|f| m.disk.files[f].entries().map(|e| e.position))
        .collect()
}

fn moved_to(m: &Model) -> Vec<Tier> {
    m.disk
        .manifest
        .iter()
        .filter_map(|r| match &r.op {
            ManifestOp::Publish { moved, .. } => Some(moved.iter().map(|x| x.to)),
            _ => None,
        })
        .flatten()
        .collect()
}

proptest! {
    /// §10 invariant 29, over fill from 0 to past full and a bucket that is
    /// empty, full, unreachable or has lost its objects.
    #[test]
    fn s8_no_fill_level_and_no_bucket_state_moves_a_fact_off_the_local_tiers(
        ops in proptest::collection::vec(arb_tier_op(), 1..80),
    ) {
        let (mut m, ids) = tier_machine();
        let mut local = on_local_tiers(&m);
        for op in &ops {
            apply_tier(&mut m, ids, op);
            let now = on_local_tiers(&m);
            prop_assert!(local.is_subset(&now), "{:?} took {:?} off", op, local.difference(&now).collect::<Vec<_>>());
            prop_assert!(moved_to(&m).iter().all(|to| *to == Tier::Cold), "{:?}", op);
            local = now;
        }
        prop_assert!(m.losses().is_empty());
    }
}

/// Guards the rule test: its histories reach each reason to move, and the
/// states in which only the missing cold copy keeps a file on hot.
#[test]
fn s8_local_tiers_generator_coverage() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;
    let mut runner = TestRunner::deterministic();
    let strat = proptest::collection::vec(arb_tier_op(), 60..80);
    let (mut held, mut age, mut retention, mut fill, mut lost) = (0, 0, 0, 0, 0);
    for _ in 0..200 {
        let ops = strat.new_tree(&mut runner).unwrap().current();
        let (mut m, ids) = tier_machine();
        for op in &ops {
            let before = m.clone();
            apply_tier(&mut m, ids, op);
            lost += usize::from(!m.disk.bucket.missing.is_empty());
            if !matches!(op, TierOp::Housekeeping) {
                continue;
            }
            let limit = m.config.disk_bytes / 100 * m.config.fill_threshold_pct;
            let over = |x: &Model| x.disk.used_bytes(x.config.entry_bytes) > limit;
            let sealed: Vec<FileId> = m
                .disk
                .published()
                .into_iter()
                .filter(|f| m.disk.files[f].sealed)
                .collect();
            held += usize::from(
                over(&m)
                    && !sealed.is_empty()
                    && sealed
                        .iter()
                        .all(|f| m.disk.in_bucket(*f) && !m.disk.cold.contains(f)),
            );
            let old = |f: &FileId| {
                m.disk.files[f]
                    .sealed_at
                    .is_some_and(|s| m.now - s >= m.config.eviction_age)
            };
            for f in m.disk.published() {
                if !before.disk.hot.contains(&f) || m.disk.hot.contains(&f) {
                    continue;
                }
                match (m.disk.files[&f].class, old(&f)) {
                    (FileClass::Segment, true) => age += 1,
                    (FileClass::Segment, false) => fill += 1,
                    (_, false) if !over(&before) => retention += 1,
                    _ => {}
                }
            }
        }
    }
    eprintln!("held {held} age {age} retention {retention} fill {fill} lost {lost}");
    assert!(held > 10 && age > 50 && retention > 20 && fill > 50 && lost > 200);
}

/// §8: uploaded or not, a file without a cold copy stays on hot at any age,
/// past its retention period and on a full disk.
#[test]
fn s8_without_a_cold_copy_nothing_moves_at_any_age_or_fill() {
    let (mut m, ids) = tier_machine();
    for s in ids {
        for v in [1.0, 2.0] {
            m.ingest(vec![Reading::num(s, T0, v)]).unwrap();
        }
    }
    m.seal_active();
    m.compact(None).unwrap();
    let hot = m.disk.hot.clone();
    for uploaded in [false, true] {
        if uploaded {
            assert!(m.upload() > 0);
        }
        for pct in [0, 70, 100, 150] {
            m.disk.other_bytes = m.config.disk_bytes * pct / 100;
            m.advance(200 * DAY);
            assert!(m.housekeeping().unwrap().is_empty(), "{pct} %");
        }
    }
    assert_eq!(m.disk.hot, hot);
    assert!(moved_to(&m).is_empty());
}

/// §10 invariant 29: "A cold tier that is unavailable still holds its files."
#[test]
fn s8_a_cold_tier_that_is_away_makes_its_files_not_local_and_loses_nothing() {
    let (mut m, ids) = tier_machine();
    m.ingest(vec![Reading::num(ids[0], T0, 1.0)]).unwrap();
    m.seal_active();
    m.compact(None).unwrap();
    m.advance(91 * DAY);
    copy_sealed_to_cold(&mut m);
    let moved = m.housekeeping().unwrap();
    assert_eq!(moved.len(), 1);
    let segment = moved[0];
    m.disk.other_bytes = m.config.disk_bytes;
    m.ingest(vec![Reading::num(ids[0], T0 + SECOND, 2.0)])
        .unwrap();
    m.seal_active();
    let fresh = *m.disk.hot.iter().next_back().unwrap();
    let (facts, held) = (durable(&m), on_local_tiers(&m));
    assert!(m.disk.is_local(segment) && !m.disk.any_detail_off_machine());

    m.set_cold_away(true);
    assert!(!m.disk.is_local(segment) && m.disk.any_detail_off_machine());
    assert_eq!(m.disk.locality(segment), Locality::Remote);
    assert!(m.disk.verified_elsewhere(segment));
    assert!(!m.disk.upload_queue().contains(&segment));
    m.copy_to_cold(fresh);
    assert!(!m.disk.cold.contains(&fresh));
    assert!(
        m.housekeeping().unwrap().is_empty(),
        "files copied before it went away stay on hot"
    );
    m.crash();
    m.restart();
    assert!(m.losses().is_empty());

    m.set_cold_away(false);
    assert!(m.disk.is_local(segment) && !m.disk.any_detail_off_machine());
    assert_eq!(durable(&m), facts);
    assert!(held.is_subset(&on_local_tiers(&m)));
    assert!(!m.housekeeping().unwrap().is_empty());
}

/// A cold tier that is away repairs nothing and is no evidence of a loss: the
/// damaged file waits, and is swapped in once cold is back.
#[test]
fn s8_a_damaged_file_waits_for_the_cold_copy_that_is_away() {
    let (mut m, ids) = tier_machine();
    let p = m.ingest(vec![Reading::num(ids[0], T0, 1.0)]).unwrap();
    m.seal_active();
    copy_sealed_to_cold(&mut m);
    let segment = *m.disk.cold.iter().next().unwrap();
    let facts = durable(&m);
    m.set_cold_away(true);
    m.corrupt_hot(segment);
    assert_eq!(m.scrub(), vec![segment]);
    assert!(!m.restore_file(segment));
    assert!(m.losses().is_empty());
    m.set_cold_away(false);
    assert!(m.restore_file(segment));
    assert_eq!(durable(&m), facts);
    assert!(m.disk.is_local(segment) && facts.contains_key(&p.positions[0]));
}

/// Enough bucket checks over enough time to judge a missing object.
fn check_often(m: &mut Model) -> Vec<FileId> {
    (0..4)
        .flat_map(|_| {
            m.advance(HOUR);
            m.check_bucket().unwrap()
        })
        .collect()
}

/// §8 Lost in the bucket: an object whose only other copy is on a cold tier
/// that is away is not judged, and is uploaded again once cold is back.
#[test]
fn s8_an_object_lost_while_cold_is_away_is_judged_once_it_is_back() {
    let (mut m, ids) = tier_machine();
    m.ingest(vec![Reading::num(ids[0], T0, 1.0)]).unwrap();
    m.seal_active();
    m.upload();
    m.advance(91 * DAY);
    let moved = move_to_cold_and_take_it_away(&mut m);
    assert_eq!(moved.len(), 1);
    m.lose_object(moved[0]);
    assert!(check_often(&mut m).is_empty());
    m.set_cold_away(false);
    assert_eq!(check_often(&mut m), moved);
    assert!(m.losses().is_empty() && m.disk.in_bucket(moved[0]));
}

/// Q-12800: a cold tier that is away holds back only the files it has a copy
/// of and hot does not; a readable hot copy goes up again at once.
#[test]
fn s8_an_object_lost_while_cold_is_away_is_judged_if_hot_still_has_the_file() {
    let (mut m, ids) = tier_machine();
    m.ingest(vec![Reading::num(ids[0], T0, 1.0)]).unwrap();
    m.seal_active();
    m.upload();
    copy_sealed_to_cold(&mut m);
    let segment = *m.disk.cold.iter().next().unwrap();
    m.set_cold_away(true);
    m.lose_object(segment);
    assert_eq!(m.disk.locality(segment), Locality::Hot);
    assert_eq!(check_often(&mut m), vec![segment]);
    assert!(m.losses().is_empty() && m.disk.in_bucket(segment));
}

/// Q-12800: a file cold never held is judged and its loss recorded, cold away
/// or not.
#[test]
fn s8_an_object_cold_never_held_is_judged_lost_while_cold_is_away() {
    let (mut m, ids) = tier_machine();
    m.ingest(vec![Reading::num(ids[0], T0, 1.0)]).unwrap();
    m.seal_active();
    m.upload();
    let segment = *m.disk.hot.iter().next().unwrap();
    m.corrupt_hot(segment);
    assert_eq!(m.scrub(), vec![segment]);
    m.set_cold_away(true);
    m.lose_object(segment);
    assert_eq!(check_often(&mut m), vec![segment]);
    assert!(!m.losses().is_empty());
}

/// Q-12800, §7: a retired file stays on hot while the only other copy, its own
/// or its replacement's, is on a cold tier that is away.
#[test]
fn s7_retired_files_stay_on_hot_while_their_cold_copies_are_away() {
    for uploaded in [None, Some(true), Some(false)] {
        let (mut m, _, chunks) = chunked_model(5);
        let old = m.open_reader();
        m.merge_chunks(None).unwrap();
        copy_sealed_to_cold(&mut m);
        let retired: BTreeSet<FileId> = m.disk.retired().into_keys().collect();
        assert!(chunks.iter().all(|f| retired.contains(f)));
        if let Some(retired_only) = uploaded {
            m.upload();
            let lost: Vec<FileId> = m.disk.bucket.objects.keys().copied().collect();
            for f in lost {
                if retired.contains(&f) != retired_only {
                    m.lose_object(f);
                }
            }
        }
        let before = m.read(&old).unwrap();
        m.set_cold_away(true);
        m.advance(HOUR);
        m.housekeeping().unwrap();
        assert!(
            chunks.iter().all(|f| m.disk.hot.contains(f)),
            "{uploaded:?}"
        );
        assert_eq!(m.read(&old).unwrap(), before);

        m.set_cold_away(false);
        m.housekeeping().unwrap();
        assert!(chunks.iter().all(|f| !m.disk.hot.contains(f)));
    }
}

/// Q-12800: a cold tier that is away gives up no copy; a retired file's goes
/// once cold is back.
#[test]
fn s7_a_retired_files_cold_copy_is_removed_only_once_cold_is_back() {
    let (mut m, _, chunks) = chunked_model(5);
    m.merge_chunks(None).unwrap();
    copy_sealed_to_cold(&mut m);
    m.upload();
    m.set_cold_away(true);
    m.advance(HOUR);
    m.housekeeping().unwrap();
    for f in &chunks {
        assert!(!m.disk.hot.contains(f) && m.disk.cold.contains(f));
    }
    m.set_cold_away(false);
    m.housekeeping().unwrap();
    assert!(chunks.iter().all(|f| !m.disk.cold.contains(f)));
}
