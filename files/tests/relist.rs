//! A file recorded lost and listed again by a publish that retires nothing (`format.md` A.14 `0x21`, Q-12876).

mod support;

use std::collections::BTreeSet;

use kvik_files::appender::{AppendError, Appender, Opened};
use kvik_files::catalogue::{Catalogue, CatalogueError, RestoredLoss};
use kvik_files::compaction::{Breach, Change, JudgedCatalogue};
use kvik_files::corruption::Corruption;
use kvik_files::desc::{FileClass, FileDescription, FileRef};
use kvik_files::layout::CompactedLayout;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::rebuild::{Place, plan};
use kvik_files::record::{
    AckedLoss, Acknowledgement, Body, OUTCOME_FROM_COPY, OUTCOME_OPERATOR, OUTCOME_READS_CLEAN,
    OUTCOME_RESEND_ENDED, OUTCOME_RESTORED, Publish, Record,
};
use kvik_files::release::expected_positions;

use kvik_log::manifest::{LossCause, LostRange, read_manifest};
use support::rebuild::{image_with_corrupt, input};
use support::*;

const SEALED: u64 = 1;
const MERGE: u64 = 4;
const QUARANTINED: u64 = 5;
const LOST: u64 = 6;
const RETIRED: u64 = 7;
const LISTED: u64 = 8;
const CLOSED: u64 = 10;

fn run(id: u64, seg: u64, range: (u64, u64)) -> FileDescription {
    compacted(id, FileClass::Current, range, &[seg_ref(seg)])
}

/// Merge output 102 over runs 100 and 101.
fn merged() -> FileDescription {
    compacted(
        102,
        FileClass::Current,
        (1, 20),
        &[comp_ref(100), comp_ref(101)],
    )
}

fn laid(d: &FileDescription, run_id: u64) -> CompactedLayout {
    let mut l = layout_of(d);
    (l.run_id, l.run_count) = (run_id, 1);
    l
}

fn publish(published: Vec<FileDescription>, run: u64, retired: Vec<FileDescription>) -> Body {
    Body::Publish(Publish {
        left_out: Vec::new(),
        layouts: published.iter().map(|d| laid(d, run)).collect(),
        published,
        retired,
    })
}

fn relist(d: FileDescription) -> Body {
    Body::Publish(Publish {
        published: vec![d],
        ..Publish::default()
    })
}

fn quarantined(d: &FileDescription) -> Body {
    Quarantine {
        file: d.clone(),
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    }
    .to_body()
}

fn file_lost(d: &FileDescription, identity: u64) -> Body {
    let ((_, first), (_, last)) = d.range.unwrap();
    Body::LostRange(LostRange {
        positions: Some(last - first + 1),
        file_id: d.file_id,
        ..lost(identity, first, last, LossCause::Corruption, false)
    })
}

fn closing(outcome: u8, restored: Option<u64>, first: u64, last: u64) -> Body {
    Body::Acknowledgement(Acknowledgement {
        losses: vec![AckedLoss {
            identity: (0, first),
            first: (0, first),
            last: (0, last),
        }],
        outcome: Some(outcome),
        restored,
        ..Default::default()
    })
}

fn from_copy(file: FileRef, epoch: u64) -> Body {
    Body::Acknowledgement(Acknowledgement {
        outcome: Some(OUTCOME_FROM_COPY),
        seen: vec![Corruption::File { file, epoch }],
        ..Default::default()
    })
}

/// Merge output 102 lost, retired, listed again and its loss closed: one record per epoch.
fn bodies() -> Vec<Body> {
    let (a, b) = (run(100, 1, (1, 10)), run(101, 2, (11, 20)));
    vec![
        Body::Sealed(vec![segment(1, 1, 10), segment(2, 11, 20)]),
        publish(vec![a.clone()], 1, Vec::new()),
        publish(vec![b.clone()], 2, Vec::new()),
        publish(vec![merged()], 3, vec![a, b]),
        quarantined(&merged()),
        file_lost(&merged(), 1),
        publish(Vec::new(), 0, vec![merged()]),
        relist(merged()),
        from_copy(comp_ref(102), 5),
        closing(OUTCOME_RESTORED, Some(20), 1, 20),
    ]
}

fn records(bodies: Vec<Body>) -> Vec<Record> {
    (1..)
        .zip(bodies)
        .map(|(e, b)| Record::new(e, 0, T0, b))
        .collect()
}

/// The first `n` records of [`bodies`], then `more`.
fn after(n: u64, more: Vec<Body>) -> Vec<Record> {
    let mut b = bodies();
    b.truncate(n as usize);
    b.extend(more);
    records(b)
}

fn replay(n: u64, more: Vec<Body>) -> Result<Catalogue, CatalogueError> {
    Catalogue::replay(&after(n, more))
}

fn appender(records: &[Record]) -> Appender {
    let fs = fs_with(&manifest_bytes(records));
    match Appender::open(&fs, &dir(), STORE_ID, 0).unwrap() {
        Opened::Ready(a) => *a,
        Opened::Corrupt(_) => panic!("corrupt"),
    }
}

fn restored(c: &Catalogue) -> Vec<(u64, u64, u64, u64)> {
    c.restored_losses()
        .into_iter()
        .map(|r: RestoredLoss| (r.identity.1, r.first.1, r.last.1, r.positions))
        .collect()
}

#[test]
fn a_retired_lost_file_is_listed_again_by_a_publish_that_retires_nothing() {
    let f = comp_ref(102);
    let c = replay(RETIRED, vec![]).unwrap();
    assert!(c.is_lost_file(f) && !c.file(f).unwrap().is_live());
    let c = replay(LISTED, vec![]).unwrap();
    let e = c.file(f).unwrap();
    assert!(!c.is_lost_file(f) && e.is_live());
    assert_eq!(e.published, Some(MERGE), "the first publish stands");
    assert!(!c.loss((0, 1)).unwrap().acknowledged);
    assert_eq!(c.loss((0, 1)).unwrap().files.len(), 1, "still listed");
    assert!(restored(&c).is_empty(), "its finding is not cleared");
    let c = replay(CLOSED - 1, vec![]).unwrap();
    assert_eq!(restored(&c), vec![(1, 1, 20, 20)]);
    let c = replay(CLOSED, vec![]).unwrap();
    assert!(c.loss((0, 1)).unwrap().acknowledged && restored(&c).is_empty());
    assert!(
        c.corruptions()
            .any(|(k, seen)| k == Corruption::File { file: f, epoch: 5 } && !seen),
        "the alert outlives the repair (Q-240)"
    );
}

#[test]
fn the_verdict_kept_over_a_file_listed_again_equals_the_full_judge_after_every_record() {
    let mut carried = records(bodies());
    // A trusted listing retires the inputs of the output it lists.
    for r in &mut carried[LISTED as usize - 1..] {
        r.old_epoch = Some(r.epoch);
    }
    for history in [records(bodies()), carried] {
        let mut j = JudgedCatalogue::new(Catalogue::new());
        for r in &history {
            let change = j.apply(r).unwrap();
            assert_eq!(r.epoch == LISTED, change == Change::JudgedInFull);
            let whole = JudgedCatalogue::new(j.catalogue().clone());
            assert!(j == whole, "after epoch {}", r.epoch);
        }
        assert!(j.catalogue().file(comp_ref(102)).unwrap().is_live());
    }
}

#[test]
fn a_retired_file_no_loss_names_is_still_refused() {
    let refused = |r: Result<Catalogue, CatalogueError>, id: u64| {
        assert_eq!(
            r.unwrap_err(),
            CatalogueError::Republished(comp_ref(id)),
            "{id}"
        );
    };
    refused(replay(RETIRED, vec![relist(run(100, 1, (1, 10)))]), 100);
    let retire = publish(Vec::new(), 0, vec![merged()]);
    refused(replay(MERGE, vec![retire.clone(), relist(merged())]), 102);
    // Listed again and retired since, by a merge or with its loss no longer the reason.
    let out = compacted(103, FileClass::Current, (1, 20), &[comp_ref(102)]);
    let merge = publish(vec![out], 4, vec![merged()]);
    refused(replay(LISTED, vec![merge, relist(merged())]), 102);
    refused(replay(LISTED, vec![retire, relist(merged())]), 102);
    // Retired below the record that names it lost.
    let late = vec![
        publish(Vec::new(), 0, vec![merged()]),
        file_lost(&merged(), 1),
        relist(merged()),
    ];
    refused(replay(MERGE, late), 102);
}

#[test]
fn a_relist_with_another_description_or_beside_a_retirement_is_refused() {
    let mut other = merged();
    other.hash[31] ^= 1;
    assert_eq!(
        replay(RETIRED, vec![relist(other)]).unwrap_err(),
        CatalogueError::Conflict(comp_ref(102))
    );
    let beside = Body::Publish(Publish {
        published: vec![merged()],
        retired: vec![segment(1, 1, 10)],
        ..Publish::default()
    });
    assert_eq!(
        replay(RETIRED, vec![beside]).unwrap_err(),
        CatalogueError::Republished(comp_ref(102))
    );
}

#[test]
fn a_relisted_file_is_not_lost_and_its_positions_count_again() {
    let c = replay(MERGE, vec![]).unwrap();
    let whole = expected_positions(&c, 0);
    assert_eq!(whole, 20);
    let c = replay(RETIRED, vec![]).unwrap();
    assert_eq!(
        (expected_positions(&c, 0), c.lost_file_positions(0)),
        (0, 20)
    );
    let c = replay(CLOSED, vec![]).unwrap();
    assert_eq!(
        (expected_positions(&c, 0), c.lost_file_positions(0)),
        (20, 0)
    );
    assert_eq!(c.lost_file_epoch(comp_ref(102)), None);
    // Merged since: retired, and still no loss.
    let out = compacted(103, FileClass::Current, (1, 20), &[comp_ref(102)]);
    let c = replay(CLOSED, vec![publish(vec![out], 4, vec![merged()])]).unwrap();
    assert!(!c.is_lost_file(comp_ref(102)));
    assert_eq!(expected_positions(&c, 0), 20);
}

#[test]
fn a_file_lost_again_after_its_relist_is_lost() {
    let f = comp_ref(102);
    let seen = Body::Acknowledgement(Acknowledgement {
        seen: vec![Corruption::File { file: f, epoch: 5 }],
        outcome: Some(OUTCOME_OPERATOR),
        ..Default::default()
    });
    let again = vec![seen, quarantined(&merged()), file_lost(&merged(), 1)];
    let c = replay(CLOSED, again.clone()).unwrap();
    let l = c.loss((0, 1)).unwrap();
    assert!(c.is_lost_file(f) && !l.acknowledged, "a new finding");
    assert_eq!(
        l.files[0].finding,
        Corruption::File {
            file: f,
            epoch: CLOSED + 2
        }
    );
    let retire = publish(Vec::new(), 0, vec![merged()]);
    let mut more = again;
    more.push(retire);
    let c = replay(CLOSED, more.clone()).unwrap();
    assert!(c.is_lost_file(f) && !c.file(f).unwrap().is_live());
    more.push(relist(merged()));
    let c = replay(CLOSED, more).unwrap();
    assert!(!c.is_lost_file(f) && c.file(f).unwrap().is_live());
    for (epoch, listed) in [
        (RETIRED - 1, true),
        (RETIRED, false),
        (LISTED, true),
        (CLOSED + 3, true),
        (CLOSED + 4, false),
        (CLOSED + 5, true),
    ] {
        assert_eq!(listed_at(&c, epoch).contains(&f), listed, "{epoch}");
    }
}

fn listed_at(c: &Catalogue, epoch: u64) -> BTreeSet<FileRef> {
    c.at_epoch(epoch)
        .iter()
        .map(|e| e.description.file_ref())
        .collect()
}

#[test]
fn at_epoch_leaves_the_file_out_between_its_retirement_and_its_relist() {
    let whole = replay(CLOSED, vec![]).unwrap();
    for epoch in SEALED..=CLOSED {
        let then = replay(epoch, vec![]).unwrap();
        assert_eq!(
            listed_at(&whole, epoch),
            listed_at(&then, epoch),
            "epoch {epoch} reads as it did then"
        );
    }
    assert!(!listed_at(&whole, RETIRED).contains(&comp_ref(102)));
}

#[test]
fn the_appender_takes_a_relisted_merge_output_with_its_layout() {
    let mut a = appender(&after(RETIRED, vec![]));
    assert!(matches!(
        a.check_append(relist(run(100, 1, (1, 10))), T0),
        Err(AppendError::Catalogue(CatalogueError::Republished(_)))
    ));
    a.check_append(relist(merged()), T0).unwrap();
    assert_eq!(
        a.catalogue().last_epoch(),
        RETIRED,
        "a check writes nothing"
    );
    assert_eq!(a.append(relist(merged()), T0).unwrap(), LISTED);
    assert!(a.catalogue().layout(comp_ref(102)).is_some());
    assert!(!a.catalogue().is_lost_file(comp_ref(102)));
    // Listed twice: no relist any more, so a merge that retires nothing.
    assert!(matches!(
        a.append(relist(merged()), T0),
        Err(AppendError::Unlaid(_))
    ));
    assert!(matches!(
        a.append(publish(vec![merged()], 3, Vec::new()), T0),
        Err(AppendError::Breach(Breach { rule: 4, .. }))
    ));
}

#[test]
fn the_appender_refuses_a_relist_of_a_file_with_no_layout() {
    let mut b = bodies();
    let Body::Publish(p) = &mut b[MERGE as usize - 1] else {
        panic!()
    };
    p.layouts.clear();
    b.truncate(RETIRED as usize);
    let a = appender(&records(b));
    assert!(matches!(
        a.check_append(relist(merged()), T0),
        Err(AppendError::Unlaid(f)) if f == comp_ref(102)
    ));
}

#[test]
fn a_dry_check_of_a_read_only_manifest_is_refused() {
    let fs = fs_with(&manifest_bytes(&after(RETIRED, vec![])));
    let Opened::Ready(mut a) = Appender::open(&fs, &dir(), STORE_ID, 0).unwrap() else {
        panic!("corrupt")
    };
    fs.fail_syncs(true);
    a.append(relist(merged()), T0).unwrap_err();
    assert!(matches!(
        a.check_append(relist(merged()), T0),
        Err(AppendError::ReadOnly)
    ));
}

/// The crash between the record naming it lost and its retirement.
#[test]
fn a_live_file_named_by_a_loss_with_no_relist_is_still_lost() {
    let c = replay(LOST, vec![]).unwrap();
    let f = comp_ref(102);
    assert!(c.file(f).unwrap().is_live() && c.is_lost_file(f));
    assert_eq!(c.lost_file_positions(0), 20);
}

/// Q-12879, Q-246: a closing record closes by range, so nothing else open may lie in it.
#[test]
fn a_loss_is_restored_only_with_every_file_back_no_log_part_and_no_closing_record() {
    let c = |more: Vec<Body>| restored(&replay(CLOSED - 1, more).unwrap());
    assert_eq!(c(vec![]), vec![(1, 1, 20, 20)]);
    let log = |id, a, b| Body::LostRange(lost(id, a, b, LossCause::Corruption, false));
    assert!(c(vec![log(1, 3, 4)]).is_empty(), "a log-scoped part");
    assert!(c(vec![log(15, 15, 30)]).is_empty(), "one it meets");
    assert_eq!(c(vec![log(30, 30, 31)]).len(), 1, "one apart");
    let sibling = compacted(110, FileClass::Revision, (5, 25), &[comp_ref(100)]);
    let second = vec![file_lost(&sibling, 1)];
    assert!(c(second).is_empty(), "a file still lost");
    for outcome in [OUTCOME_OPERATOR, OUTCOME_RESEND_ENDED] {
        assert!(c(vec![closing(outcome, None, 1, 20)]).is_empty(), "Q-246");
    }
    assert!(c(vec![quarantined(&merged())]).is_empty(), "damaged again");
}

/// Q-246, Q-12876: what a swap of the file's copy asks before it changes anything on disk.
#[test]
fn a_file_is_restorable_while_it_is_retired_and_every_loss_naming_it_is_open() {
    let f = comp_ref(102);
    let at = |n, more: Vec<Body>| replay(n, more).unwrap().restorable(f);
    assert_eq!(at(LOST, vec![]), None, "not retired yet");
    assert_eq!(at(RETIRED, vec![]), Some(QUARANTINED));
    assert_eq!(at(LISTED, vec![]), None, "listed again");
    let log = Body::LostRange(lost(1, 3, 4, LossCause::Corruption, false));
    assert_eq!(at(RETIRED, vec![log]), Some(QUARANTINED), "Q-12879");
    for outcome in [OUTCOME_OPERATOR, OUTCOME_RESEND_ENDED] {
        let closed = closing(outcome, None, 1, 20);
        assert_eq!(at(RETIRED, vec![closed]), None, "Q-246");
    }
    let in_bucket = Quarantine {
        file: merged(),
        reason: Reason::LostInBucket,
        copy_tried: CopyTried::Deep,
    };
    assert_eq!(
        at(RETIRED, vec![in_bucket.to_body()]),
        Some(QUARANTINED),
        "the finding of the hot copy, not the latest"
    );
    let again = vec![closing(OUTCOME_RESTORED, Some(20), 1, 20)];
    let lost_again = [
        quarantined(&merged()),
        file_lost(&merged(), 1),
        publish(Vec::new(), 0, vec![merged()]),
    ];
    let c = replay(CLOSED - 1, again.into_iter().chain(lost_again).collect()).unwrap();
    assert_eq!(
        c.restorable(f),
        Some(CLOSED + 1),
        "restored, then lost again"
    );
}

/// Q-246: a second record of the same loss is above the operator's record, whose finding stays seen.
#[test]
fn a_file_an_operator_closed_is_not_restorable_when_its_loss_is_recorded_again() {
    let seen = Body::Acknowledgement(Acknowledgement {
        losses: vec![AckedLoss {
            identity: (0, 1),
            first: (0, 1),
            last: (0, 20),
        }],
        outcome: Some(OUTCOME_OPERATOR),
        seen: vec![Corruption::File {
            file: comp_ref(102),
            epoch: QUARANTINED,
        }],
        ..Default::default()
    });
    let c = replay(RETIRED, vec![seen, file_lost(&merged(), 1)]).unwrap();
    assert!(c.loss((0, 1)).unwrap().acknowledged);
    assert_eq!(c.restorable(comp_ref(102)), None);
}

/// A run's files share a range, so a closing of one may cover a sibling lost after it.
#[test]
fn a_file_lost_after_a_siblings_closing_record_is_restorable_and_the_sibling_is_not() {
    let (a, b) = (
        compacted(100, FileClass::Current, (1, 10), &[seg_ref(1)]),
        compacted(101, FileClass::Revision, (1, 10), &[seg_ref(1)]),
    );
    let mut both = laid(&a, 1);
    both.run_count = 2;
    let layouts = vec![
        both.clone(),
        CompactedLayout {
            file_id: 101,
            ..both
        },
    ];
    let c = Catalogue::replay(&records(vec![
        Body::Sealed(vec![segment(1, 1, 10)]),
        Body::Publish(Publish {
            published: vec![a.clone(), b.clone()],
            layouts,
            ..Publish::default()
        }),
        quarantined(&a),
        file_lost(&a, 1),
        publish(Vec::new(), 0, vec![a]),
        closing(OUTCOME_RESEND_ENDED, None, 1, 10),
        quarantined(&b),
        file_lost(&b, 1),
        publish(Vec::new(), 0, vec![b]),
    ]))
    .unwrap();
    assert_eq!(c.restorable(comp_ref(100)), None, "Q-246");
    assert_eq!(c.restorable(comp_ref(101)), Some(7));
    assert!(restored(&c).is_empty());
}

fn history(bodies: Vec<Body>, on_disk: &[FileDescription]) -> History {
    History {
        records: records(bodies),
        files: on_disk.iter().map(|d| local(d, Place::Hot)).collect(),
        ..History::default()
    }
}

/// [`bodies`] rebuilt with the records at `corrupt` epochs damaged.
fn rebuilt(corrupt: &[u64]) -> Catalogue {
    let mut b = bodies();
    b.push(Body::Empty);
    let h = history(b, &[segment(1, 1, 10), segment(2, 11, 20), merged()]);
    let at: Vec<usize> = corrupt.iter().map(|e| *e as usize - 1).collect();
    let (_, img) = image_with_corrupt(&h, &at);
    let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
    assert!(p.locations.contains_key(&comp_ref(102)), "{corrupt:?}");
    let c = Catalogue::replay(&p.records).unwrap();
    let f = c.file(comp_ref(102)).unwrap();
    assert!(f.is_live() && !c.is_lost_file(comp_ref(102)), "{corrupt:?}");
    c
}

#[test]
fn a_rebuild_keeps_a_restored_file_live_and_its_loss_closed() {
    // The listing itself lost, alone and with the retirement: the closing record says the file was listed.
    for corrupt in [
        vec![2],
        vec![MERGE],
        vec![LISTED],
        vec![MERGE, LISTED],
        vec![RETIRED, LISTED],
    ] {
        let c = rebuilt(&corrupt);
        assert!(c.loss((0, 1)).unwrap().acknowledged, "{corrupt:?}");
        assert!(restored(&c).is_empty(), "{corrupt:?}");
        assert_eq!(expected_positions(&c, 0), 20, "{corrupt:?}");
    }
}

/// The losses sort by identity, the files of a record by id.
#[test]
fn a_rebuild_restates_two_lost_listings_in_one_record() {
    let (a, b) = (run(101, 1, (1, 10)), run(100, 2, (11, 20)));
    let h = history(
        vec![
            Body::Sealed(vec![segment(1, 1, 10), segment(2, 11, 20)]),
            publish(vec![a.clone()], 1, Vec::new()),
            publish(vec![b.clone()], 2, Vec::new()),
            file_lost(&a, 1),
            file_lost(&b, 11),
            publish(Vec::new(), 0, vec![b.clone(), a.clone()]),
            Body::Publish(Publish {
                published: vec![b.clone(), a.clone()],
                ..Publish::default()
            }),
            closing(OUTCOME_RESTORED, Some(10), 1, 10),
            closing(OUTCOME_RESTORED, Some(10), 11, 20),
            Body::Empty,
        ],
        &[segment(1, 1, 10), segment(2, 11, 20), a, b],
    );
    let (_, img) = image_with_corrupt(&h, &[6]);
    let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
    assert_eq!(p.catalogue.lost_files().count(), 0);
    assert_eq!(expected_positions(&p.catalogue, 0), 20);
}

#[test]
fn a_damaged_image_with_the_retirement_missing_still_replays_the_relist() {
    assert!(rebuilt(&[RETIRED]).loss((0, 1)).unwrap().acknowledged);
    assert!(
        rebuilt(&[MERGE, RETIRED])
            .loss((0, 1))
            .unwrap()
            .acknowledged
    );
    // With the loss record missing no valid record names the file lost.
    assert!(rebuilt(&[LOST]).loss((0, 1)).is_none());
}

/// Run 100 published and recorded lost while live, with or without a quarantine record, then rebuilt with its publish
/// record damaged.
fn lost_then_rebuilt(quarantine: bool) -> (Vec<Record>, History) {
    let out = run(100, 1, (1, 10));
    let mut b = vec![
        Body::Sealed(vec![segment(1, 1, 10)]),
        publish(vec![out.clone()], 1, Vec::new()),
    ];
    if quarantine {
        b.push(quarantined(&out));
    }
    b.extend([file_lost(&out, 1), Body::Empty]);
    let h = history(b, &[segment(1, 1, 10), out]);
    let (_, img) = image_with_corrupt(&h, &[1]);
    let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
    (p.records, h)
}

/// A rebuild publishes a lost output again with its inputs retired and then retires it: no listing (Q-7036).
#[test]
fn a_publish_restated_by_a_rebuild_before_the_retirement_lists_nothing_again() {
    let c = Catalogue::replay(&lost_then_rebuilt(false).0).unwrap();
    let f = comp_ref(100);
    assert!(c.is_lost_file(f) && !c.file(f).unwrap().is_live());
}

#[test]
fn a_rebuilt_manifest_with_any_record_damaged_again_never_lists_a_lost_file_live() {
    let f = comp_ref(100);
    for quarantine in [false, true] {
        let (mut records, h) = lost_then_rebuilt(quarantine);
        let last = records.last().unwrap().epoch;
        records.push(Record::new(last + 1, 0, T0, Body::Empty));
        let lost_at = |r: &Record| matches!(r.body, Body::LostRange(_));
        let mut retirements = 0;
        for i in 1..records.len() - 1 {
            // Without the loss record nothing names the file lost.
            if lost_at(&records[i]) {
                continue;
            }
            if let Body::Publish(p) = &records[i].body {
                retirements += usize::from(p.published.is_empty());
            }
            let h = History {
                records: records.clone(),
                files: h.files.clone(),
                ..History::default()
            };
            let (_, img) = image_with_corrupt(&h, &[i]);
            let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
            let c = Catalogue::replay(&p.records).unwrap();
            let what = format!("quarantine {quarantine}, record {i}");
            assert!(c.is_lost_file(f), "{what}");
            assert!(!c.file(f).unwrap().is_live(), "{what}");
            assert!(restored(&c).is_empty(), "{what}");
        }
        assert_eq!(retirements, 1);
    }
}

#[test]
fn a_loss_with_no_finding_of_its_files_hot_copy_is_never_offered_as_restored() {
    let in_bucket = Quarantine {
        file: merged(),
        reason: Reason::LostInBucket,
        copy_tried: CopyTried::None,
    };
    for finding in [Body::Empty, in_bucket.to_body()] {
        let mut b = bodies();
        b.truncate(LISTED as usize);
        b[QUARANTINED as usize - 1] = finding;
        let c = Catalogue::replay(&records(b)).unwrap();
        assert!(!c.is_lost_file(comp_ref(102)));
        assert!(restored(&c).is_empty());
    }
}

#[test]
fn a_loss_whose_file_is_back_is_offered_as_restored_only_while_its_hot_copy_has_no_open_finding() {
    let offered = |more| !restored(&replay(LISTED, more).unwrap()).is_empty();
    let cleared = || from_copy(comp_ref(102), QUARANTINED);
    assert!(!offered(vec![]));
    assert!(offered(vec![cleared()]));
    assert!(!offered(vec![cleared(), quarantined(&merged())]));
}

/// The clearing outlives the listing it was written for: with that listing damaged, it shows nothing about a publish
/// a rebuild restated below the retirement.
#[test]
fn a_clearing_after_a_retirement_proves_no_publish_from_before_it() {
    let out = run(100, 1, (1, 10));
    let mut b = vec![
        Body::Sealed(vec![segment(1, 1, 10)]),
        quarantined(&out),
        file_lost(&out, 1),
        publish(vec![out.clone()], 1, Vec::new()),
        publish(Vec::new(), 0, vec![out.clone()]),
        relist(out.clone()),
        from_copy(comp_ref(100), 2),
    ];
    let f = comp_ref(100);
    let state = |b: &[Body]| {
        let c = Catalogue::replay(&records(b.to_vec())).unwrap();
        let live = c.file(f).unwrap().is_live();
        (live, c.is_lost_file(f), restored(&c))
    };
    assert_eq!(state(&b), (true, false, vec![(1, 1, 10, 10)]));
    b[5] = Body::Empty;
    assert_eq!(state(&b), (false, true, vec![]));

    // Closed since: the closing record says the damaged listing was there.
    b[5] = relist(out.clone());
    b.extend([closing(OUTCOME_RESTORED, Some(10), 1, 10), Body::Empty]);
    let h = history(b, &[segment(1, 1, 10), out]);
    let (_, img) = image_with_corrupt(&h, &[5]);
    let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
    let c = Catalogue::replay(&p.records).unwrap();
    assert!(c.file(f).unwrap().is_live() && !c.is_lost_file(f));
    assert!(c.loss((0, 1)).unwrap().acknowledged);
}

/// Only the swap's own clearing shows a listing: a file read back clean was never replaced.
#[test]
fn a_restated_publish_is_no_listing_after_its_finding_was_read_back_clean() {
    let out = run(100, 1, (1, 10));
    let clean = Body::Acknowledgement(Acknowledgement {
        outcome: Some(OUTCOME_READS_CLEAN),
        seen: vec![Corruption::File {
            file: comp_ref(100),
            epoch: 2,
        }],
        ..Default::default()
    });
    let c = Catalogue::replay(&records(vec![
        Body::Sealed(vec![segment(1, 1, 10)]),
        quarantined(&out),
        file_lost(&out, 1),
        publish(vec![out], 1, Vec::new()),
        clean,
    ]))
    .unwrap();
    assert!(c.is_lost_file(comp_ref(100)));
    assert!(restored(&c).is_empty());
}

/// The restated publish lists nothing; the listing after the second loss does, and its clearing record stays with it.
#[test]
fn a_listing_after_a_restated_publish_keeps_its_own_epoch_when_its_finding_is_cleared() {
    let out = run(100, 1, (1, 10));
    let retire = || publish(Vec::new(), 0, vec![out.clone()]);
    let c = Catalogue::replay(&records(vec![
        Body::Sealed(vec![segment(1, 1, 10)]),
        quarantined(&out),
        file_lost(&out, 1),
        publish(vec![out.clone()], 1, Vec::new()),
        file_lost(&out, 1),
        retire(),
        relist(out.clone()),
        from_copy(comp_ref(100), 2),
    ]))
    .unwrap();
    assert!(!c.is_lost_file(comp_ref(100)));
    assert_eq!(restored(&c), vec![(1, 1, 10, 10)]);
}

/// The swap's clearing record is written after the listing, so it shows the listing where the records before it are
/// damaged and the loss is not closed yet.
#[test]
fn a_rebuild_keeps_a_file_back_whose_loss_is_open_when_its_publish_and_retirement_are_damaged() {
    let mut b = bodies();
    b.truncate(CLOSED as usize - 1);
    b.push(Body::Empty);
    let h = history(b, &[segment(1, 1, 10), segment(2, 11, 20), merged()]);
    for corrupt in [vec![MERGE], vec![RETIRED], vec![MERGE, RETIRED]] {
        let at: Vec<usize> = corrupt.iter().map(|e| *e as usize - 1).collect();
        let (_, img) = image_with_corrupt(&h, &at);
        let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
        let c = Catalogue::replay(&p.records).unwrap();
        let f = comp_ref(102);
        assert!(!c.is_lost_file(f), "{corrupt:?}");
        assert!(c.file(f).unwrap().is_live(), "{corrupt:?}");
        assert_eq!(restored(&c), vec![(1, 1, 20, 20)], "{corrupt:?}");
    }
}

#[test]
fn every_record_of_a_file_lost_and_listed_again_is_read_back_by_both_parsers() {
    let records = records(bodies());
    let bytes = manifest_bytes(&records);
    let image = kvik_files::image::read(&bytes, &STORE_ID).unwrap();
    assert!(image.records().eq(&records));
    let log = read_manifest(&bytes, &STORE_ID).unwrap();
    assert_eq!(log.records.len(), records.len());
    assert_eq!(log.valid_end as usize, bytes.len());
    let lost: Vec<&LostRange> = log.lost_ranges().collect();
    let Body::LostRange(want) = &records[LOST as usize - 1].body else {
        panic!("not the lost range");
    };
    assert_eq!(lost, [want]);
}
