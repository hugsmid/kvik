//! Where a loss at the end of a segment ends (Q-12742), and the holes that are no part of one (Q-7515).

use std::path::Path;
use std::sync::atomic::AtomicBool;

use kvik_log::batch::SegmentIdentity;
use kvik_log::reader::ReadEvent;
use kvik_log::scan::{InvalidRegion, LossCause, ScanLimit, scan};
use kvik_log::writer::Position as LogPos;

use super::*;
use crate::durable::restore::open_tests::{Rig, emit, gauge};
use crate::durable::scan::scan_below;
use kvik_backup::fake::block_on;

fn at(sequence: u64) -> LogPos {
    LogPos {
        generation: 0,
        sequence,
    }
}

fn region(before: u64) -> ReadEvent {
    ReadEvent::Corruption {
        file_id: 1,
        generation: 0,
        earlier: false,
        through: None,
        region: InvalidRegion {
            start: 100,
            end: 164,
            last_sequence_before: Some(before),
            first_sequence_after: None,
            cause: LossCause::Corruption,
        },
    }
}

fn hole(first: u64, last: u64) -> ReadEvent {
    ReadEvent::Hole {
        file_id: 2,
        first: at(first),
        last: at(last),
    }
}

fn noted(latch: &Latch) -> Vec<(u64, u64)> {
    latch.holes().iter().map(|h| (h.first, h.last)).collect()
}

fn range(l: &LossReport) -> (u64, u64) {
    (l.first.unwrap().sequence, l.last.unwrap().sequence)
}

#[test]
fn a_hole_after_an_open_ended_region_ends_it_and_is_noted() {
    let (mut f, latch) = (Finder::default(), Latch::default());
    let events = [region(3), hole(4, 6)];
    latch.note_holes(&events);
    let found = f.apply(&events, at(50));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].closed, (at(4), at(6)));
    assert_eq!(range(&found[0].report), (4, 6));
    assert_eq!(range(&f.found()[0]), (4, 6));
    assert_eq!(noted(&latch), [(4, 6)]);
}

/// A read tells the hole below a segment after the regions at the segment's head.
#[test]
fn a_hole_below_the_segment_of_a_region_does_not_end_it_and_is_noted() {
    let (mut f, latch) = (Finder::default(), Latch::default());
    let below = ReadEvent::Hole {
        file_id: 1,
        first: at(4),
        last: at(6),
    };
    let events = [region(3), below, hole(9, 9)];
    latch.note_holes(&events);
    let found = f.apply(&events, at(50));
    assert_eq!(range(&found[0].report), (4, 9));
    assert_eq!(noted(&latch), [(4, 6), (9, 9)]);
}

/// A long log is read in parts, and one may end at the region.
#[test]
fn a_region_that_ends_a_part_of_a_read_is_ended_by_the_next_part() {
    let (mut f, latch) = (Finder::default(), Latch::default());
    latch.note(&f.apply(&[region(3)], at(50)));
    assert_eq!(range(&latch.found()[0]), (4, 50));
    let next = [hole(4, 6)];
    let found = f.apply(&next, at(50));
    latch.narrow(&f.take_ended());
    assert!(found.is_empty());
    assert_eq!(range(&latch.found()[0]), (4, 6));
    assert_eq!(range(&f.found()[0]), (4, 6));
    // Nothing later ends it again.
    f.apply(&[hole(9, 9)], at(50));
    assert!(f.take_ended().is_empty());
}

/// The hole below the region's own segment may begin the next part.
#[test]
fn a_hole_below_a_loss_of_an_earlier_part_does_not_end_it() {
    let (mut f, latch) = (Finder::default(), Latch::default());
    latch.note(&f.apply(&[region(6)], at(50)));
    f.apply(&[hole(4, 5)], at(50));
    assert_eq!(f.take_ended(), []);
    assert_eq!(range(&f.found()[0]), (7, 50));
}

#[test]
fn a_loss_that_grew_since_it_was_noted_is_not_narrowed() {
    let (mut f, mut other, latch) = (Finder::default(), Finder::default(), Latch::default());
    latch.note(&f.apply(&[region(3)], at(50)));
    latch.note(&other.apply(&[region(3)], at(60)));
    f.apply(&[hole(4, 6)], at(50));
    latch.narrow(&f.take_ended());
    assert_eq!(range(&latch.found()[0]), (4, 60));
}

#[test]
fn a_hole_after_no_region_is_noted_once_and_is_no_loss() {
    let (mut f, latch) = (Finder::default(), Latch::default());
    for _ in 0..2 {
        latch.note_holes(&[hole(4, 6)]);
        assert!(f.apply(&[hole(4, 6)], at(50)).is_empty());
    }
    let holes = latch.holes();
    assert_eq!(holes.len(), 1);
    assert_eq!((holes[0].first, holes[0].last, holes[0].next), (4, 6, 2));
    assert!(latch.found().is_empty() && latch.closed_count() == 0);
    latch.settle_hole(&holes[0]);
    assert!(latch.holes().is_empty());
}

/// The scan below a seed stops at the first batch of the next segment, where the seed is the damaged batch's end, and
/// goes on to the mark.
#[test]
fn a_damaged_last_batch_ends_at_the_next_segments_base() {
    const SRC: &str = "source";
    let r = Rig::new();
    let s = r.open(SRC).unwrap();
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    r.seal(&s, SRC);
    let durable = || s.writer().unwrap().log().as_ref().unwrap().stats().durable;
    let mut ends = Vec::new();
    for i in 1..=3 {
        emit(&s, a, i, i as f64);
        ends.push(durable());
    }
    r.seal(&s, SRC);
    for i in 4..=6 {
        emit(&s, a, i, i as f64);
        r.seal(&s, SRC);
    }
    let mark = durable();
    block_on(s.shutdown()).unwrap();
    drop(s);
    let store_id = kvik_log::store::read_descriptor(&r.fs, Path::new(SRC))
        .unwrap()
        .store_id;
    let hurt = r.fs.paths().into_iter().find_map(|p| {
        let name = p.file_name()?.to_str()?.to_string();
        let name = kvik_log::name::SegmentName::parse(&name)?;
        let id = SegmentIdentity {
            store_id,
            file_id: name.file_id,
            generation: name.generation,
        };
        let bytes = r.fs.read(&p)?;
        let batches = scan(&bytes, &id, ScanLimit::End).ok()?.batches;
        let of = batches
            .iter()
            .find(|b| b.commit.last_sequence == ends[2].sequence)?;
        Some((p, usize::try_from(of.offset).unwrap()))
    });
    let (path, offset) = hurt.unwrap();
    r.fs.poke(&path, offset + 8, &[0xa5; 8]);
    let env = r.env();
    let lost = (ends[1].sequence + 1, ends[2].sequence);
    let look = |through| {
        let latch = Latch::default();
        let stop = AtomicBool::new(false);
        let out = scan_below(Path::new(SRC), &env, through, &latch, &stop).unwrap();
        let found: Vec<_> = latch.found().iter().map(range).collect();
        (out.unwrap().below, found)
    };
    assert_eq!(look(ends[2]), (true, vec![lost]));
    assert_eq!(look(mark), (true, vec![lost]));
    // The start's own pass has what lies above the seed.
    assert_eq!(look(ends[1]), (false, vec![]));
}
