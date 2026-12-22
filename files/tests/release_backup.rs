//! Backup design 3.3 and I-6: the six rows the release check adds for a store with a backup, against the model's
//! rule (`kvik_model::backup_release`) as the oracle.

mod support;

use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::desc::{FileClass, FileDescription};
use kvik_files::record::{
    AckedLoss, Acknowledgement, Body, OUTCOME_REBUILT_IN_PLACE, Publish, Rebuild, Record, Restated,
};
use kvik_files::release::{Backup, Evidence, Held};
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::manifest::LossCause;
use kvik_model::backup_release as model;
use proptest::prelude::*;
use support::release::*;
use support::*;

/// Early enough that the hold from a copy ends before the device read-back of `case()`.
const COPY_AT: i64 = PUBLISHED_AT + DAY / 4;
const EARLY: i64 = 5 * DAY;

const UP: Backup = Backup {
    attached: true,
    uploaded_through: 4,
    stalled: false,
};

fn copy_body(d: &FileDescription) -> Body {
    CopyVerified {
        file: d.clone(),
        tier: Tier::Deep,
        copy: DeepCopy {
            size: 1,
            sha256: [7; 32],
            restatement: 0,
        },
    }
    .to_body()
}

fn seg1() -> FileDescription {
    segment(1, 1, 10)
}

fn add(k: &mut Case, epoch: u64, at: Option<i64>, body: Body) {
    k.c.apply(&Record::new(epoch, 0, at.unwrap_or(0), body))
        .unwrap();
    if let Some(at) = at {
        k.written_at.insert(epoch, at);
    }
}

/// `case()` with segment 1 copied at epoch 3 and its holder at epoch 4, and `UP` attached.
fn backed() -> Case {
    let mut k = case();
    add(&mut k, 3, Some(COPY_AT), copy_body(&seg1()));
    add(&mut k, 4, Some(COPY_AT), copy_body(&holder()));
    k.backup = Some(UP);
    k
}

/// A log-scoped loss over positions 3..=5 of segment 1 at `epoch`, acknowledged at `epoch + 1`.
fn loss(k: &mut Case, epoch: u64) {
    let l = lost(3, 3, 5, LossCause::Corruption, false);
    add(k, epoch, Some(EARLY), Body::LostRange(l));
    let a = Acknowledgement {
        losses: vec![AckedLoss {
            identity: (0, 3),
            first: (0, 3),
            last: (0, 5),
        }],
        ..Acknowledgement::default()
    };
    add(k, epoch + 1, Some(EARLY), Body::Acknowledgement(a));
}

#[test]
fn a_segment_and_its_holder_copied_and_uploaded_past_the_hold_are_released() {
    assert_eq!(check(&backed(), 1), Ok((0, 1)));
}

#[test]
fn each_backup_row_holds_alone() {
    let with = |b: Backup| {
        let mut k = backed();
        k.backup = Some(b);
        k
    };
    let no_copy = |of: FileDescription| {
        let mut k = case();
        add(&mut k, 3, Some(COPY_AT), copy_body(&of));
        k.backup = Some(UP);
        k
    };
    let mut late = backed();
    add(&mut late, 5, Some(case().clocks.now), copy_body(&holder()));
    let mut late_holder = case();
    add(&mut late_holder, 3, Some(COPY_AT), copy_body(&seg1()));
    add(
        &mut late_holder,
        4,
        Some(case().clocks.now - DAY),
        copy_body(&holder()),
    );
    late_holder.backup = Some(UP);
    let mut unknown = case();
    add(&mut unknown, 3, None, copy_body(&seg1()));
    add(&mut unknown, 4, Some(COPY_AT), copy_body(&holder()));
    unknown.backup = Some(UP);
    let mut lost_above = backed();
    loss(&mut lost_above, 5);
    let rows: Vec<(&str, Case, Held)> = vec![
        (
            "detached",
            with(Backup {
                attached: false,
                ..UP
            }),
            Held::BackupDetached,
        ),
        (
            "stalled",
            with(Backup {
                stalled: true,
                ..UP
            }),
            Held::UploadStalled,
        ),
        (
            "segment not copied",
            no_copy(holder()),
            Held::NotCopied(seg_ref(1)),
        ),
        (
            "holder not copied",
            no_copy(seg1()),
            Held::HolderNotCopied(holder().file_ref()),
        ),
        (
            "holder copy above the mark",
            with(Backup {
                uploaded_through: 3,
                ..UP
            }),
            Held::NotUploaded,
        ),
        ("loss record above the mark", lost_above, Held::NotUploaded),
        ("hold from the holder's copy", late_holder, Held::Hold),
        ("copy time unknown", unknown, Held::Hold),
    ];
    for (name, k, want) in rows {
        assert_eq!(check(&k, 1), Err(want), "{name}");
    }
    // A second fresh record keeps the first epoch, so a later copy does not move the segment's figure.
    assert_eq!(check(&late, 1), Ok((0, 1)));
}

fn at(mark: u64) -> Option<Backup> {
    Some(Backup {
        uploaded_through: mark,
        ..UP
    })
}

fn publish_body(published: Vec<FileDescription>, retired: Vec<FileDescription>) -> Body {
    Body::Publish(Publish {
        left_out: Vec::new(),
        layouts: published.iter().map(layout_of).collect(),
        published,
        retired,
    })
}

#[test]
fn the_second_of_two_live_holders_holds_until_its_copy_is_at_or_below_the_mark() {
    let mut k = case();
    let other = compacted(101, FileClass::Current, (1, 5), &[seg_ref(1)]);
    add(
        &mut k,
        3,
        Some(PUBLISHED_AT),
        publish_body(vec![other.clone()], vec![]),
    );
    k.expected = 25;
    let key = (other.file_ref(), other.hash);
    k.evidence.at_publish.insert(key);
    let fresh = *device(&mut k);
    k.evidence.device.insert(key, fresh);
    add(&mut k, 4, Some(COPY_AT), copy_body(&seg1()));
    add(&mut k, 5, Some(COPY_AT), copy_body(&holder()));
    k.backup = at(6);
    assert_eq!(
        check(&k, 1),
        Err(Held::HolderNotCopied(other.file_ref())),
        "not copied"
    );
    add(&mut k, 6, Some(COPY_AT), copy_body(&other));
    k.backup = at(5);
    assert_eq!(
        check(&k, 1),
        Err(Held::NotUploaded),
        "copied above the mark"
    );
    k.backup = at(6);
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

/// Q-7100: with no live holder the release rests on the lost-file record, so that record must be in the bucket.
#[test]
fn a_segment_under_a_retired_lost_file_holds_until_the_lost_file_record_is_at_or_below_the_mark() {
    let mut k = case();
    add(&mut k, 3, Some(COPY_AT), copy_body(&seg1()));
    add(
        &mut k,
        4,
        Some(PUBLISHED_AT),
        Body::LostRange(file_lost(&holder())),
    );
    add(
        &mut k,
        5,
        Some(PUBLISHED_AT),
        publish_body(vec![], vec![holder()]),
    );
    k.expected = 0;
    k.evidence = Evidence::default();
    k.backup = at(3);
    assert_eq!(check(&k, 1), Err(Held::NotUploaded));
    k.backup = at(5);
    let r = release_in(&k, 0, 1).unwrap();
    assert!(r.under_file_loss());
}

#[test]
fn a_loss_widened_by_a_second_record_above_the_mark_holds() {
    let mut k = backed();
    loss(&mut k, 5);
    let wider = lost(3, 3, 7, LossCause::Corruption, true);
    add(&mut k, 7, Some(EARLY), Body::LostRange(wider));
    let a = Acknowledgement {
        losses: vec![AckedLoss {
            identity: (0, 3),
            first: (0, 3),
            last: (0, 7),
        }],
        ..Acknowledgement::default()
    };
    add(&mut k, 8, Some(EARLY), Body::Acknowledgement(a));
    k.backup = at(6);
    assert_eq!(check(&k, 1), Err(Held::NotUploaded));
    k.backup = at(8);
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

/// #15: the fold keeps `published` at or below `deep_verified_at`, so only a direct `record_copy` reaches this row.
#[test]
fn a_publishing_record_above_the_mark_holds_when_the_copy_epochs_are_below_it() {
    let mut k = case();
    let copy = DeepCopy {
        size: 1,
        sha256: [7; 32],
        restatement: 0,
    };
    k.c.record_copy(seg_ref(1), Tier::Deep, copy.clone(), 1);
    k.c.record_copy(holder().file_ref(), Tier::Deep, copy, 1);
    k.backup = at(1);
    assert_eq!(check(&k, 1), Err(Held::NotUploaded));
}

/// Q-11452: a verified mark set without a record does not stop the next fresh record from setting the copy epoch.
#[test]
fn a_fresh_record_after_a_bare_verified_mark_sets_the_copy_epoch() {
    let mut k = case();
    k.c.mark_verified(seg_ref(1), Tier::Deep);
    add(&mut k, 3, Some(COPY_AT), copy_body(&seg1()));
    add(&mut k, 4, Some(COPY_AT), copy_body(&holder()));
    k.backup = Some(UP);
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn a_loss_record_at_or_below_the_mark_releases() {
    let mut k = backed();
    loss(&mut k, 5);
    k.backup = Some(Backup {
        uploaded_through: 5,
        ..UP
    });
    let r = release_in(&k, 0, 1).unwrap();
    assert!(r.over_log_loss());
}

#[test]
fn a_rebuild_clears_the_copy_until_a_fresh_record_copies_it_again() {
    let mut k = backed();
    add(&mut k, 5, Some(COPY_AT), Body::Rebuild(Rebuild::default()));
    k.backup = Some(Backup {
        uploaded_through: 8,
        ..UP
    });
    assert_eq!(check(&k, 1), Err(Held::NotCopied(seg_ref(1))));
    add(&mut k, 6, Some(COPY_AT), copy_body(&seg1()));
    assert_eq!(
        check(&k, 1),
        Err(Held::HolderNotCopied(holder().file_ref()))
    );
    add(&mut k, 7, Some(COPY_AT), copy_body(&holder()));
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

/// Q-11452: the copy recorded before a restatement is of the file as it was, so neither it nor its epoch counts.
#[test]
fn a_segment_rebuilt_in_place_is_not_released_until_its_new_object_is_copied() {
    let mut k = case();
    let segs = vec![seg1(), segment(2, 11, 20), segment(3, 21, 30)];
    let mut rebuilt = seg1();
    rebuilt.hash = [9; 32];
    k.c = Catalogue::default();
    k.written_at.clear();
    add(&mut k, 1, Some(DAY), Body::Sealed(segs));
    add(&mut k, 2, Some(DAY), copy_body(&seg1()));
    let six = Acknowledgement {
        outcome: Some(OUTCOME_REBUILT_IN_PLACE),
        restated: Some(Restated {
            restatement: 1,
            description: rebuilt.clone(),
        }),
        ..Acknowledgement::default()
    };
    add(&mut k, 3, Some(DAY), Body::Acknowledgement(six));
    let publish = publish_body(vec![holder()], vec![]);
    add(&mut k, 4, Some(PUBLISHED_AT), publish);
    add(&mut k, 5, Some(COPY_AT), copy_body(&holder()));
    k.backup = at(9);
    assert_eq!(check(&k, 1), Err(Held::NotCopied(seg_ref(1))));
    let copy = CopyVerified {
        file: rebuilt,
        tier: Tier::Deep,
        copy: DeepCopy {
            size: 1,
            sha256: [8; 32],
            restatement: 1,
        },
    };
    add(&mut k, 6, Some(COPY_AT), copy.to_body());
    k.backup = at(5);
    assert_eq!(check(&k, 1), Err(Held::NotUploaded));
    k.backup = at(6);
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn a_store_without_a_backup_is_not_held_by_the_backup_rows() {
    let mut k = backed();
    k.backup = None;
    assert_eq!(check(&k, 1), Ok((0, 1)));
    assert_eq!(check(&case(), 1), Ok((0, 1)));
}

/// One event of a generated history after `case()`'s two records.
#[derive(Clone, Debug)]
enum Event {
    /// A fresh copy-verified record of segment 1 (`true`) or the holder, written at the time of that index.
    Copy(bool, usize),
    Rebuild,
    Loss,
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        3 => (any::<bool>(), 0usize..4).prop_map(|(s, t)| Event::Copy(s, t)),
        1 => Just(Event::Rebuild),
        1 => Just(Event::Loss),
    ]
}

fn backup() -> impl Strategy<Value = Backup> {
    (any::<bool>(), any::<bool>(), 0u64..14).prop_map(|(attached, stalled, uploaded_through)| {
        Backup {
            attached,
            uploaded_through,
            stalled,
        }
    })
}

/// The case after `events`, and the model's view of it built from the events alone.
fn play(events: &[Event], b: Backup) -> (Case, model::Segment) {
    let mut k = case();
    let now = k.clocks.now;
    // Started at `now`, so the read-back passes exactly when the hold has.
    device(&mut k).started_at = now;
    let times = [Some(COPY_AT), Some(now - DAY), Some(now - 7 * DAY), None];
    let mut s = model::Segment {
        copy: None,
        holder_copies: vec![None],
        records: vec![Some(1), Some(2)],
        origin: Some(PUBLISHED_AT),
    };
    let mut epoch = 3;
    // One loss identity: a second record of it would have to extend the first.
    let mut lost = false;
    for e in events {
        match e {
            Event::Copy(seg, t) => {
                let d = if *seg { seg1() } else { holder() };
                add(&mut k, epoch, times[*t], copy_body(&d));
                let slot = if *seg {
                    &mut s.copy
                } else {
                    &mut s.holder_copies[0]
                };
                slot.get_or_insert(model::Rec {
                    epoch,
                    at: times[*t],
                });
                epoch += 1;
            }
            Event::Rebuild => {
                add(
                    &mut k,
                    epoch,
                    Some(EARLY),
                    Body::Rebuild(Rebuild::default()),
                );
                s.copy = None;
                s.holder_copies = vec![None];
                epoch += 1;
            }
            Event::Loss if !lost => {
                lost = true;
                loss(&mut k, epoch);
                s.records.push(Some(epoch));
                epoch += 2;
            }
            Event::Loss => {}
        }
    }
    k.backup = Some(b);
    (k, s)
}

fn as_model(h: &Held) -> Option<model::ReleaseHeld> {
    use model::ReleaseHeld as M;
    Some(match h {
        Held::BackupDetached => M::Detached,
        Held::UploadStalled => M::Stalled,
        Held::NotCopied(_) => M::NotCopied,
        Held::HolderNotCopied(_) => M::HolderNotCopied,
        Held::NotUploaded => M::NotUploaded,
        Held::Hold => M::Hold,
        _ => return None,
    })
}

fn model_backup(b: Backup) -> model::Backup {
    model::Backup {
        attached: b.attached,
        uploaded_through: b.uploaded_through,
        stalled: b.stalled,
    }
}

proptest! {
    #[test]
    fn the_release_check_agrees_with_the_models_backup_rule(
        events in proptest::collection::vec(event(), 0..8),
        b in backup(),
    ) {
        let (k, s) = play(&events, b);
        let after = i64::try_from(WEEK.as_nanos()).unwrap();
        let want = model::release_holds(model_backup(b), &s, k.clocks.now, Some(after));
        match check(&k, 1) {
            Ok(_) => prop_assert!(want.is_empty(), "released; the model holds {want:?}"),
            Err(h) => {
                let m = as_model(&h);
                prop_assert!(m.is_some_and(|m| want.contains(&m)), "held {h:?}; the model holds {want:?}");
            }
        }
    }

    #[test]
    fn nothing_the_bucket_does_not_hold_is_released_under_any_backup_state(
        events in proptest::collection::vec(event(), 0..8),
        b in backup(),
    ) {
        let (k, s) = play(&events, b);
        if check(&k, 1).is_ok() {
            let up = |e: u64| e <= b.uploaded_through;
            prop_assert!(b.attached && !b.stalled);
            prop_assert!(s.copy.is_some_and(|c| up(c.epoch)));
            prop_assert!(s.holder_copies.iter().all(|c| c.is_some_and(|c| up(c.epoch))));
            prop_assert!(s.records.iter().all(|r| r.is_some_and(up)));
        }
    }
}
