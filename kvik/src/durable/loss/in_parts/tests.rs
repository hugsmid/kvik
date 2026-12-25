use std::sync::Arc;

use super::super::{Served, tests::record};
use super::*;
use crate::durable::tree::tests::a_find;

/// A batch of positions `first..=last`, which lies at ten times its first.
fn batch(first: u64, last: u64) -> ReadEvent {
    let at = |sequence| LogPos {
        generation: 0,
        sequence,
    };
    ReadEvent::Batch(kvik_log::reader::ReadBatch {
        file_id: 1,
        offset: 10 * first,
        first: at(first),
        last: at(last),
        commit_time: 0,
        content: kvik_log::content::BatchContent {
            first_sequence: first,
            received_at: 0,
            items: Vec::new(),
        },
    })
}

fn out(latch: &Latch, recorded: &Arc<[LostRange]>) -> Vec<(u64, u64)> {
    let left_out = latch.left_out(recorded, Served::AsMet);
    let spans = left_out.log().iter();
    spans.map(|(a, z)| (a.sequence, z.sequence)).collect()
}

#[test]
fn a_range_cut_by_the_end_of_a_part_is_noted_once_the_scan_has_passed_it() {
    let latch = Latch::default();
    let recorded: Arc<[LostRange]> = [record(10, 10, 19), record(30, 30, 39)].into();
    let mut scan = InParts::default();
    let changes = latch.changes();
    scan.take(&latch, &recorded, &[batch(1, 9), batch(10, 12)]);
    scan.take(&latch, &recorded, &[batch(13, 14)]);
    assert_eq!(latch.changes(), changes, "inside it");
    // A gap of the first range ends the log's part of it; the second is entered.
    scan.take(&latch, &recorded, &[batch(20, 29), batch(30, 34)]);
    assert_eq!(latch.changes(), changes + 1);
    assert_eq!(out(&latch, &recorded), [(15, 19), (30, 39)]);
    scan.take(&latch, &recorded, &[batch(35, 45)]);
    assert_eq!(latch.changes(), changes + 2, "its last position read");
    assert_eq!(out(&latch, &recorded), [(15, 19)]);
    scan.end(&latch, &recorded);
    assert_eq!(latch.changes(), changes + 2);
}

#[test]
fn a_batch_on_the_last_position_of_a_range_is_noted_with_those_before_it_at_once() {
    let latch = Latch::default();
    let recorded: Arc<[LostRange]> = [record(10, 10, 19)].into();
    let mut scan = InParts::default();
    let changes = latch.changes();
    scan.take(&latch, &recorded, &[batch(10, 18)]);
    scan.take(&latch, &recorded, &[batch(19, 19)]);
    assert_eq!(latch.changes(), changes + 1);
    assert_eq!(out(&latch, &recorded), []);
}

#[test]
fn a_scan_that_ends_inside_a_range_notes_what_it_read() {
    let latch = Latch::default();
    let recorded: Arc<[LostRange]> = [record(10, 10, 19)].into();
    let mut scan = InParts::default();
    scan.take(&latch, &recorded, &[batch(10, 12)]);
    scan.end(&latch, &recorded);
    assert_eq!(out(&latch, &recorded), [(13, 19)]);
}

#[test]
fn a_batch_taken_away_while_the_scan_is_in_its_range_is_not_noted() {
    let latch = Latch::default();
    let recorded: Arc<[LostRange]> = [record(10, 10, 19)].into();
    latch.read_events(&recorded, &[batch(10, 12)]);
    let mut scan = InParts::default();
    scan.take(&latch, &recorded, &[batch(10, 12)]);
    latch.read_lost([&a_find(0, 10, 12)]);
    scan.end(&latch, &recorded);
    assert_eq!(out(&latch, &recorded), [(10, 19)]);
}
