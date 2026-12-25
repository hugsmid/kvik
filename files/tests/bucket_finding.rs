//! The fold of a copy judged lost or damaged in the bucket (`format.md` A.14 `0x26` reasons 3 and 4), and the
//! positions lost with it (Q-12777, Q-12783).

mod support;

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use kvik_files::bucket_loss::lost_with;
use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::corruption::Corruption;
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileClass, FileDescription, FileRef};
use kvik_files::image::read;
use kvik_files::layout::CompactedLayout;
use kvik_files::lost::{Refused, lost_range_check_with};
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::rebuild::{Place, plan};
use kvik_files::record::{AckedLoss, Acknowledgement, Body, OUTCOME_RESTORED, Publish, Record};
use kvik_files::release::{Backup, Held};
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::manifest::{LossCause, LostRange};
use support::rebuild::{image_with_corrupt, input};
use support::release::*;
use support::*;

fn finding(d: &FileDescription, reason: Reason) -> Body {
    Quarantine {
        file: d.clone(),
        reason,
        copy_tried: CopyTried::Deep,
    }
    .to_body()
}

fn copy(d: &FileDescription) -> Body {
    CopyVerified {
        file: d.clone(),
        tier: Tier::Deep,
        copy: DeepCopy {
            size: 1,
            sha256: d.hash,
            restatement: 0,
        },
    }
    .to_body()
}

fn seg() -> FileDescription {
    segment(1, 1, 10)
}

fn numbered(bodies: Vec<Body>) -> Vec<Record> {
    bodies
        .into_iter()
        .zip(1u64..)
        .map(|(b, e)| Record::new(e, 0, T0 + e as i64, b))
        .collect()
}

fn fold(bodies: Vec<Body>) -> Catalogue {
    Catalogue::replay(&numbered(bodies)).unwrap()
}

fn at(epoch: u64) -> Corruption {
    Corruption::File {
        file: seg_ref(1),
        epoch,
    }
}

#[test]
fn a_file_judged_lost_in_the_bucket_is_no_longer_verified_in_deep_and_keeps_its_copy_record() {
    for reason in [Reason::LostInBucket, Reason::DamagedInDeep] {
        let c = fold(vec![
            Body::Sealed(vec![seg()]),
            copy(&seg()),
            finding(&seg(), reason),
        ]);
        let e = c.file(seg_ref(1)).unwrap();
        assert!(!e.verified.contains(&Tier::Deep), "{reason:?}");
        assert_eq!(e.deep_verified_at, None);
        assert!(e.deep.is_some() && c.has_backup());
        assert_eq!(c.bucket_finding(seg_ref(1)), Some((3, reason)));
        assert_eq!(c.hot_finding(seg_ref(1)), None);
        assert_eq!(c.quarantined().get(&seg_ref(1)), Some(&3));
    }
}

#[test]
fn a_finding_about_the_hot_file_leaves_its_copy_verified() {
    let c = fold(vec![
        Body::Sealed(vec![seg()]),
        copy(&seg()),
        finding(&seg(), Reason::DamagedOnHot),
        copy(&seg()),
    ]);
    let e = c.file(seg_ref(1)).unwrap();
    assert_eq!(e.deep_verified_at, Some(2));
    assert_eq!(c.bucket_finding(seg_ref(1)), None);
    assert_eq!(c.hot_finding(seg_ref(1)), Some(3), "a copy settles none");
}

#[test]
fn a_later_copy_record_settles_a_bucket_finding_and_leaves_its_alert() {
    let c = fold(vec![
        Body::Sealed(vec![seg()]),
        copy(&seg()),
        finding(&seg(), Reason::DamagedInDeep),
        finding(&seg(), Reason::LostInBucket),
        copy(&seg()),
    ]);
    let e = c.file(seg_ref(1)).unwrap();
    assert!(e.verified.contains(&Tier::Deep));
    assert_eq!(e.deep_verified_at, Some(5));
    assert_eq!(c.bucket_finding(seg_ref(1)), None);
    assert!(c.quarantined().is_empty() && Damaged::of([], &c).is_empty());
    let alerts: Vec<_> = c.corruptions().collect();
    assert_eq!(alerts, vec![(at(3), false), (at(4), false)]);
}

#[test]
fn a_bucket_finding_settled_by_a_copy_record_names_no_kept_file() {
    let c = fold(vec![
        Body::Sealed(vec![seg()]),
        copy(&seg()),
        finding(&seg(), Reason::LostInBucket),
        copy(&seg()),
    ]);
    assert!(!c.cleared(&at(3)));
}

/// Whatever the order, the identity epochs decide: a finding of 4, its copy record of 3 or 5 carried after it.
#[test]
fn a_copy_record_older_than_the_finding_settles_nothing() {
    for (copy_epoch, open) in [(3, true), (5, false)] {
        for copy_first in [true, false] {
            let mut carried = [
                (copy(&seg()), copy_epoch),
                (finding(&seg(), Reason::LostInBucket), 4),
            ];
            if !copy_first {
                carried.reverse();
            }
            let mut c = fold(vec![Body::Sealed(vec![seg()])]);
            for ((b, old), e) in carried.into_iter().zip(10u64..) {
                let mut r = Record::new(e, 0, T0, b);
                r.old_epoch = Some(old);
                c.apply(&r).unwrap();
            }
            let want = open.then_some((4, Reason::LostInBucket));
            assert_eq!(c.bucket_finding(seg_ref(1)), want, "{copy_epoch}");
            assert_eq!(c.quarantined().contains_key(&seg_ref(1)), open);
        }
    }
}

#[test]
fn a_finding_carried_after_the_copy_record_that_settles_it_leaves_the_mark() {
    let mut c = fold(vec![Body::Sealed(vec![seg()]), Body::Empty, copy(&seg())]);
    let mut r = Record::new(9, 0, T0, finding(&seg(), Reason::LostInBucket));
    r.old_epoch = Some(2);
    c.apply(&r).unwrap();
    let e = c.file(seg_ref(1)).unwrap();
    assert!(e.verified.contains(&Tier::Deep));
    assert_eq!(e.deep_verified_at, Some(3));
}

#[test]
fn a_rebuilt_manifest_settles_a_bucket_finding_as_the_manifest_it_replaces() {
    let s2 = segment(2, 11, 20);
    for settled in [false, true] {
        let mut two = vec![copy(&seg()), finding(&seg(), Reason::LostInBucket)];
        if settled {
            two.push(copy(&seg()));
        }
        let mut b = vec![Body::Sealed(vec![seg()]), Body::Sealed(vec![s2.clone()])];
        b.extend(two);
        b.push(Body::Empty);
        b.push(Body::Empty);
        let h = History {
            records: numbered(b),
            files: vec![local(&seg(), Place::Hot), local(&s2, Place::Hot)],
            losses: vec![],
            mark_file_id: 3,
        };
        let (_, img) = image_with_corrupt(&h, &[1]);
        let p = plan(&input(&img, &h), &FakeVerifier::default()).unwrap();
        let want = (!settled).then_some((4, Reason::LostInBucket));
        assert_eq!(p.catalogue.bucket_finding(seg_ref(1)), want);
        let e = p.catalogue.file(seg_ref(1)).unwrap();
        assert!(e.deep.is_some() && !e.verified.contains(&Tier::Deep));
    }
}

#[test]
fn a_segment_whose_object_is_lost_is_not_released() {
    let mut k = case();
    let mut add = |epoch, body| {
        let when = PUBLISHED_AT + DAY / 4;
        k.c.apply(&Record::new(epoch, 0, when, body)).unwrap();
        k.written_at.insert(epoch, when);
        k.backup = Some(Backup {
            attached: true,
            uploaded_through: epoch,
            stalled: false,
        });
        check(&k, 1)
    };
    add(3, copy(&holder())).unwrap_err();
    assert_eq!(add(4, copy(&seg())), Ok((0, 1)));
    let lost = add(5, finding(&seg(), Reason::LostInBucket));
    assert_eq!(lost, Err(Held::NotCopied(seg_ref(1))));
    assert_eq!(add(6, copy(&seg())), Ok((0, 1)));
}

fn compact(out: &FileDescription) -> Body {
    Body::Publish(Publish {
        left_out: Vec::new(),
        published: vec![out.clone()],
        retired: vec![],
        layouts: vec![layout_of(out)],
    })
}

/// Segments 1 to 3 over 1–30, and compacted file 100 over 5–12 or as `range` says.
fn held_by(range: (u64, u64), rest: Vec<Body>) -> Catalogue {
    let mut b = vec![
        Body::Sealed(vec![seg(), segment(2, 11, 20), segment(3, 21, 30)]),
        compact(&compacted(100, FileClass::Current, range, &[seg_ref(1)])),
    ];
    b.extend(rest);
    fold(b)
}

const WHOLE: ((u32, u64), (u32, u64)) = ((0, 1), (0, 10));

#[test]
fn positions_another_live_file_holds_are_not_lost() {
    let c = held_by((1, 10), vec![]);
    assert_eq!(lost_with(&c, seg_ref(1), |f| f == comp_ref(100)), vec![]);
    let none = lost_with(&c, seg_ref(1), |_| false);
    assert_eq!(none, vec![WHOLE], "the holder is on no disk");
    assert_eq!(
        lost_with(&c, seg_ref(1), |f| f == seg_ref(1)),
        vec![WHOLE],
        "a file does not hold for itself"
    );
    assert_eq!(lost_with(&c, comp_ref(100), |f| f == seg_ref(1)), vec![]);
}

#[test]
fn an_evicted_files_own_positions_are_lost_in_runs() {
    let c = held_by((4, 6), vec![]);
    let others = |f: FileRef| f != seg_ref(1);
    let runs = vec![((0, 1), (0, 3)), ((0, 7), (0, 10))];
    assert_eq!(lost_with(&c, seg_ref(1), others), runs);
    let c = held_by(
        (4, 6),
        vec![Body::LostRange(lost(
            9,
            9,
            12,
            LossCause::Corruption,
            false,
        ))],
    );
    let runs = vec![((0, 1), (0, 3)), ((0, 7), (0, 8))];
    assert_eq!(lost_with(&c, seg_ref(1), others), runs, "recorded already");
}

#[test]
fn a_damaged_holder_still_holds() {
    let h = compacted(100, FileClass::Current, (1, 10), &[seg_ref(1)]);
    let damaged = finding(&h, Reason::DamagedOnHot);
    let c = held_by((1, 10), vec![damaged.clone()]);
    let others = |f: FileRef| f != seg_ref(1);
    assert_eq!(lost_with(&c, seg_ref(1), others), vec![]);
    let gone = LostRange {
        positions: Some(10),
        file_id: 100,
        ..lost(1, 1, 10, LossCause::Corruption, false)
    };
    let c = held_by((1, 10), vec![damaged, Body::LostRange(gone)]);
    assert_eq!(
        lost_with(&c, seg_ref(1), others),
        vec![WHOLE],
        "until it is recorded lost"
    );
    let own = lost_with(&c, comp_ref(100), |_| false);
    assert_eq!(own, vec![], "its own loss is recorded");
}

#[test]
fn positions_restored_in_full_and_lost_again_are_lost() {
    let loss = Body::LostRange(lost(3, 3, 5, LossCause::Corruption, false));
    let restored = Body::Acknowledgement(Acknowledgement {
        losses: vec![AckedLoss {
            identity: (0, 3),
            first: (0, 3),
            last: (0, 5),
        }],
        outcome: Some(OUTCOME_RESTORED),
        restored: Some(3),
        ..Acknowledgement::default()
    });
    let again = Body::LostRange(lost(3, 1, 10, LossCause::LostInBucket, true));
    let b = [Body::Sealed(vec![seg()]), loss, restored, again];
    let lost_at = |n: usize| lost_with(&fold(b[..n].to_vec()), seg_ref(1), |_| false);
    assert_eq!(lost_at(2), vec![((0, 1), (0, 2)), ((0, 6), (0, 10))]);
    assert_eq!(lost_at(3), vec![WHOLE]);
    assert_eq!(lost_at(4), vec![]);
}

/// A log-scoped range over the lost file's positions would name those the other file of its run holds.
#[test]
fn a_file_of_the_same_run_still_holds_the_positions_of_a_lost_file() {
    let run = [100, 101].map(|id| compacted(id, FileClass::Current, (1, 10), &[seg_ref(1)]));
    let layouts = run.iter().map(|d| CompactedLayout {
        run_id: 7,
        run_count: 2,
        ..layout_of(d)
    });
    let publish = Body::Publish(Publish {
        left_out: Vec::new(),
        layouts: layouts.collect(),
        published: run.to_vec(),
        retired: vec![],
    });
    let mut b = vec![Body::Sealed(vec![seg()]), publish];
    b.push(finding(&run[0], Reason::LostInBucket));
    let sibling = |f: FileRef| f == comp_ref(101);
    assert_eq!(lost_with(&fold(b.clone()), comp_ref(100), sibling), vec![]);
    b.push(Body::LostRange(LostRange {
        positions: Some(5),
        file_id: 101,
        ..lost(1, 1, 10, LossCause::Corruption, false)
    }));
    assert_eq!(
        lost_with(&fold(b), comp_ref(100), sibling),
        vec![WHOLE],
        "until it is recorded lost"
    );
}

#[test]
fn a_file_with_only_a_bucket_finding_is_not_damaged_locally_and_one_with_both_is() {
    let bucket = [Reason::DamagedInDeep, Reason::LostInBucket];
    let f = seg_ref(1);
    let sets = |b: Vec<Body>| {
        let c = fold([vec![Body::Sealed(vec![seg()]), copy(&seg())], b].concat());
        let held = Damaged::of([], &c).contains(&f);
        (
            c.local_finding(f),
            held,
            Damaged::local([], &c).contains(&f),
        )
    };
    for local in [Reason::DamagedOnHot, Reason::DamagedOnCold] {
        let one = vec![finding(&seg(), local)];
        assert_eq!(sets(one.clone()), (Some((3, local)), true, true));
        for b in bucket {
            for (first, second) in [(local, b), (b, local)] {
                let mut both = vec![finding(&seg(), first), finding(&seg(), second)];
                let at = if first == local { 3 } else { 4 };
                let want = (Some((at, local)), true, true);
                assert_eq!(sets(both.clone()), want, "{first:?} {second:?}");
                both.push(copy(&seg()));
                assert_eq!(sets(both), want, "a copy settles no local finding");
            }
        }
    }
    for b in bucket {
        let mut one = vec![finding(&seg(), b)];
        assert_eq!(sets(one.clone()), (None, true, false), "{b:?}");
        one.push(copy(&seg()));
        assert_eq!(sets(one), (None, false, false), "{b:?} settled");
    }
    let c = fold(vec![Body::Sealed(vec![seg()])]);
    assert!(Damaged::local([f], &c).contains(&f), "marked in this run");
}

#[test]
fn a_loss_is_refused_over_positions_a_file_with_only_a_bucket_finding_holds() {
    let damaged = compacted(100, FileClass::Current, (1, 10), &[seg_ref(1)]);
    let other = compacted(101, FileClass::Revision, (5, 12), &[seg_ref(1), seg_ref(2)]);
    for (reason, holds) in [
        (Reason::DamagedOnHot, false),
        (Reason::DamagedOnCold, false),
        (Reason::DamagedInDeep, true),
        (Reason::LostInBucket, true),
    ] {
        let c = fold(vec![
            Body::Sealed(vec![seg(), segment(2, 11, 20)]),
            compact(&damaged),
            compact(&other),
            finding(&other, reason),
        ]);
        let none = BTreeSet::new();
        let marked = Damaged::local([comp_ref(100)], &c);
        let got = lost_range_check_with(&c, (0, 1), (0, 10), &none, &marked, &none, false);
        let refused = Err(Refused::FileHolds(comp_ref(101)));
        assert_eq!(got == refused, holds, "{reason:?}: {got:?}");
        assert!(holds || got.is_ok(), "{reason:?}: {got:?}");
    }
}

fn golden_records() -> Vec<Record> {
    numbered(vec![
        Body::Sealed(vec![seg(), segment(2, 11, 20)]),
        copy(&seg()),
        copy(&segment(2, 11, 20)),
        finding(&seg(), Reason::LostInBucket),
        finding(&segment(2, 11, 20), Reason::DamagedInDeep),
        copy(&seg()),
    ])
}

#[test]
fn the_bucket_finding_golden_file_is_what_the_generator_writes_and_folds_as_it_shows() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/bucket-finding.manifest");
    let bytes = manifest_bytes(&golden_records());
    if std::env::var_os("KVIK_BLESS_GOLDEN").is_some() {
        fs::write(&path, &bytes).unwrap();
    }
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let img = read(&bytes, &STORE_ID).unwrap();
    assert!(!img.torn && !img.is_corrupt());
    let back: Vec<Record> = img.records().cloned().collect();
    assert_eq!(back, golden_records());
    let c = Catalogue::replay(&back).unwrap();
    assert_eq!(c.bucket_finding(seg_ref(1)), None);
    assert_eq!(c.file(seg_ref(1)).unwrap().deep_verified_at, Some(6));
    assert_eq!(
        c.bucket_finding(seg_ref(2)),
        Some((5, Reason::DamagedInDeep))
    );
    assert_eq!(c.file(seg_ref(2)).unwrap().deep_verified_at, None);
}
