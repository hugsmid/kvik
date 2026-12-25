//! The last segments of an earlier generation gone whole: what they held up to the generation's known end is lost, once
//! (`spec.md` §3 Recovery rule 2, Q-13639).

use kvik_log::fs::{Fs, OpenMode};
use kvik_log::name::SegmentName;
use kvik_log::reader::{LogReader, ReaderError};
use kvik_log::setaside::{RestoredEnd, SetAside};
use kvik_log::writer::Position;

use super::lost_tail::*;
use super::rig::*;

const HEAD: u64 = 64;

/// Every event `r` gives in parts of `part` items, over two rounds.
fn in_parts(r: &mut LogReader, part: usize) -> (Vec<Seen>, Vec<Span>) {
    let mut events = Vec::new();
    for _ in 0..2 {
        loop {
            let (u, more) = r.refresh_some(part).unwrap();
            events.extend(u.events);
            if !more {
                break;
            }
        }
    }
    seen(&events)
}

fn is_missing(log: &Log, file: u64) {
    match log.reader().refresh() {
        Err(ReaderError::SegmentMissing { file_id }) => assert_eq!(file_id, file),
        got => panic!("{got:?}"),
    }
}

/// `log` without its last segment of generation 0, listed in the manifest or not, and what that one held.
fn listed(log: impl FnOnce(&Rig)) -> (Log, u64, u64) {
    let (r, set_aside) = restored_log(0);
    let whole = Log::of((Rig::on(r.fs.snapshot(), cfg(), None), set_aside.clone()));
    let old = segments(&r, 0)[4];
    let l = whole.layout(old);
    log(&r);
    remove(&r, old);
    (Log::of((r, set_aside)), l.first(), l.last())
}

#[test]
fn a_missing_last_segment_of_an_older_generation_is_lost_to_its_restored_end_once() {
    for aside in [0, 3] {
        let log = log(aside);
        let n = log.segments(0)[4];
        let l = log.layout(n);
        log.remove(n);
        let (whole, spans) = log.read();
        assert_eq!(
            missing(&whole),
            [Lost(0, l.first(), Some(l.last() - aside))]
        );
        assert_eq!(spans, [(n.file_id, HEAD, HEAD)]);
        for part in [1, 2, 5, usize::MAX] {
            let got = in_parts(&mut log.reader(), part);
            assert_eq!(got, (whole.clone(), spans.clone()), "parts of {part}");
        }
    }
    let clean = twice_restored();
    let mut want = Vec::new();
    let all = clean.copy();
    for g in [0, 1] {
        let log = clean.copy();
        let n = *log.segments(g).last().unwrap();
        let l = log.layout(n);
        log.remove(n);
        all.remove(n);
        let lost = Lost(g, l.first(), Some(l.last()));
        assert_eq!(log.missing(), [lost]);
        want.push(lost);
    }
    assert_eq!(all.missing(), want);
}

#[test]
fn a_missing_last_segment_of_a_restored_store_with_nothing_written_since_is_reported_once() {
    let (r, set_aside) = restored_log(0);
    let mut files = sealed_files(&r);
    files.retain(|(n, _)| n.generation == 0);
    let start = generation_start(set_aside.through_of(0).unwrap());
    let log = Log::of((restored_from(&files, start, cfg()), set_aside));
    let n = log.segments(0)[4];
    let l = log.layout(n);
    log.remove(n);
    let (all, spans) = in_parts(&mut log.reader(), 3);
    assert_eq!(missing(&all), [Lost(0, l.first(), Some(l.last()))]);
    assert!(!log.looks_whole(&mut log.reader(), &[]));
    assert!(log.looks_whole(&mut log.reader(), &spans));
}

#[test]
fn two_missing_last_segments_are_one_range() {
    let log = log(0);
    let old = log.segments(0);
    let want = [Lost(
        0,
        log.layout(old[3]).first(),
        Some(log.layout(old[4]).last()),
    )];
    log.remove(old[3]);
    log.remove(old[4]);
    let (all, spans) = log.read();
    assert_eq!(missing(&all), want);
    assert_eq!(spans, [(old[3].file_id, HEAD, HEAD)]);
}

/// A copy counts as absent to a lookup and to a pass.
#[test]
fn a_lookup_over_a_last_segment_that_is_a_copy_of_another_is_incomplete_until_its_positions_are_taken_as_lost()
 {
    let log = log(0);
    let old = log.segments(0);
    let copy = log.bytes(old[3]);
    let last = log.layout(old[4]);
    log.remove(old[4]);
    let path = log_path(&old[4].to_string());
    let f = log.fs.open(&path, OpenMode::CreateNew).unwrap();
    f.write_at(&copy, 0).unwrap();
    f.sync_all().unwrap();
    let (all, spans) = log.read();
    assert_eq!(missing(&all), [Lost(0, last.first(), Some(last.last()))]);
    assert_eq!(spans, [(old[4].file_id, HEAD, HEAD)]);
    let mut r = log.reader();
    for _ in 0..2 {
        assert!(!log.looks_whole(&mut r, &[]));
        assert!(log.looks_whole(&mut r, &[(old[4].file_id, HEAD, HEAD)]));
    }
}

#[test]
fn a_generation_with_no_segment_left_is_lost_from_its_first_position() {
    let log = twice_restored();
    let last = log.layout(*log.segments(1).last().unwrap()).last();
    for n in log.segments(1) {
        log.remove(n);
    }
    let (all, spans) = log.read();
    assert_eq!(missing(&all), [Lost(1, 1, Some(last))]);
    assert!(!log.looks_whole(&mut log.reader(), &[]));
    assert!(log.looks_whole(&mut log.reader(), &spans));
}

#[test]
fn a_damaged_segment_before_a_missing_last_one_covers_both_once() {
    for fill in [Fill::Ones, Fill::Zeros, Fill::Cut] {
        for k in [0, 2] {
            let log = log(0);
            let old = log.segments(0);
            let last = log.layout(old[4]).last();
            log.remove(old[4]);
            let (held, _) = log.damage_from(old[3], k, fill);
            let (all, spans) = in_parts(&mut log.reader(), 2);
            assert_eq!(missing(&all), [Lost(0, held + 1, Some(last))]);
            assert_eq!(spans.len(), 1);
            assert!(!log.looks_whole(&mut log.reader(), &[]));
            assert!(log.looks_whole(&mut log.reader(), &spans));
        }
    }
}

#[test]
fn a_missing_last_segment_past_the_restored_end_loses_nothing() {
    let log = log(12);
    let old = log.segments(0);
    assert_eq!(
        log.set_aside.through_of(0).unwrap(),
        log.layout(old[3]).last()
    );
    log.remove(old[4]);
    assert_eq!(log.missing(), []);
    assert!(log.looks_whole(&mut log.reader(), &[]));
}

#[test]
fn a_missing_last_segment_a_restore_recorded_as_lost_is_not_reported_again() {
    let clean = log(0);
    let old = clean.segments(0);
    let (four, five) = (clean.layout(old[3]), clean.layout(old[4]));
    let log = clean.copy();
    log.remove(old[4]);
    log.record_lost(old[4].file_id, five.first(), five.last());
    assert_eq!(log.missing(), []);
    assert!(log.looks_whole(&mut log.reader(), &[]));
    // The one before it is missing too, with the restored end known or not.
    log.remove(old[3]);
    for set_aside in [log.set_aside.clone(), SetAside::default()] {
        let mut log = log.copy();
        log.set_aside = set_aside;
        let (all, spans) = log.read();
        assert_eq!(missing(&all), [Lost(0, four.first(), Some(four.last()))]);
        assert!(!log.looks_whole(&mut log.reader(), &[]));
        assert!(log.looks_whole(&mut log.reader(), &spans));
    }
    // Lost positions on both sides of the recorded ones.
    let log = clean.copy();
    let two = clean.layout(old[2]);
    for n in &old[2..] {
        log.remove(*n);
    }
    log.record_lost(old[3].file_id, four.first(), four.last());
    let (all, spans) = log.read();
    let want = [
        Lost(0, two.first(), Some(two.last())),
        Lost(0, five.first(), Some(five.last())),
    ];
    assert_eq!(missing(&all), want);
    assert_eq!(spans.len(), 2);
    for k in [0, 1] {
        assert!(!log.looks_whole(&mut log.reader(), &spans[k..=k]));
    }
    assert!(log.looks_whole(&mut log.reader(), &spans));
}

#[test]
fn a_listed_last_segment_that_is_absent_is_missing() {
    let mut last = 0;
    let (log, ..) = listed(|r| {
        last = segments(r, 0)[4].file_id;
        list_sealed(r, segments(r, 0)[4]);
    });
    is_missing(&log, last);
    assert!(!log.looks_whole(&mut log.reader(), &[]));
}

#[test]
fn a_released_last_segment_is_no_loss() {
    for ranged in [true, false] {
        let (log, _, last) = listed(|_| {});
        let old = log.segments(0);
        let gone = SegmentName {
            file_id: old[3].file_id + 1,
            ..old[3]
        };
        assert_eq!(log.missing().len(), 1);
        for whole in [false, true] {
            let log = log.copy();
            let mut released: Vec<_> = vec![(gone, if ranged { last } else { 0 })];
            if whole {
                old.iter().for_each(|&n| log.remove(n));
                released.extend(old.iter().map(|&n| (n, 1)));
            }
            record_released(&log.fs, &released, ranged);
            assert_eq!(log.missing(), [], "ranged {ranged}, all {whole}");
            assert!(log.looks_whole(&mut log.reader(), &[]));
        }
    }
}

#[test]
fn a_missing_last_segment_with_no_known_end_is_not_reported() {
    let mut log = log(0);
    log.set_aside = SetAside::default();
    log.remove(log.segments(0)[4]);
    assert_eq!(log.missing(), []);
    assert!(log.looks_whole(&mut log.reader(), &[]));
}

#[test]
fn a_reader_placed_past_an_older_generation_does_not_report_its_end() {
    let log = twice_restored();
    let last = *log.segments(0).last().unwrap();
    let end = log.layout(last).last();
    log.remove(last);
    let at = |generation, sequence| Position {
        generation,
        sequence,
    };
    for after in [at(1, 0), at(1, 1), at(1, 5), at(2, 1)] {
        let mut r = log.reader();
        assert!(r.start_from(after).unwrap(), "{after:?}");
        let events = r.refresh().unwrap().events;
        assert_eq!(missing(&seen(&events).0), [], "{after:?}");
    }
    // Inside the missing segment: what lies above the place.
    let first = log.layout(log.segments(0)[3]).last() + 1;
    for after in [first - 3, first - 1, first, end - 1, end] {
        let mut r = log.reader();
        assert!(r.start_from(at(0, after)).unwrap());
        let events = r.refresh().unwrap().events;
        let from = first.max(after + 1);
        let want: &[Seen] = if from <= end {
            &[Lost(0, from, Some(end))]
        } else {
            &[]
        };
        assert_eq!(missing(&seen(&events).0), want, "{after}");
    }
}

#[test]
fn a_reader_brought_to_a_position_before_a_missing_end_reports_it_once_it_goes_on() {
    let log = log(0);
    let n = log.segments(0)[4];
    let l = log.layout(n);
    log.remove(n);
    let mut r = log.reader();
    let upto = Position {
        generation: 0,
        sequence: l.first() - 1,
    };
    let (u, more) = r.refresh_upto(usize::MAX, upto).unwrap();
    assert_eq!((missing(&seen(&u.events).0), more), (vec![], false));
    let events = r.refresh().unwrap().events;
    let want = [Lost(0, l.first(), Some(l.last()))];
    assert_eq!(missing(&seen(&events).0), want);
    assert_eq!(r.refresh().unwrap().events, []);
}

#[test]
fn a_lookup_over_a_missing_last_segment_is_incomplete_until_it_is_taken_as_lost() {
    let log = log(0);
    let mut early = log.reader();
    assert!(log.looks_whole(&mut early, &[]));
    log.remove(log.segments(0)[4]);
    let (_, spans) = log.read();
    let mut r = log.reader();
    for _ in 0..2 {
        assert!(!log.looks_whole(&mut r, &[]));
        assert!(log.looks_whole(&mut r, &spans));
    }
    // It took facts from the segment that is gone (Q-1066).
    assert!(!log.looks_whole(&mut early, &spans));
    // Served from elsewhere.
    let end = log.set_aside.through_of(0).unwrap();
    for (through, whole) in [(end - 1, false), (end, true)] {
        let mut r = log.reader();
        r.serve_through(&[(0, through)].into());
        assert_eq!(log.looks_whole(&mut r, &[]), whole);
    }
}

/// A restore from generation 0 again sets all of generation 1 aside.
#[test]
fn the_missing_end_of_a_generation_set_aside_whole_loses_nothing() {
    let mut log = twice_restored();
    let end = log.set_aside.through_of(0).unwrap();
    let at = |generation| RestoredEnd {
        generation,
        end: (0, end),
    };
    log.set_aside = SetAside::new(vec![at(2), at(1)]);
    log.remove(*log.segments(1).last().unwrap());
    assert_eq!(log.missing(), []);
}
