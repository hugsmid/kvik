//! Which live compacted files hold a listed segment in full, so that damage to it loses nothing.

mod support;

use kvik_files::bucket_loss::held_elsewhere;
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileClass, FileRef};
use kvik_files::record::{Body, Publish, Record};
use kvik_files::release::covering;
use support::release::*;
use support::*;

fn by(k: &Case, segment: u64) -> Option<Vec<FileRef>> {
    let range = k.c.file(seg_ref(segment)).unwrap().description.range;
    let damaged = Damaged::of(k.damaged.iter().copied(), &k.c);
    covering(&k.c, range.unwrap(), &damaged)
}

#[test]
fn a_compacted_segment_is_covered_by_its_live_holder() {
    let k = case();
    assert_eq!(by(&k, 1), Some(vec![holder().file_ref()]));
    assert_eq!(by(&k, 2), Some(vec![holder().file_ref()]));
}

#[test]
fn a_segment_above_the_compacted_prefix_is_not_covered() {
    assert_eq!(by(&case(), 3), None);
}

#[test]
fn a_damaged_holder_covers_nothing() {
    let mut k = case();
    k.damaged.insert(holder().file_ref());
    assert_eq!(by(&k, 1), None);
}

/// The release lets a retired lost file stand for a holder (Q-7636); no fact is held by one.
#[test]
fn a_retired_lost_file_covers_nothing_though_the_release_passes() {
    let k = lost_case(PUBLISHED_AT, true);
    assert_eq!(check(&k, 1), Ok((0, 1)));
    assert_eq!(by(&k, 1), None);
}

/// A retired file still recorded lost held facts of the range that no live file need hold.
#[test]
fn a_segment_a_retired_lost_file_meets_is_not_held_elsewhere_though_a_live_file_covers_it() {
    let d = compacted(300, FileClass::Current, (1, 10), &[seg_ref(1)]);
    let held = |mut k: Case, epoch| {
        let p = Publish {
            left_out: Vec::new(),
            published: vec![d.clone()],
            retired: vec![],
            layouts: vec![layout_of(&d)],
        };
        let r = Record::new(epoch, 0, LOST_AT, Body::Publish(p));
        k.c.apply(&r).unwrap();
        held_elsewhere(&k.c, seg_ref(1))
    };
    assert!(held(case(), 3));
    assert!(!held(lost_case(LOST_AT, true), 5));
}
