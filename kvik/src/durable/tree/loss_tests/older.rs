//! Stores whose roots an older build wrote: with a count of the recorded losses in the four bytes that now hold a hash,
//! or from before there was one, with zeros there (`format-tree.md` T.12 Losses).

use super::again::{assert_run, recorded_once};
use super::*;

/// The floors of the root over three runs of a store whose roots have `lost` and `format_minor` as given.
fn floors(mut st: Store, boot: u8, (lost, minor): (u32, u16)) -> [u64; 4] {
    rewrite_roots(&st, |r| {
        r.lost = lost;
        r.header.format_minor = minor;
    });
    let written = root(&st);
    assert_eq!((written.lost, written.header.format_minor), (lost, minor));
    let mut out = [written.floor; 4];
    for floor in &mut out[1..] {
        let at = format!("{lost} of minor {minor}");
        assert_run(&mut st, boot, &at);
        *floor = root(&st).floor;
    }
    out
}

#[test]
fn a_root_of_an_older_count_is_discarded_once_and_then_kept() {
    // As a build that counted wrote it, that build over a region it had read whole, and one from before the field.
    for bytes in [(1, 1), (0, 1), (0, 0)] {
        let name = format!("older-recorded-{}-{}", bytes.0, bytes.1);
        let (mut st, _, boot, _) = recorded_once(&name, Start::SameBoot);
        assert_run(&mut st, boot, "written over the loss");
        let floors = floors(st, boot, bytes);
        assert!(floors[1] > floors[0], "{bytes:?}: {floors:?}");
        assert!(floors[1..].iter().all(|f| *f == floors[1]), "{floors:?}");
    }
}

#[test]
fn a_root_of_an_older_build_over_no_loss_is_kept() {
    for minor in [0, 1] {
        let st = whole(&format!("older-whole-{minor}"));
        let floors = floors(st, 1, (0, minor));
        assert_eq!(floors, [floors[0]; 4], "of minor {minor}");
    }
}

#[test]
fn a_reader_takes_facts_over_an_older_count_until_the_writer_has_discarded_it() {
    let (mut st, _, boot, _) = recorded_once("older-reader", Start::SameBoot);
    assert_run(&mut st, boot, "written over the loss");
    assert!(day(&st, &reader(&st)).2 > 0);
    rewrite_roots(&st, |r| r.lost = 1);
    let (got, want, used) = day(&st, &reader(&st));
    assert_eq!((&got, used), (&want, 0));
}
