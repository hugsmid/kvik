//! Which live compacted files hold a listed segment in full, so that damage to it loses nothing (self-repair A1.3).

mod support;

use kvik_files::damage::Damaged;
use kvik_files::desc::FileRef;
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
