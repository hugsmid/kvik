//! X-2 of chunk track design 6.3: each precondition of 6.1, removed alone, makes `release_check` return `Held` naming it.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::FileClass;
use kvik_files::record::{Body, Publish, Record};
use kvik_files::release::{
    Evidence, Facts, Held, ReadBack, expected_positions, label_part_missing, open_log_loss,
};
use support::release::*;
use support::*;

#[test]
fn every_precondition_met_releases_the_lowest_segment() {
    assert_eq!(check(&case(), 1), Ok((0, 1)));
}

#[test]
fn a_segment_outside_the_compacted_prefix_or_unlisted_is_held_not_compacted() {
    assert_eq!(check(&case(), 3), Err(Held::NotCompacted));
    assert_eq!(check(&case(), 7), Err(Held::NotCompacted));
}

#[test]
fn a_damaged_holder_is_held_naming_it() {
    let mut k = case();
    k.damaged.insert(holder().file_ref());
    assert_eq!(check(&k, 1), Err(Held::HolderNotLive(holder().file_ref())));
}

#[test]
fn counts_not_conserved_are_held() {
    let mut k = case();
    k.expected = 21;
    assert_eq!(check(&k, 1), Err(Held::CountsNotConserved));
    k.expected = 19;
    assert_eq!(check(&k, 1), Err(Held::CountsNotConserved));
}

#[test]
fn an_incomplete_layout_is_held_naming_the_holder() {
    let mut k = case();
    let h = holder();
    let mut l = layout_of(&h);
    l.complete = false;
    let p = Publish {
        left_out: Vec::new(),
        published: vec![h.clone()],
        retired: vec![],
        layouts: vec![l],
    };
    k.c = Catalogue::replay(&[
        Record::new(
            1,
            0,
            DAY,
            Body::Sealed(vec![
                segment(1, 1, 10),
                segment(2, 11, 20),
                segment(3, 21, 30),
            ]),
        ),
        Record::new(2, 0, PUBLISHED_AT, Body::Publish(p)),
    ])
    .unwrap();
    assert_eq!(check(&k, 1), Err(Held::Incomplete(h.file_ref())));
}

#[test]
fn no_read_back_at_publish_is_held() {
    let mut k = case();
    k.evidence.at_publish.clear();
    assert_eq!(
        check(&k, 1),
        Err(Held::NoPublishReadBack(holder().file_ref()))
    );
}

#[test]
fn a_device_read_back_without_the_cache_drop_or_with_a_mismatch_licenses_nothing() {
    let mut k = case();
    device(&mut k).cache_dropped = false;
    assert_eq!(
        check(&k, 1),
        Err(Held::NoDeviceReadBack(holder().file_ref()))
    );
    let mut k = case();
    device(&mut k).matched = false;
    assert_eq!(
        check(&k, 1),
        Err(Held::NoDeviceReadBack(holder().file_ref()))
    );
}

#[test]
fn evidence_for_another_file_hash_counts_for_nothing() {
    let mut k = case();
    let rb = k.evidence.device.pop_first().unwrap().1;
    k.evidence.device.insert((holder().file_ref(), [7; 32]), rb);
    assert_eq!(
        check(&k, 1),
        Err(Held::NoDeviceReadBack(holder().file_ref()))
    );
}

#[test]
fn a_device_read_back_before_the_hold_end_licenses_nothing_and_one_at_it_does() {
    let hold_end = PUBLISHED_AT + 7 * DAY;
    let mut k = case();
    k.clocks.now = hold_end + DAY / 2;
    device(&mut k).started_at = hold_end - 1;
    assert_eq!(
        check(&k, 1),
        Err(Held::NoDeviceReadBack(holder().file_ref()))
    );
    device(&mut k).started_at = hold_end;
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn a_device_read_back_older_than_a_day_licenses_nothing_and_one_a_day_old_does() {
    let mut k = case();
    k.clocks.now = PUBLISHED_AT + 10 * DAY;
    device(&mut k).started_at = k.clocks.now - DAY - 1;
    assert_eq!(
        check(&k, 1),
        Err(Held::NoDeviceReadBack(holder().file_ref()))
    );
    device(&mut k).started_at = k.clocks.now - DAY;
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn an_unsynchronised_clock_is_held() {
    let mut k = case();
    k.clocks.synchronised = false;
    assert_eq!(check(&k, 1), Err(Held::Unsynchronised));
}

#[test]
fn the_hold_counts_from_the_holder_publish_not_the_old_commit() {
    let mut k = case();
    k.clocks.now = PUBLISHED_AT + 7 * DAY - 1;
    assert_eq!(check(&k, 1), Err(Held::Hold));
    let mut k = case();
    k.clocks.now = PUBLISHED_AT + 7 * DAY - 1;
    device(&mut k).started_at = PUBLISHED_AT + 7 * DAY;
    assert_eq!(check(&k, 1), Err(Held::Hold));
    let mut k = case();
    k.rules.release_after = None;
    assert_eq!(check(&k, 1), Err(Held::Hold));
}

#[test]
fn the_grace_hour_after_a_start_is_held() {
    let mut k = case();
    k.clocks.since_start = Duration::from_secs(3599);
    assert_eq!(check(&k, 1), Err(Held::Grace));
}

#[test]
fn a_local_lower_segment_or_the_highest_sealed_is_held_for_order() {
    let mut k = case();
    k.local.insert(0);
    assert_eq!(check(&k, 1), Err(Held::Order));
    let mut k = case();
    k.local = BTreeSet::from([1]);
    assert_eq!(check(&k, 1), Err(Held::Order));
}

#[test]
fn a_held_manifest_is_held() {
    let mut k = case();
    k.manifest_held = true;
    assert_eq!(check(&k, 1), Err(Held::Manifest));
}

#[test]
fn no_seed_or_a_short_seed_is_held() {
    let mut k = case();
    k.seed = None;
    assert_eq!(check(&k, 1), Err(Held::NoSeed));
    let mut k = case();
    k.seed = Some(9);
    assert_eq!(check(&k, 1), Err(Held::NoSeed));
}

#[test]
fn a_store_with_a_backup_is_held_until_its_regime_exists() {
    let mut k = case();
    k.backup = true;
    assert_eq!(check(&k, 1), Err(Held::BackupRegime));
}

#[test]
fn a_flagged_segment_is_held_for_its_label_part_and_an_unflagged_one_is_not() {
    let mut k = case();
    k.has_labels = true;
    assert_eq!(check(&k, 1), Err(Held::NoLabelPart));
    k.labels_through = Some(30);
    assert!(check(&k, 1).is_ok());
    let mut k = case();
    k.labels_through = None;
    assert!(check(&k, 1).is_ok());
}

#[test]
fn the_label_hold_needs_a_part_through_the_segment_and_always_holds_with_a_backup() {
    let (local, written_at) = (BTreeSet::new(), BTreeMap::new());
    let damaged = kvik_files::damage::Damaged::default();
    let facts = |has_labels, backup, labels_through| Facts {
        segment: (0, 1),
        last_commit: 0,
        local: &local,
        written_at: &written_at,
        expected_positions: 0,
        damaged: &damaged,
        manifest_held: false,
        open_loss: None,
        seed_through: None,
        backup,
        has_labels,
        labels_through,
    };
    assert!(label_part_missing(&facts(true, false, None), 10));
    assert!(label_part_missing(&facts(true, false, Some(9)), 10));
    assert!(!label_part_missing(&facts(true, false, Some(10)), 10));
    assert!(label_part_missing(&facts(true, true, Some(u64::MAX)), 10));
    assert!(!label_part_missing(&facts(false, true, None), 10));
    assert!(!label_part_missing(&facts(false, false, None), 10));
}

#[test]
fn a_merge_published_after_the_evidence_holds_the_segment_and_needs_its_own_evidence() {
    let mut k = case();
    let h = holder();
    let m = compacted(200, FileClass::Current, (1, 20), &[h.file_ref()]);
    let p = Publish {
        left_out: Vec::new(),
        published: vec![m.clone()],
        retired: vec![h],
        layouts: vec![layout_of(&m)],
    };
    k.c.apply(&Record::new(3, 0, PUBLISHED_AT + DAY, Body::Publish(p)))
        .unwrap();
    k.written_at.insert(3, PUBLISHED_AT + DAY);
    assert_eq!(check(&k, 1), Err(Held::NoPublishReadBack(m.file_ref())));
}

#[test]
fn a_segment_named_by_a_residence_record_and_still_present_holds_the_next_one() {
    let mut k = case();
    let v = kvik_files::residence::Residence {
        segments: vec![segment(1, 1, 10)],
        residence: kvik_files::residence::RELEASED_NO_COPY,
    };
    k.c.apply(&Record::new(3, 0, PUBLISHED_AT, v.to_body()))
        .unwrap();
    assert!(k.c.released().contains_key(&seg_ref(1)));
    assert_eq!(check(&k, 2), Err(Held::Order));
}

/// Publishes `d` at epoch 3 with its read-back at publish and a fresh device read-back.
fn publish_more(k: &mut Case, d: &kvik_files::desc::FileDescription) {
    let p = Publish {
        left_out: Vec::new(),
        published: vec![d.clone()],
        retired: vec![],
        layouts: vec![layout_of(d)],
    };
    k.c.apply(&Record::new(3, 0, PUBLISHED_AT, Body::Publish(p)))
        .unwrap();
    k.written_at.insert(3, PUBLISHED_AT);
}

#[test]
fn inside_its_hold_a_segment_with_no_device_read_back_is_held_for_the_hold() {
    let mut k = case();
    k.evidence.device.clear();
    k.clocks.now = PUBLISHED_AT + DAY;
    assert_eq!(check(&k, 1), Err(Held::Hold));
}

#[test]
fn a_live_compacted_file_outside_the_segments_range_does_not_hold_it() {
    let mut k = case();
    let other = compacted(300, FileClass::Current, (21, 30), &[seg_ref(3)]);
    publish_more(&mut k, &other);
    k.expected = 30;
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn a_segment_past_c_g_that_a_holder_meets_is_held_not_compacted() {
    let mut k = case();
    let part = compacted(300, FileClass::Current, (21, 25), &[]);
    publish_more(&mut k, &part);
    k.expected = 25;
    k.local.insert(4);
    assert_eq!(check(&k, 3), Err(Held::NotCompacted));
}

#[test]
fn a_segment_of_another_generation_with_the_same_file_id_is_held_not_compacted() {
    assert_eq!(check_in(&case(), 1, 1), Err(Held::NotCompacted));
}

#[test]
fn released_exactly_at_the_hold_end_with_the_read_back_at_the_same_instant() {
    let mut k = case();
    let hold_end = PUBLISHED_AT + 7 * DAY;
    k.clocks.now = hold_end;
    device(&mut k).started_at = hold_end;
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn released_once_the_monotonic_clock_reaches_the_grace_hour_exactly() {
    let mut k = case();
    k.clocks.since_start = k.rules.grace;
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn a_device_read_back_stamped_after_now_licenses_nothing() {
    let mut k = case();
    device(&mut k).started_at = k.clocks.now + DAY;
    assert_eq!(
        check(&k, 1),
        Err(Held::NoDeviceReadBack(holder().file_ref()))
    );
}

#[test]
fn a_segment_not_present_locally_is_held_for_order() {
    let mut k = case();
    k.local.remove(&1);
    assert_eq!(check(&k, 1), Err(Held::Order));
}

#[test]
fn rule_5_counts_only_the_segments_generation() {
    let mut k = case();
    let mut other = compacted(400, FileClass::Current, (1, 5), &[]);
    other.generation = 1;
    other.range = Some(((1, 1), (1, 5)));
    publish_more(&mut k, &other);
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn a_segment_whose_holders_are_all_retired_with_nothing_live_is_held_not_compacted() {
    let mut k = case();
    let retire = Publish {
        left_out: Vec::new(),
        published: vec![],
        retired: vec![holder()],
        layouts: vec![],
    };
    k.c.apply(&Record::new(3, 0, PUBLISHED_AT, Body::Publish(retire)))
        .unwrap();
    k.expected = 0;
    k.evidence = Evidence::default();
    assert_eq!(check(&k, 1), Err(Held::NotCompacted));
}

#[test]
fn a_segment_named_as_input_by_a_live_file_whose_range_misses_it_is_held_not_compacted() {
    let segs = vec![segment(1, 1, 10), segment(2, 11, 20), segment(3, 21, 30)];
    let off = compacted(101, FileClass::Current, (21, 30), &[seg_ref(1), seg_ref(2)]);
    let publish = Publish {
        left_out: Vec::new(),
        published: vec![off.clone()],
        retired: vec![],
        layouts: vec![layout_of(&off)],
    };
    let mut k = case();
    k.c = Catalogue::replay(&[
        Record::new(1, 0, DAY, Body::Sealed(segs)),
        Record::new(2, 0, PUBLISHED_AT, Body::Publish(publish)),
    ])
    .unwrap();
    k.evidence = Evidence::default();
    assert_eq!(check(&k, 1), Err(Held::NotCompacted));
}

#[test]
fn a_segment_of_another_generation_sharing_a_file_id_is_held_even_where_that_generation_is_compacted()
 {
    let mut k = case();
    let mut seg = segment(5, 1, 50);
    seg.generation = 1;
    seg.range = Some(((1, 1), (1, 50)));
    k.c.apply(&Record::new(3, 0, PUBLISHED_AT, Body::Sealed(vec![seg])))
        .unwrap();
    let mut out = compacted(105, FileClass::Current, (1, 50), &[seg_ref(5)]);
    out.generation = 1;
    out.range = Some(((1, 1), (1, 50)));
    let p = Publish {
        left_out: Vec::new(),
        published: vec![out.clone()],
        retired: vec![],
        layouts: vec![layout_of(&out)],
    };
    k.c.apply(&Record::new(4, 0, PUBLISHED_AT, Body::Publish(p)))
        .unwrap();
    assert_eq!(check_in(&k, 1, 1), Err(Held::NotCompacted));
}

#[test]
fn each_of_two_live_holders_needs_its_own_device_read_back() {
    for id in [90, 300] {
        let mut k = case();
        let other = compacted(id, FileClass::Current, (1, 5), &[seg_ref(1)]);
        publish_more(&mut k, &other);
        k.expected = 25;
        let key = (other.file_ref(), other.hash);
        k.evidence.at_publish.insert(key);
        let fresh = *device(&mut k);
        k.evidence.device.insert(key, fresh);
        assert_eq!(check(&k, 1), Ok((0, 1)));
        k.evidence.device.remove(&key);
        assert_eq!(check(&k, 1), Err(Held::NoDeviceReadBack(other.file_ref())));
    }
}

#[test]
fn a_segment_under_a_retired_lost_file_with_no_live_holder_is_released() {
    let k = lost_case(PUBLISHED_AT, true);
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn a_segment_with_no_holder_and_no_lost_file_is_not_compacted() {
    let k = lost_case(PUBLISHED_AT, true);
    assert_eq!(check(&k, 3), Err(Held::NotCompacted));
}

#[test]
fn a_lost_file_still_live_holds_its_segments() {
    let mut k = lost_case(PUBLISHED_AT, false);
    k.damaged.insert(holder().file_ref());
    assert_eq!(check(&k, 1), Err(Held::HolderNotLive(holder().file_ref())));
    k.damaged.clear();
    k.expected = 0;
    assert_eq!(check(&k, 1), Err(Held::CountsNotConserved));
}

#[test]
fn a_retired_lost_file_needs_counts_conserved() {
    let mut k = lost_case(PUBLISHED_AT, true);
    k.expected = 20;
    assert_eq!(check(&k, 1), Err(Held::CountsNotConserved));
}

#[test]
fn an_abandoned_segment_is_held_for_release_after_from_the_loss_record() {
    let mut k = lost_case(LOST_AT, true);
    assert_eq!(check(&k, 1), Err(Held::Hold));
    k.clocks.now = LOST_AT + 7 * DAY - 1;
    assert_eq!(check(&k, 1), Err(Held::Hold));
    k.clocks.now = LOST_AT + 7 * DAY;
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn a_loss_record_with_no_known_time_holds_the_segment() {
    let mut k = lost_case(PUBLISHED_AT, true);
    k.written_at.remove(&3);
    assert_eq!(check(&k, 1), Err(Held::Hold));
    k.clocks.synchronised = false;
    assert_eq!(check(&k, 1), Err(Held::Unsynchronised));
}

#[test]
fn two_lost_files_meeting_one_segment_hold_it_from_the_later_record() {
    let mut k = case();
    let other = compacted(101, FileClass::Current, (21, 30), &[seg_ref(3)]);
    let wide = compacted(102, FileClass::Current, (1, 30), &[]);
    let p = Publish {
        left_out: Vec::new(),
        layouts: vec![layout_of(&other), layout_of(&wide)],
        published: vec![other.clone(), wide.clone()],
        retired: vec![],
    };
    k.c.apply(&Record::new(3, 0, PUBLISHED_AT, Body::Publish(p)))
        .unwrap();
    for (epoch, d) in [(4, &holder()), (5, &wide)] {
        let at = if epoch == 4 { PUBLISHED_AT } else { LOST_AT };
        k.c.apply(&Record::new(epoch, 0, at, Body::LostRange(file_lost(d))))
            .unwrap();
        k.written_at.insert(epoch, at);
    }
    let r = Publish {
        retired: vec![holder(), wide],
        ..Publish::default()
    };
    k.c.apply(&Record::new(6, 0, LOST_AT, Body::Publish(r)))
        .unwrap();
    k.written_at.insert(3, PUBLISHED_AT);
    k.evidence = Evidence::default();
    k.expected =
        k.c.layout(other.file_ref())
            .unwrap()
            .positions
            .iter()
            .map(|(_, n)| *n)
            .sum();
    k.clocks.now = LOST_AT + 7 * DAY - 1;
    assert_eq!(check(&k, 1), Err(Held::Hold));
    k.clocks.now = LOST_AT + 7 * DAY;
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

/// A retired, file-scoped-lost holder of segments 1 to 3 whose own range stops at 20, so segment 3 lies outside it.
fn short_lost_holder() -> kvik_files::desc::FileDescription {
    compacted(
        100,
        FileClass::Current,
        (1, 20),
        &[seg_ref(1), seg_ref(2), seg_ref(3)],
    )
}

#[test]
fn a_retired_lost_file_whose_record_misses_the_segment_is_no_holder_for_it() {
    let mut k = case();
    k.c = Catalogue::replay(&[
        Record::new(
            1,
            0,
            DAY,
            Body::Sealed(vec![
                segment(1, 1, 10),
                segment(2, 11, 20),
                segment(3, 21, 30),
            ]),
        ),
        Record::new(
            2,
            0,
            PUBLISHED_AT,
            Body::Publish(Publish {
                left_out: Vec::new(),
                published: vec![short_lost_holder()],
                retired: vec![],
                layouts: vec![layout_of(&short_lost_holder())],
            }),
        ),
        Record::new(
            3,
            0,
            PUBLISHED_AT,
            Body::LostRange(file_lost(&short_lost_holder())),
        ),
        Record::new(
            4,
            0,
            PUBLISHED_AT,
            Body::Publish(Publish {
                retired: vec![short_lost_holder()],
                ..Publish::default()
            }),
        ),
    ])
    .unwrap();
    k.written_at.extend([(3, PUBLISHED_AT), (4, PUBLISHED_AT)]);
    k.evidence = Evidence::default();
    k.expected = 0;
    k.local = BTreeSet::from([3, 4]);
    assert_eq!(check(&k, 3), Err(Held::NotCompacted));
}

#[test]
fn a_retired_lost_file_whose_record_misses_the_segment_does_not_move_its_hold() {
    let mut k = case();
    let other = compacted(300, FileClass::Current, (21, 30), &[seg_ref(3)]);
    k.c = Catalogue::replay(&[
        Record::new(
            1,
            0,
            DAY,
            Body::Sealed(vec![
                segment(1, 1, 10),
                segment(2, 11, 20),
                segment(3, 21, 30),
            ]),
        ),
        Record::new(
            2,
            0,
            PUBLISHED_AT,
            Body::Publish(Publish {
                left_out: Vec::new(),
                published: vec![short_lost_holder(), other.clone()],
                retired: vec![],
                layouts: vec![layout_of(&short_lost_holder()), layout_of(&other)],
            }),
        ),
        Record::new(
            3,
            0,
            LOST_AT,
            Body::LostRange(file_lost(&short_lost_holder())),
        ),
        Record::new(
            4,
            0,
            LOST_AT,
            Body::Publish(Publish {
                retired: vec![short_lost_holder()],
                ..Publish::default()
            }),
        ),
    ])
    .unwrap();
    k.written_at = BTreeMap::from([(2, PUBLISHED_AT), (3, LOST_AT), (4, LOST_AT)]);
    let key = (other.file_ref(), other.hash);
    k.evidence = Evidence::default();
    k.evidence.at_publish.insert(key);
    k.evidence.device.insert(
        key,
        ReadBack {
            started_at: k.clocks.now - DAY / 2,
            cache_dropped: true,
            matched: true,
        },
    );
    k.expected =
        k.c.layout(other.file_ref())
            .unwrap()
            .positions
            .iter()
            .map(|(_, n)| *n)
            .sum();
    k.local = BTreeSet::from([3, 4]);
    assert_eq!(check(&k, 3), Ok((0, 3)));
}

#[test]
fn a_file_named_lost_under_two_identities_has_its_earliest_record_epoch() {
    let mut k = lost_case(PUBLISHED_AT, true);
    let mut again = file_lost(&holder());
    again.identity = (0, 7);
    k.c.apply(&Record::new(5, 0, LOST_AT, Body::LostRange(again)))
        .unwrap();
    assert_eq!(k.c.lost_file_epoch(holder().file_ref()), Some(3));
}

#[test]
fn a_lost_file_still_live_does_not_move_the_hold_of_its_range() {
    let k = lost_case(LOST_AT, false);
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn a_file_scoped_loss_is_not_a_log_loss() {
    let mut k = lost_case(LOST_AT, false);
    let seg1 = ((0, 1), (0, 10));
    let seg2 = ((0, 11), (0, 20));
    assert!(open_log_loss(&k.c, 1, seg1).is_none());
    k.c.apply(&Record::new(
        4,
        0,
        LOST_AT,
        Body::LostRange(kvik_log::manifest::LostRange {
            file_id: 2,
            ..lost(11, 11, 20, kvik_log::manifest::LossCause::Corruption, false)
        }),
    ))
    .unwrap();
    assert_eq!(open_log_loss(&k.c, 2, seg2), Some((0, 11)));
    assert!(open_log_loss(&k.c, 1, seg1).is_none());
}

#[test]
fn expected_positions_leave_out_lost_ranges_and_lost_files() {
    let mut k = case();
    assert_eq!(expected_positions(&k.c, 0), 20);
    assert_eq!(expected_positions(&k.c, 1), 0);
    k.c.apply(&Record::new(
        3,
        0,
        LOST_AT,
        Body::LostRange(lost(
            11,
            11,
            20,
            kvik_log::manifest::LossCause::Corruption,
            false,
        )),
    ))
    .unwrap();
    // A log-scoped loss is held on by `open_log_loss`, not taken from the count.
    assert_eq!(expected_positions(&k.c, 0), 20);
    let partial = kvik_log::manifest::LostRange {
        positions: Some(5),
        ..file_lost(&holder())
    };
    k.c.apply(&Record::new(4, 0, LOST_AT, Body::LostRange(partial)))
        .unwrap();
    assert_eq!(expected_positions(&k.c, 0), 15);
}
