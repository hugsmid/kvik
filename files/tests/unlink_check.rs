//! When a moved file's hot copy may go (`unlink_check`, `spec.md` §10 invariant 29).

mod support;

use std::time::Duration;

use kvik_files::catalogue::Catalogue;
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileClass, FileDescription, FileRef};
use kvik_files::moves::{MoveFacts, MoveHeld, SecondCheck, unlink_check};
use kvik_files::record::{Body, Publish, Record};
use kvik_files::residence::{RELEASED_NO_COPY, RESIDES_COLD, RESIDES_HOT, Residence};
use proptest::prelude::*;
use support::*;

const HOUR: Duration = Duration::from_secs(3_600);
const NS: Duration = Duration::from_nanos(1);

fn residence(d: &FileDescription, residence: u8) -> Body {
    Residence {
        segments: vec![d.clone()],
        residence,
    }
    .to_body()
}

/// Segments 1 to 3 and file 5 over segment 1; segment 1 and file 5 moved to cold with no cold mark, segment 2 on hot.
fn moved() -> Catalogue {
    let five = compacted(5, FileClass::Current, (1, 9), &[seg_ref(1)]);
    let mut c = Catalogue::new();
    for body in [
        Body::Sealed(vec![
            segment(1, 1, 9),
            segment(2, 10, 19),
            segment(3, 20, 29),
        ]),
        Body::Publish(Publish {
            published: vec![five.clone()],
            layouts: vec![layout_of(&five)],
            ..Publish::default()
        }),
        residence(&segment(1, 1, 9), RESIDES_COLD),
        residence(&five, RESIDES_COLD),
    ] {
        push(&mut c, body);
    }
    c
}

fn push(c: &mut Catalogue, body: Body) {
    c.apply(&Record::new(c.last_epoch() + 1, 0, T0, body))
        .unwrap();
}

fn all_hold(damaged: &Damaged) -> MoveFacts<'_> {
    MoveFacts {
        damaged,
        manifest_held: false,
        cold_available: true,
        irreversible: true,
        leases_clear: true,
        since_move: HOUR * 2,
        grace: HOUR,
        second: Some(SecondCheck {
            age: HOUR,
            cache_dropped: true,
            matched: true,
        }),
    }
}

fn check(c: &Catalogue, f: FileRef, change: impl FnOnce(&mut MoveFacts)) -> Result<(), MoveHeld> {
    let damaged = Damaged::of([], c);
    let mut facts = all_hold(&damaged);
    change(&mut facts);
    unlink_check(c, f, &facts)
}

#[test]
fn the_hot_copy_goes_once_every_precondition_holds() {
    let c = moved();
    assert!(c.file(seg_ref(1)).unwrap().verified.is_empty());
    assert_eq!(check(&c, seg_ref(1), |_| {}), Ok(()));
    assert_eq!(check(&c, comp_ref(5), |_| {}), Ok(()));
    let at_the_grace = |x: &mut MoveFacts| {
        x.since_move = HOUR;
        x.second.as_mut().unwrap().age = Duration::ZERO;
    };
    assert_eq!(check(&c, seg_ref(1), at_the_grace), Ok(()));
}

#[test]
fn each_missing_precondition_keeps_the_hot_copy_alone() {
    let c = moved();
    let f = seg_ref(1);
    assert_eq!(
        check(&c, f, |x| x.manifest_held = true),
        Err(MoveHeld::Manifest)
    );
    assert_eq!(check(&c, seg_ref(2), |_| {}), Err(MoveHeld::NotResident));
    let damaged = Damaged::of([f], &c);
    assert_eq!(
        unlink_check(&c, f, &all_hold(&damaged)),
        Err(MoveHeld::Damaged)
    );
    assert_eq!(
        check(&c, f, |x| x.cold_available = false),
        Err(MoveHeld::ColdUnavailable)
    );
    assert_eq!(
        check(&c, f, |x| x.since_move = HOUR - NS),
        Err(MoveHeld::Grace)
    );
    assert_eq!(
        check(&c, f, |x| x.irreversible = false),
        Err(MoveHeld::NotIrreversible)
    );
    assert_eq!(
        check(&c, f, |x| x.second = None),
        Err(MoveHeld::SecondCheck)
    );
    assert_eq!(
        check(&c, f, |x| x.second.as_mut().unwrap().matched = false),
        Err(MoveHeld::SecondCheck)
    );
    assert_eq!(
        check(&c, f, |x| x.second.as_mut().unwrap().cache_dropped = false),
        Err(MoveHeld::SecondCheck)
    );
}

#[test]
fn a_failed_lease_listing_holds() {
    assert_eq!(
        check(&moved(), seg_ref(1), |x| x.leases_clear = false),
        Err(MoveHeld::Lease)
    );
}

#[test]
fn a_second_read_back_started_inside_the_grace_does_not_count() {
    let c = moved();
    for age in [HOUR + NS, HOUR * 2, HOUR * 3, Duration::MAX] {
        assert_eq!(
            check(&c, seg_ref(1), |x| x.second.as_mut().unwrap().age = age),
            Err(MoveHeld::SecondCheck),
            "{age:?}"
        );
    }
}

#[test]
fn a_retired_or_returned_file_is_not_resident() {
    let mut c = moved();
    push(
        &mut c,
        Body::Publish(Publish {
            retired: vec![segment(1, 1, 9)],
            ..Publish::default()
        }),
    );
    let five = c.file(comp_ref(5)).unwrap().description.clone();
    push(&mut c, residence(&five, RESIDES_HOT));
    assert_eq!(check(&c, seg_ref(1), |_| {}), Err(MoveHeld::NotResident));
    assert_eq!(check(&c, comp_ref(5), |_| {}), Err(MoveHeld::NotResident));
    assert_eq!(check(&c, seg_ref(77), |_| {}), Err(MoveHeld::NotResident));
}

#[test]
fn a_released_segment_is_not_resident() {
    let mut c = moved();
    push(&mut c, residence(&segment(1, 1, 9), RELEASED_NO_COPY));
    assert_eq!(check(&c, seg_ref(1), |_| {}), Err(MoveHeld::NotResident));
}

#[test]
fn moved_at_is_this_manifests_epoch_for_a_carried_move() {
    let mut c = Catalogue::new();
    c.apply(&Record::new(2, 0, T0, Body::Sealed(vec![segment(1, 1, 9)])))
        .unwrap();
    assert_eq!(c.moved_at(seg_ref(1)), None);
    let carried = |epoch, old, to| {
        let mut r = Record::new(epoch, 0, T0, residence(&segment(1, 1, 9), to));
        r.old_epoch = Some(old);
        r
    };
    c.apply(&carried(3, 900, RESIDES_COLD)).unwrap();
    assert_eq!(c.moved_at(seg_ref(1)), Some(3));
    c.apply(&carried(4, 700, RESIDES_HOT)).unwrap();
    assert_eq!(
        c.moved_at(seg_ref(1)),
        Some(3),
        "an earlier move folded later"
    );
    c.apply(&carried(5, 950, RESIDES_HOT)).unwrap();
    assert_eq!(c.moved_at(seg_ref(1)), Some(5));
}

proptest! {
    #[test]
    fn the_first_missing_precondition_is_the_one_named(
        held in any::<bool>(), resident in any::<bool>(), damaged in any::<bool>(), cold in any::<bool>(),
        irreversible in any::<bool>(), leases in any::<bool>(),
        since in 0u64..12, grace in 0u64..8,
        second in proptest::option::of((0u64..12, any::<bool>(), any::<bool>())),
    ) {
        let c = moved();
        let f = seg_ref(if resident { 1 } else { 2 });
        let damaged_set = Damaged::of(damaged.then_some(f), &c);
        let s = Duration::from_secs;
        let facts = MoveFacts {
            damaged: &damaged_set,
            manifest_held: held,
            cold_available: cold,
            irreversible,
            leases_clear: leases,
            since_move: s(since),
            grace: s(grace),
            second: second.map(|(age, cache_dropped, matched)| SecondCheck { age: s(age), cache_dropped, matched }),
        };
        let proven = second.is_some_and(|(age, dropped, matched)| dropped && matched && since >= grace + age);
        let want = [
            (!held, MoveHeld::Manifest),
            (resident, MoveHeld::NotResident),
            (!damaged, MoveHeld::Damaged),
            (cold, MoveHeld::ColdUnavailable),
            (since >= grace, MoveHeld::Grace),
            (irreversible, MoveHeld::NotIrreversible),
            (leases, MoveHeld::Lease),
            (proven, MoveHeld::SecondCheck),
        ].into_iter().find(|(ok, _)| !ok).map_or(Ok(()), |(_, h)| Err(h));
        prop_assert_eq!(unlink_check(&c, f, &facts), want);
    }
}
