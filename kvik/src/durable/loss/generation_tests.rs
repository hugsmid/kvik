//! A region in a segment of the generation before a restore: found in that generation, up to what its segment can have
//! lost (spec §3 Recovery rule 2, §8 Restore).

use kvik_log::content::{BatchContent, Item};
use kvik_log::facts::{FactFlags, FactRow, Quality, Value as LogValue};
use kvik_log::reader::{ReadBatch, ReadEvent};
use kvik_log::scan::{InvalidRegion, LossCause as ScanCause};
use kvik_log::writer::Position as LogPos;

use super::*;
use crate::time::Timestamp;

fn at(generation: u32, sequence: u64) -> LogPos {
    LogPos {
        generation,
        sequence,
    }
}

/// The batch `first..=last` of `generation`, committed at `1000 * generation + first`.
fn batch(generation: u32, first: u64, last: u64) -> ReadEvent {
    let commit_time = i64::from(generation) * 1_000 + first as i64;
    let row = |t| {
        Item::Fact(FactRow {
            series_id: 1,
            t,
            quality: Quality::Good,
            flags: FactFlags::default(),
            value: LogValue::F64(1.0f64.to_bits()),
            changed_at: None,
        })
    };
    ReadEvent::Batch(ReadBatch {
        file_id: 1,
        offset: 0,
        first: at(generation, first),
        last: at(generation, last),
        commit_time,
        content: BatchContent {
            first_sequence: first,
            received_at: commit_time,
            items: (first..=last).map(|s| row(s as i64)).collect(),
        },
    })
}

/// A region of segment 1 between the sequences `before` and `after`, its segment holding none past `through`; the
/// mark is in generation 1.
fn region(
    generation: u32,
    (before, after): (Option<u64>, Option<u64>),
    through: Option<u64>,
) -> ReadEvent {
    ReadEvent::Corruption {
        file_id: 1,
        generation,
        earlier: generation == 0,
        region: InvalidRegion {
            start: 100,
            end: 164,
            last_sequence_before: before,
            first_sequence_after: after,
            cause: ScanCause::Corruption,
        },
        through,
    }
}

/// The one find of `events`, read to `durable`: its report's range, its closed range and its commit times.
type Found = (
    (LogPos, LogPos),
    (LogPos, LogPos),
    (Option<i64>, Option<i64>),
);

fn found(events: &[ReadEvent], durable: LogPos) -> Option<Found> {
    let mut f = Finder::default();
    let mut v = f.apply(events, durable);
    assert!(v.len() <= 1, "{v:?}");
    let find = v.pop()?;
    let l = &f.found()[0];
    assert_eq!(l.identity, l.first.unwrap());
    assert_eq!((find.report.first, find.report.last), (l.first, l.last));
    let ns = |t: Option<Timestamp>| t.map(|t| t.0);
    Some((
        (log_pos(l.first.unwrap()), log_pos(l.last.unwrap())),
        find.closed,
        (ns(l.commit_time_before), ns(l.commit_time_after)),
    ))
}

/// Both ranges of a find that is closed where it is reported.
fn exact(g: u32, first: u64, last: u64) -> [(LogPos, LogPos); 2] {
    [(at(g, first), at(g, last)); 2]
}

fn ranges(f: Option<Found>) -> [(LogPos, LogPos); 2] {
    let (report, closed, _) = f.expect("a loss");
    [report, closed]
}

#[test]
fn a_region_of_an_older_generation_past_the_new_ones_last_position_is_found() {
    let events = [
        batch(0, 1, 40),
        region(0, (Some(40), None), Some(45)),
        batch(1, 1, 5),
    ];
    assert_eq!(ranges(found(&events, at(1, 5))), exact(0, 41, 45));
    let closed = [
        batch(0, 1, 40),
        region(0, (Some(40), Some(44)), Some(50)),
        batch(0, 44, 50),
    ];
    assert_eq!(ranges(found(&closed, at(1, 5))), exact(0, 41, 43));
}

#[test]
fn a_region_of_an_older_generation_is_reported_in_it_at_its_start_middle_and_end() {
    for new in [3, 500] {
        for (events, first, last) in [
            (
                vec![region(0, (None, Some(5)), Some(20)), batch(0, 5, 20)],
                1,
                4,
            ),
            (
                vec![
                    batch(0, 1, 10),
                    region(0, (None, Some(15)), Some(20)),
                    batch(0, 15, 20),
                ],
                11,
                14,
            ),
            (
                vec![
                    batch(0, 1, 10),
                    region(0, (Some(10), Some(15)), Some(20)),
                    batch(0, 15, 20),
                ],
                11,
                14,
            ),
            (
                vec![batch(0, 1, 10), region(0, (Some(10), None), Some(20))],
                11,
                20,
            ),
        ] {
            let events: Vec<_> = events.into_iter().chain([batch(1, 1, new)]).collect();
            assert_eq!(
                ranges(found(&events, at(1, new))),
                exact(0, first, last),
                "{new}"
            );
        }
    }
}

#[test]
fn an_open_ended_region_of_an_older_generation_ends_at_its_segments_last_position_not_at_the_mark()
{
    let region = || region(0, (Some(10), None), Some(20));
    for events in [
        vec![batch(0, 1, 10), region()],
        vec![batch(0, 1, 10), region(), batch(0, 21, 30)],
        vec![batch(0, 1, 10), region(), batch(1, 1, 300)],
    ] {
        assert_eq!(ranges(found(&events, at(1, 300))), exact(0, 11, 20));
    }
    // A part of a read that ends in the older generation has its last position there, below the region.
    let part = [batch(0, 1, 10), region()];
    assert_eq!(ranges(found(&part, at(0, 10))), exact(0, 11, 20));
}

/// Q-13337.
#[test]
fn an_open_ended_region_of_an_older_generation_with_no_known_end_is_closed_at_the_next_batch_of_it()
{
    let open = |through| region(0, (Some(10), None), through);
    for through in [None, Some(90)] {
        let events = [batch(0, 1, 10), open(through), batch(0, 15, 20)];
        assert_eq!(ranges(found(&events, at(1, 300))), exact(0, 11, 14));
    }
    let next = [batch(0, 1, 10), open(None), batch(0, 11, 20)];
    assert_eq!(
        found(&next, at(1, 300)),
        None,
        "the next batch follows on: no position is lost"
    );
}

/// The mark's generation is the region's to say: a part of a read may end before it (Q-13337).
#[test]
fn a_part_of_a_read_that_ends_in_the_older_generation_reports_an_open_ended_region_as_one_of_an_older_generation()
 {
    let part = [
        batch(0, 1, 10),
        region(0, (Some(10), None), None),
        batch(0, 15, 20),
    ];
    assert_eq!(ranges(found(&part, at(0, 20))), exact(0, 11, 14));
    assert_eq!(ranges(found(&part[..2], at(0, 10))), exact(0, 11, 11));
}

/// Q-13337.
#[test]
fn an_open_ended_region_of_an_older_generation_with_nothing_after_it_is_its_first_position_alone() {
    let events = [
        batch(0, 1, 10),
        region(0, (Some(10), None), None),
        batch(1, 40, 60),
    ];
    assert_eq!(ranges(found(&events[..2], at(1, 300))), exact(0, 11, 11));
    assert_eq!(ranges(found(&events, at(1, 300))), exact(0, 11, 11));
}

#[test]
fn a_region_at_the_head_of_the_new_generation_starts_at_its_first_position_not_after_the_old_ones_last()
 {
    let events = [
        batch(0, 1, 40),
        region(1, (None, Some(4)), None),
        batch(1, 4, 60),
    ];
    assert_eq!(ranges(found(&events, at(1, 60))), exact(1, 1, 3));
    // Its last position below the old generation's last: no find at all before.
    let open = [batch(0, 1, 40), region(1, (None, None), None)];
    assert_eq!(ranges(found(&open, at(1, 6))), exact(1, 1, 6));
}

#[test]
fn a_region_wholly_past_a_restored_end_is_no_loss() {
    for (before, after) in [(None, None), (None, Some(50)), (Some(43), None)] {
        let events = [
            batch(0, 1, 40),
            region(0, (before, after), Some(40)),
            batch(1, 1, 60),
        ];
        assert_eq!(found(&events, at(1, 60)), None, "{before:?} {after:?}");
    }
    let across = [batch(0, 1, 30), region(0, (Some(30), Some(50)), Some(40))];
    assert_eq!(ranges(found(&across, at(1, 60))), exact(0, 31, 40));
}

#[test]
fn a_loss_takes_no_commit_time_from_a_batch_of_another_generation() {
    let times = |events: &[ReadEvent]| found(events, at(1, 90)).unwrap().2;
    let old = |after: ReadEvent| {
        [
            batch(0, 1, 40),
            region(0, (Some(40), None), Some(40 + 1)),
            after,
        ]
    };
    assert_eq!(times(&old(batch(1, 42, 60))), (Some(1), None));
    assert_eq!(times(&old(batch(0, 42, 60))), (Some(1), Some(42)));
    let head = [
        batch(0, 1, 40),
        region(1, (None, Some(41)), None),
        batch(1, 41, 90),
    ];
    assert_eq!(times(&head), (None, Some(1_041)));
}
