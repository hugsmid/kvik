//! G-5 (chunk track design 7.1 C4c1): each precondition of removing a retired file, in both branches.

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kvik_files::catalogue::Catalogue;
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileClass, FileDescription, FileRef};
use kvik_files::record::{Body, Publish, Record};
use kvik_files::release::{Backup, Clocks, Evidence, ReadBack, Rules};
use kvik_files::residence::{RELEASED_NO_COPY, Residence};
use kvik_files::retire::{Facts, Kept, holders, left_local_log, retire_check};
use support::*;

const DAY: i64 = 86_400_000_000_000;
const WEEK: Duration = Duration::from_secs(7 * 86_400);
const MERGED_AT: i64 = 10 * DAY;

struct Case {
    records: Vec<Record>,
    local: BTreeSet<FileRef>,
    written_at: BTreeMap<u64, i64>,
    damaged: BTreeSet<FileRef>,
    leases_clear: bool,
    irreversible: bool,
    evidence: Evidence,
    clocks: Clocks,
    rules: Rules,
    backup: Option<Backup>,
}

fn publish(published: Vec<FileDescription>, retired: Vec<FileDescription>) -> Body {
    Body::Publish(Publish {
        left_out: Vec::new(),
        layouts: published.iter().map(layout_of).collect(),
        published,
        retired,
    })
}

fn l0() -> FileDescription {
    compacted(100, FileClass::Current, (1, 20), &[seg_ref(1), seg_ref(2)])
}

fn hour() -> FileDescription {
    compacted(200, FileClass::Current, (1, 20), &[comp_ref(100)])
}

fn read_back(started_at: i64) -> ReadBack {
    ReadBack {
        started_at,
        cache_dropped: true,
        matched: true,
    }
}

/// Segments 1 and 2 compacted into file 100, merged into file 200 at epoch 3; every precondition met for 100.
fn case() -> Case {
    let records = vec![
        Record::new(
            1,
            0,
            DAY,
            Body::Sealed(vec![segment(1, 1, 10), segment(2, 11, 20)]),
        ),
        Record::new(2, 0, 2 * DAY, publish(vec![l0()], vec![])),
        Record::new(3, 0, MERGED_AT, publish(vec![hour()], vec![l0()])),
    ];
    let mut evidence = Evidence::default();
    evidence
        .device
        .insert((hour().file_ref(), hour().hash), read_back(MERGED_AT + 1));
    Case {
        records,
        local: BTreeSet::from([seg_ref(1), seg_ref(2)]),
        written_at: BTreeMap::from([(2, 2 * DAY), (3, MERGED_AT)]),
        damaged: BTreeSet::new(),
        leases_clear: true,
        irreversible: true,
        evidence,
        clocks: Clocks {
            now: MERGED_AT + DAY,
            synchronised: true,
            since_start: Duration::from_secs(3600),
        },
        rules: Rules {
            release_after: Some(WEEK),
            grace: Duration::from_secs(3600),
        },
        backup: None,
    }
}

fn check(k: &Case, file: FileRef) -> Result<FileRef, Kept> {
    let c = Catalogue::replay(&k.records).unwrap();
    let f = Facts {
        local: &k.local,
        written_at: &k.written_at,
        damaged: &Damaged::of(k.damaged.iter().copied(), &c),
        leases_clear: k.leases_clear,
        irreversible: k.irreversible,
        backup: k.backup,
    };
    retire_check(&c, file, &f, &k.evidence, k.clocks, k.rules).map(|r| r.file())
}

fn device(k: &mut Case) -> &mut ReadBack {
    k.evidence
        .device
        .get_mut(&(hour().file_ref(), hour().hash))
        .unwrap()
}

#[test]
fn a_retired_file_whose_positions_are_in_the_log_is_removed_once_every_precondition_holds() {
    assert_eq!(check(&case(), comp_ref(100)), Ok(comp_ref(100)));
}

/// A name, a change to the case and the reason the file is then kept.
type Change = (&'static str, fn(&mut Case), Kept);

#[test]
fn each_missing_precondition_keeps_the_file_in_the_log_branch() {
    let cases: Vec<Change> = vec![
        (
            "grace",
            |k| k.clocks.since_start = Duration::from_secs(3599),
            Kept::Grace,
        ),
        ("older lease", |k| k.leases_clear = false, Kept::Lease),
        (
            "holder damaged",
            |k| {
                k.damaged.insert(comp_ref(200));
            },
            Kept::Damaged(comp_ref(200)),
        ),
        (
            "no read-back",
            |k| k.evidence.device.clear(),
            Kept::NoDeviceReadBack(comp_ref(200)),
        ),
        (
            "read-back before the publish",
            |k| device(k).started_at = MERGED_AT - 1,
            Kept::NoDeviceReadBack(comp_ref(200)),
        ),
        (
            "cache not dropped",
            |k| device(k).cache_dropped = false,
            Kept::NoDeviceReadBack(comp_ref(200)),
        ),
        (
            "hash differs",
            |k| device(k).matched = false,
            Kept::NoDeviceReadBack(comp_ref(200)),
        ),
        (
            "read-back in the future",
            |k| device(k).started_at = MERGED_AT + 2 * DAY,
            Kept::NoDeviceReadBack(comp_ref(200)),
        ),
    ];
    for (name, change, want) in cases {
        let mut k = case();
        change(&mut k);
        assert_eq!(check(&k, comp_ref(100)), Err(want), "{name}");
    }
}

#[test]
fn a_live_file_or_an_unknown_one_is_not_retired() {
    let k = case();
    assert_eq!(check(&k, comp_ref(200)), Err(Kept::NotRetired));
    assert_eq!(check(&k, comp_ref(999)), Err(Kept::NotRetired));
    assert_eq!(check(&k, seg_ref(1)), Err(Kept::NotRetired));
}

#[test]
fn a_read_back_exactly_at_the_publish_counts() {
    let mut k = case();
    device(&mut k).started_at = MERGED_AT;
    assert_eq!(check(&k, comp_ref(100)), Ok(comp_ref(100)));
}

/// The second branch: segment 2 gone from the local log.
fn gone() -> Case {
    let mut k = case();
    k.local.remove(&seg_ref(2));
    k
}

#[test]
fn positions_gone_from_the_log_hold_the_file_until_release_after_past_the_latest_holders_publish() {
    let end = MERGED_AT + 7 * DAY;
    let mut k = gone();
    assert_eq!(check(&k, comp_ref(100)), Err(Kept::Hold));
    k.clocks.now = end - 1;
    assert_eq!(check(&k, comp_ref(100)), Err(Kept::Hold));
    k.clocks.now = end + DAY;
    assert_eq!(
        check(&k, comp_ref(100)),
        Err(Kept::NoDeviceReadBack(comp_ref(200))),
        "a read-back from before that time does not count"
    );
    device(&mut k).started_at = end;
    assert_eq!(check(&k, comp_ref(100)), Ok(comp_ref(100)));
}

#[test]
fn positions_gone_from_the_log_hold_for_ever_under_never_and_without_a_synchronised_clock() {
    let mut k = gone();
    k.clocks.now = MERGED_AT + 30 * DAY;
    device(&mut k).started_at = MERGED_AT + 29 * DAY;
    assert_eq!(check(&k, comp_ref(100)), Ok(comp_ref(100)));
    k.rules.release_after = None;
    assert_eq!(check(&k, comp_ref(100)), Err(Kept::Hold));
    let mut k = gone();
    k.clocks.synchronised = false;
    assert_eq!(check(&k, comp_ref(100)), Err(Kept::Unsynchronised));
}

#[test]
fn a_segment_a_residence_record_names_is_not_in_the_local_log_though_present() {
    let mut k = case();
    let r = Residence {
        segments: vec![segment(1, 1, 10)],
        residence: RELEASED_NO_COPY,
    };
    k.records
        .push(Record::new(4, 0, MERGED_AT + 1, r.to_body()));
    assert_eq!(check(&k, comp_ref(100)), Err(Kept::Hold));
}

#[test]
fn the_holders_of_a_file_merged_twice_are_the_live_files_at_the_end_of_the_chain() {
    let mut k = case();
    let day = compacted(300, FileClass::Current, (1, 20), &[comp_ref(200)]);
    k.records.push(Record::new(
        4,
        0,
        MERGED_AT + DAY,
        publish(vec![day.clone()], vec![hour()]),
    ));
    let c = Catalogue::replay(&k.records).unwrap();
    assert_eq!(holders(&c, comp_ref(100)), vec![comp_ref(300)]);
    assert_eq!(
        check(&k, comp_ref(100)),
        Err(Kept::NoDeviceReadBack(comp_ref(300)))
    );
    k.written_at.insert(4, MERGED_AT + DAY);
    k.clocks.now = MERGED_AT + 2 * DAY;
    k.evidence
        .device
        .insert((day.file_ref(), day.hash), read_back(MERGED_AT + DAY + 1));
    assert_eq!(check(&k, comp_ref(100)), Ok(comp_ref(100)));
    assert_eq!(check(&k, comp_ref(200)), Ok(comp_ref(200)));
}

#[test]
fn a_retiring_record_not_yet_irreversible_keeps_the_file() {
    let mut k = case();
    k.irreversible = false;
    assert_eq!(check(&k, comp_ref(100)), Err(Kept::NotIrreversible));
}

#[test]
fn a_retired_file_whose_compacted_input_the_catalogue_does_not_know_is_not_in_the_local_log() {
    let mut k = case();
    let orphan = compacted(400, FileClass::Current, (1, 20), &[comp_ref(999)]);
    let day = compacted(500, FileClass::Current, (1, 20), &[comp_ref(400)]);
    k.records.push(Record::new(
        4,
        0,
        MERGED_AT,
        publish(vec![orphan.clone()], vec![]),
    ));
    k.records.push(Record::new(
        5,
        0,
        MERGED_AT,
        publish(vec![day.clone()], vec![orphan]),
    ));
    k.written_at.insert(5, MERGED_AT);
    k.evidence
        .device
        .insert((day.file_ref(), day.hash), read_back(MERGED_AT + 1));
    k.rules.release_after = None;
    assert_eq!(check(&k, comp_ref(400)), Err(Kept::Hold));
}

/// File 100 also merged into file 201 at epoch 4, a day after file 200.
fn two_holders() -> (Case, FileDescription) {
    let mut k = gone();
    let other = compacted(201, FileClass::Current, (1, 20), &[comp_ref(100)]);
    k.records.push(Record::new(
        4,
        0,
        MERGED_AT + DAY,
        publish(vec![other.clone()], vec![]),
    ));
    k.written_at.insert(4, MERGED_AT + DAY);
    (k, other)
}

#[test]
fn with_two_holders_the_hold_counts_from_the_later_publish_and_each_needs_a_read_back() {
    let (mut k, other) = two_holders();
    let end = MERGED_AT + DAY + 7 * DAY;
    k.clocks.now = end - 1;
    device(&mut k).started_at = end - 1;
    k.evidence
        .device
        .insert((other.file_ref(), other.hash), read_back(end - 1));
    assert_eq!(
        check(&k, comp_ref(100)),
        Err(Kept::Hold),
        "the earlier publish does not start the hold"
    );
    k.clocks.now = end + 1;
    device(&mut k).started_at = end;
    assert_eq!(
        check(&k, comp_ref(100)),
        Err(Kept::NoDeviceReadBack(other.file_ref())),
        "the second holder's read-back is from before the hold ended"
    );
    k.evidence
        .device
        .insert((other.file_ref(), other.hash), read_back(end));
    assert_eq!(check(&k, comp_ref(100)), Ok(comp_ref(100)));
}

#[test]
fn a_holder_whose_publish_time_is_unknown_holds_the_file() {
    let (mut k, other) = two_holders();
    k.written_at.remove(&4);
    k.clocks.now = MERGED_AT + 30 * DAY;
    device(&mut k).started_at = MERGED_AT + 29 * DAY;
    k.evidence.device.insert(
        (other.file_ref(), other.hash),
        read_back(MERGED_AT + 29 * DAY),
    );
    assert_eq!(check(&k, comp_ref(100)), Err(Kept::Hold));
}

#[test]
fn a_twice_merged_file_with_a_segment_gone_under_its_first_input_is_held() {
    let mut k = gone();
    let day = compacted(300, FileClass::Current, (1, 20), &[comp_ref(200)]);
    k.records.push(Record::new(
        4,
        0,
        MERGED_AT + DAY,
        publish(vec![day.clone()], vec![hour()]),
    ));
    k.written_at.insert(4, MERGED_AT + DAY);
    k.evidence
        .device
        .insert((day.file_ref(), day.hash), read_back(MERGED_AT + DAY + 1));
    k.rules.release_after = None;
    k.clocks.now = MERGED_AT + 2 * DAY;
    assert_eq!(check(&k, comp_ref(200)), Err(Kept::Hold));
}

#[test]
fn an_unknown_input_beside_a_local_segment_still_counts_as_not_in_the_local_log() {
    let mut k = case();
    let orphan = compacted(
        400,
        FileClass::Current,
        (1, 20),
        &[comp_ref(999), seg_ref(1)],
    );
    let day = compacted(500, FileClass::Current, (1, 20), &[comp_ref(400)]);
    k.records.push(Record::new(
        4,
        0,
        MERGED_AT,
        publish(vec![orphan.clone()], vec![]),
    ));
    k.records.push(Record::new(
        5,
        0,
        MERGED_AT,
        publish(vec![day.clone()], vec![orphan]),
    ));
    k.written_at.insert(5, MERGED_AT);
    k.evidence
        .device
        .insert((day.file_ref(), day.hash), read_back(MERGED_AT + 1));
    k.rules.release_after = None;
    assert_eq!(check(&k, comp_ref(400)), Err(Kept::Hold));
}

#[test]
fn a_retired_file_with_no_log_segment_under_it_is_not_in_the_local_log() {
    let mut k = case();
    let bare = compacted(400, FileClass::Current, (1, 20), &[]);
    let day = compacted(500, FileClass::Current, (1, 20), &[comp_ref(400)]);
    k.records.push(Record::new(
        4,
        0,
        MERGED_AT,
        publish(vec![bare.clone()], vec![]),
    ));
    k.records.push(Record::new(
        5,
        0,
        MERGED_AT,
        publish(vec![day.clone()], vec![bare]),
    ));
    k.written_at.insert(5, MERGED_AT);
    k.evidence
        .device
        .insert((day.file_ref(), day.hash), read_back(MERGED_AT + 1));
    k.rules.release_after = None;
    assert_eq!(check(&k, comp_ref(400)), Err(Kept::Hold));
}

#[test]
fn a_file_retired_by_a_merge_in_a_long_running_writer_is_kept_for_the_hour_after_the_retiring_record()
 {
    let mut k = case();
    k.clocks.since_start = Duration::from_secs(30 * 86_400);
    k.clocks.now = MERGED_AT + 3_599_999_999_999;
    assert_eq!(check(&k, comp_ref(100)), Err(Kept::Grace));
    k.clocks.now = MERGED_AT + 3_600_000_000_000;
    assert_eq!(check(&k, comp_ref(100)), Ok(comp_ref(100)));
    k.written_at.remove(&3);
    assert_eq!(check(&k, comp_ref(100)), Err(Kept::Grace));
}

#[test]
fn the_grace_hour_holds_when_the_clock_is_behind_the_record_or_the_record_time_is_near_the_maximum()
{
    let mut k = case();
    k.clocks.since_start = Duration::from_secs(30 * 86_400);
    k.clocks.now = MERGED_AT - DAY;
    assert_eq!(check(&k, comp_ref(100)), Err(Kept::Grace));
    k.written_at.insert(3, i64::MAX - 1);
    device(&mut k).started_at = i64::MAX;
    k.clocks.now = i64::MAX - 1;
    assert_eq!(check(&k, comp_ref(100)), Err(Kept::Grace));
}

#[test]
fn a_file_has_left_the_local_log_only_when_every_segment_under_it_is_absent_or_named_by_a_residence_record()
 {
    let mut k = case();
    let c = Catalogue::replay(&k.records).unwrap();
    let hour = hour().file_ref();
    assert!(!left_local_log(&c, hour, &k.local));
    assert!(
        !left_local_log(&c, hour, &BTreeSet::from([seg_ref(2)])),
        "one segment still local"
    );
    assert!(left_local_log(&c, hour, &BTreeSet::new()));
    let r = Residence {
        segments: vec![segment(1, 1, 10)],
        residence: RELEASED_NO_COPY,
    };
    k.records
        .push(Record::new(4, 0, MERGED_AT + 1, r.to_body()));
    let c = Catalogue::replay(&k.records).unwrap();
    assert!(
        !left_local_log(&c, hour, &k.local),
        "segment 2 is still local"
    );
    assert!(
        left_local_log(&c, hour, &BTreeSet::from([seg_ref(1)])),
        "a named segment is not local, present or not"
    );
}

const UP: Backup = Backup {
    attached: true,
    uploaded_through: 4,
    stalled: false,
};

fn copied(epoch: u64) -> Record {
    copied_of(&hour(), epoch)
}

fn copied_of(d: &FileDescription, epoch: u64) -> Record {
    let c = kvik_files::tier::CopyVerified {
        file: d.clone(),
        tier: kvik_files::catalogue::Tier::Deep,
        copy: kvik_files::tier::DeepCopy {
            size: 1,
            sha256: [7; 32],
            restatement: 0,
        },
    };
    Record::new(epoch, 0, MERGED_AT, c.to_body())
}

fn rebuild(epoch: u64) -> Record {
    Record::new(
        epoch,
        0,
        MERGED_AT,
        Body::Rebuild(kvik_files::record::Rebuild::default()),
    )
}

/// `case()` with the holder copied at epoch 4 and `b` attached.
fn backed(b: Backup) -> Case {
    let mut k = case();
    k.records.push(copied(4));
    k.backup = Some(b);
    k
}

#[test]
fn with_a_backup_a_retired_file_goes_once_its_holder_is_copied_at_or_below_the_mark() {
    assert_eq!(check(&backed(UP), comp_ref(100)), Ok(comp_ref(100)));
}

#[test]
fn each_backup_clause_keeps_a_retired_file_alone() {
    let mut not_copied = case();
    not_copied.backup = Some(UP);
    let mut rebuilt = backed(UP);
    rebuilt.records.push(rebuild(5));
    let rows = [
        (
            backed(Backup {
                attached: false,
                ..UP
            }),
            Kept::BackupDetached,
        ),
        (
            backed(Backup {
                stalled: true,
                ..UP
            }),
            Kept::UploadStalled,
        ),
        (not_copied, Kept::HolderNotCopied(hour().file_ref())),
        (
            backed(Backup {
                uploaded_through: 3,
                ..UP
            }),
            Kept::HolderNotCopied(hour().file_ref()),
        ),
        (rebuilt, Kept::HolderNotCopied(hour().file_ref())),
    ];
    for (k, want) in rows {
        assert_eq!(check(&k, comp_ref(100)), Err(want));
    }
}

#[test]
fn with_a_backup_the_second_of_two_holders_keeps_the_file_until_it_is_copied_at_or_below_the_mark()
{
    let other = compacted(201, FileClass::Current, (1, 20), &[comp_ref(100)]);
    let mut k = case();
    k.records.push(Record::new(
        4,
        0,
        MERGED_AT,
        publish(vec![other.clone()], vec![]),
    ));
    k.written_at.insert(4, MERGED_AT);
    k.evidence
        .device
        .insert((other.file_ref(), other.hash), read_back(MERGED_AT + 1));
    k.records.push(copied(5));
    let mark = |m: u64| {
        Some(Backup {
            uploaded_through: m,
            ..UP
        })
    };
    k.backup = mark(6);
    let second = Err(Kept::HolderNotCopied(other.file_ref()));
    assert_eq!(check(&k, comp_ref(100)), second, "not copied");
    k.records.push(copied_of(&other, 6));
    k.backup = mark(5);
    assert_eq!(check(&k, comp_ref(100)), second, "copied above the mark");
    k.backup = mark(6);
    assert_eq!(check(&k, comp_ref(100)), Ok(comp_ref(100)));
}

proptest::proptest! {
    #[test]
    fn the_retire_check_agrees_with_the_models_backup_rule(
        events in proptest::collection::vec(proptest::prelude::any::<bool>(), 0..6),
        attached: bool,
        stalled: bool,
        uploaded_through in 0u64..10,
    ) {
        use kvik_model::backup_release as model;
        let b = Backup { attached, uploaded_through, stalled };
        let mut k = case();
        let mut copy = None;
        for (i, is_copy) in events.iter().enumerate() {
            let epoch = 4 + i as u64;
            if *is_copy {
                k.records.push(copied(epoch));
                copy.get_or_insert(epoch);
            } else {
                k.records.push(rebuild(epoch));
                copy = None;
            }
        }
        k.backup = Some(b);
        let m = model::Backup { attached, uploaded_through, stalled };
        let want = model::retire_keeps(m, &[copy]);
        let got = check(&k, comp_ref(100));
        let mapped = got.as_ref().map_err(|e| match e {
            Kept::BackupDetached => Some(model::RetireKept::Detached),
            Kept::UploadStalled => Some(model::RetireKept::Stalled),
            Kept::HolderNotCopied(_) => Some(model::RetireKept::HolderNotCopied),
            _ => None,
        });
        match mapped {
            Ok(_) => proptest::prop_assert!(want.is_empty(), "removed; the model keeps {want:?}"),
            Err(m) => proptest::prop_assert!(
                m.is_some_and(|m| want.contains(&m)),
                "kept {got:?}; the model keeps {want:?}"
            ),
        }
    }
}
