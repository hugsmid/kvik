//! A sealed segment's name checked against its header at first use (`format.md` A.12, Q-12687).

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use super::continuity::{list_sealed, record_lost};
use super::lookup_properties::{World, seal_lists};
use super::segments_fill::{hiding, stem};
use super::*;
use crate::facts::{FactFlags, FactRow, Quality, Value};
use crate::header::{FileHeader, kind};
use crate::name::SegmentName;

pub(super) const NONE: fn(u64, u64, u64) -> bool = |_, _, _| false;

pub(super) fn all_of(series_id: u32) -> Wanted {
    Wanted {
        series_id,
        from: i64::MIN,
        to: i64::MAX,
    }
}

/// At least `sealed` sealed segments of calls of four facts, each call of a series of its own, so that a series lies
/// in one segment only; commit times differ within each segment.
pub(super) fn world(sealed: usize) -> World {
    let mut w = World::new();
    let mut k = 0u32;
    while w.sealed().len() < sealed {
        k += 1;
        if k.is_multiple_of(16) {
            std::thread::sleep(Duration::from_millis(2));
        }
        w.submit(
            (0..4)
                .map(|t| {
                    Item::Fact(FactRow {
                        series_id: k,
                        t,
                        quality: Quality::Good,
                        flags: FactFlags::default(),
                        value: Value::F64(u64::from(k)),
                        changed_at: None,
                    })
                })
                .collect(),
        );
    }
    w
}

/// A series of sealed segment `n`.
pub(super) fn series_in(w: &World, n: SegmentName) -> u32 {
    let (records, _) = seal_lists(&w.fs.read(&w.path(n)).unwrap());
    records[records.len() / 2].series_id
}

fn swap(w: &World, a: SegmentName, b: SegmentName) {
    let tmp = PathBuf::from("s/log/tmp");
    w.fs.rename(&w.path(a), &tmp).unwrap();
    w.fs.rename(&w.path(b), &w.path(a)).unwrap();
    w.fs.rename(&tmp, &w.path(b)).unwrap();
}

/// Writes a copy of `from` under the free name `to`.
pub(super) fn copy(w: &World, from: SegmentName, to: SegmentName) {
    let bytes = w.fs.read(&w.path(from)).unwrap();
    let f = w.fs.open(&w.path(to), OpenMode::CreateNew).unwrap();
    f.write_at(&bytes, 0).unwrap();
}

fn edit_header(w: &World, n: SegmentName, edit: impl FnOnce(&mut FileHeader)) {
    let bytes = w.fs.read(&w.path(n)).unwrap();
    let mut h = FileHeader::decode(&bytes[..HEADER_LEN]).unwrap();
    edit(&mut h);
    w.fs.poke(&w.path(n), 0, &h.encode());
}

pub(super) fn misnamed<T: std::fmt::Debug>(got: Result<T, ReaderError>, among: &[SegmentName]) {
    match got {
        Err(ReaderError::Store(StoreError::SegmentMisnamed { file, .. })) => {
            assert!(among.iter().any(|n| n.to_string() == file), "{file}");
        }
        other => panic!("{other:?}"),
    }
}

fn unsupported<T: std::fmt::Debug>(got: Result<T, ReaderError>, n: SegmentName) {
    match got {
        Err(ReaderError::Store(StoreError::Unsupported { file, .. })) => {
            assert_eq!(file, Path::new(LOG_DIR).join(n.to_string()));
        }
        other => panic!("{other:?}"),
    }
}

/// Each batch's last position and commit time, as a refresh reads them.
fn commits(w: &mut World) -> Vec<(Position, i64)> {
    w.reader()
        .refresh()
        .unwrap()
        .events
        .into_iter()
        .filter_map(|e| match e {
            ReadEvent::Batch(b) => Some((b.last, b.commit_time)),
            _ => None,
        })
        .collect()
}

#[test]
fn an_index_of_a_misnamed_segment_never_rules_it_out() {
    let mut w = world(4);
    let all = w.sealed();
    let wanted = [all_of(series_in(&w, all[2]))];
    let mut r = w.reader();
    swap(&w, all[1], all[2]);
    misnamed(r.lookup(&wanted, &NONE), &all[1..3]);
    misnamed(r.lookup(&wanted, &NONE), &all[1..3]);
    assert_eq!(
        r.estimate(&wanted),
        None,
        "no index of a misnamed segment is kept"
    );
}

#[test]
fn a_segment_misnamed_after_the_open_fails_the_first_call_that_meets_it() {
    let mut w = world(6);
    let all = w.sealed();
    let swapped = [all[1], all[2]];
    let series_id = series_in(&w, all[2]);
    let (first, last) = w.sequences(all[2]);
    let inside = Position {
        generation: 0,
        sequence: (first + last) / 2,
    };
    let mut readers: Vec<LogReader> = (0..5).map(|_| w.reader()).collect();
    swap(&w, all[1], all[2]);
    misnamed(readers[0].lookup(&[all_of(series_id)], &NONE), &swapped);
    let at = [WantedAt {
        series_id,
        t: 0,
        position: inside,
    }];
    misnamed(readers[1].lookup_at(&at, &NONE), &swapped);
    misnamed(readers[2].start_after(inside), &swapped);
    misnamed(readers[3].start_past(0, all[0].file_id), &swapped);
    misnamed(readers[4].refresh(), &swapped);
}

#[test]
fn an_identical_copy_below_the_mark_is_left_out() {
    let mut w = world(4);
    let all = w.sealed();
    // The name the copy takes is one a recorded loss leaves free.
    let (first, last) = w.sequences(all[1]);
    let gone = series_in(&w, all[1]);
    w.fs.remove_file(&w.path(all[1])).unwrap();
    record_lost(&w.fs, all[1].file_id, first, last);
    let commits = commits(&mut w);
    let wanted = [
        all_of(series_in(&w, all[0])),
        all_of(gone),
        all_of(series_in(&w, all[2])),
    ];
    let mut plain = w.reader();
    let want = plain.lookup(&wanted, &NONE).unwrap();
    assert_eq!(want.complete, [true; 3]);
    assert_eq!(want.facts.len(), 8);

    copy(&w, all[0], all[1]);
    let (h, mut r) = hiding(&w.fs, Vec::new(), &stem(all[0]));
    let mut opens_of_the_original = |wanted: &[Wanted]| {
        let before = h.opens.load(Ordering::SeqCst);
        let got = r.lookup(wanted, &NONE).unwrap();
        (got, h.opens.load(Ordering::SeqCst) - before)
    };
    let (got, first) = opens_of_the_original(&wanted[1..]);
    assert_eq!(got.complete, [true; 2]);
    let (got, again) = opens_of_the_original(&wanted[1..]);
    assert_eq!(got.complete, [true; 2]);
    assert!(first > 0);
    assert_eq!(again, 0, "compared once");
    assert_eq!(r.lookup(&wanted, &NONE).unwrap(), want);
    assert_eq!(r.estimate(&wanted), plain.estimate(&wanted));
    assert!(r.estimate(&wanted).is_some());
    let mut fresh = w.reader();
    for (_, at) in commits {
        let want = plain.position_at(at, &NONE).unwrap();
        assert!(want.complete);
        assert_eq!(r.position_at(at, &NONE).unwrap(), want, "at {at}");
        assert_eq!(fresh.position_at(at, &NONE).unwrap(), want, "at {at}");
    }
    let (first, last) = w.sequences(all[2]);
    let inside = Position {
        generation: 0,
        sequence: (first + last) / 2,
    };
    assert!(w.reader().start_after(inside).unwrap());
}

#[test]
fn a_copy_that_hides_its_original_in_another_generation_is_read_through_it() {
    let mut w = world(4);
    let all = w.sealed();
    let original = SegmentName {
        generation: 1,
        ..all[1]
    };
    w.fs.rename(&w.path(all[1]), &w.path(original)).unwrap();
    edit_header(&w, original, |h| h.generation = 1);
    let wanted = [
        all_of(series_in(&w, all[0])),
        all_of(series_in(&w, original)),
    ];
    let mut plain = w.reader();
    let want = plain.lookup(&wanted, &NONE).unwrap();
    let early = commits(&mut w)[0].1;
    let position = plain.position_at(early, &NONE).unwrap();
    copy(&w, original, all[1]);
    let mut r = w.reader();
    for _ in 0..2 {
        assert_eq!(r.lookup(&wanted, &NONE).unwrap(), want);
        assert_eq!(r.estimate(&wanted), plain.estimate(&wanted));
        assert_eq!(r.position_at(early, &NONE).unwrap(), position);
    }
    assert_eq!(w.reader().position_at(early, &NONE).unwrap(), position);
}

/// The first lookup above a bound meets the copy on its way down to the bound's segment (Q-13723).
#[test]
fn a_first_lookup_above_a_bound_reads_a_copy_that_hides_its_original_as_one_with_no_bound_does() {
    for by_walk in [true, false] {
        let mut w = world(5);
        let all = w.sealed();
        let original = SegmentName {
            generation: 1,
            ..all[2]
        };
        w.fs.rename(&w.path(all[2]), &w.path(original)).unwrap();
        edit_header(&w, original, |h| h.generation = 1);
        copy(&w, original, all[2]);
        let wanted = [
            all_of(series_in(&w, original)),
            all_of(series_in(&w, all[3])),
        ];
        let bound = Within {
            above: Some(Position {
                generation: 0,
                sequence: w.sequences(all[0]).1,
            }),
            ..Within::default()
        };
        let mut reader = || {
            let mut r = w.reader();
            if by_walk {
                r.caches.spans_off();
            }
            r
        };
        let want = reader().lookup(&wanted, &NONE).unwrap();
        assert_eq!(
            (want.complete.as_slice(), want.facts.len()),
            (&[false, true][..], 4)
        );
        let mut r = reader();
        for i in 0..2 {
            let got = r.lookup_within(&wanted, &NONE, bound).unwrap();
            assert_eq!(got.complete, want.complete, "by walk {by_walk}, lookup {i}");
            assert_eq!(got.facts, want.facts, "by walk {by_walk}, lookup {i}");
        }
    }
}

/// Replaces what stands under `n`.
fn put(w: &World, n: SegmentName, bytes: &[u8]) {
    w.fs.remove_file(&w.path(n)).unwrap();
    let f = w.fs.open(&w.path(n), OpenMode::CreateNew).unwrap();
    f.write_at(bytes, 0).unwrap();
}

/// Q-12820.
#[test]
fn a_copy_put_right_is_read_again_by_the_reader_that_met_it() {
    let mut w = world(5);
    let all = w.sealed();
    let (_, last) = w.sequences(all[2]);
    let at = commits(&mut w)
        .iter()
        .find(|c| c.0.sequence == last)
        .unwrap()
        .1;
    let wanted = [all_of(series_in(&w, all[2]))];
    let want = w.reader().lookup(&wanted, &NONE).unwrap();
    assert_eq!(
        (want.complete.as_slice(), want.facts.len()),
        (&[true][..], 4)
    );
    let position = w.reader().position_at(at, &NONE).unwrap();
    let own = w.fs.read(&w.path(all[2])).unwrap();
    let other = w.fs.read(&w.path(all[0])).unwrap();
    for by_lookup in [true, false] {
        put(&w, all[2], &other);
        let mut r = w.reader();
        assert_eq!(r.lookup(&wanted, &NONE).unwrap().complete, [false]);
        assert_ne!(r.position_at(at, &NONE).unwrap(), position);
        put(&w, all[2], &own);
        if by_lookup {
            let got = r.lookup(&wanted, &NONE).unwrap();
            assert_eq!(
                (got.complete, got.facts),
                (want.complete.clone(), want.facts.clone())
            );
        }
        assert_eq!(r.position_at(at, &NONE).unwrap(), position);
    }
}

/// Q-12820: the original's index, kept under the file id both have, says nothing of the segment put right.
#[test]
fn a_segment_put_right_is_not_ruled_out_by_the_index_of_the_original_its_copy_hid() {
    let mut w = world(4);
    let all = w.sealed();
    let own = w.fs.read(&w.path(all[1])).unwrap();
    let wanted = [all_of(series_in(&w, all[1]))];
    let original = SegmentName {
        generation: 1,
        ..all[1]
    };
    copy(&w, all[2], original);
    edit_header(&w, original, |h| {
        h.generation = 1;
        h.file_id = original.file_id;
    });
    let other = w.fs.read(&w.path(original)).unwrap();
    put(&w, all[1], &other);
    let mut r = w.reader();
    assert!(r.lookup(&wanted, &NONE).unwrap().facts.is_empty());
    put(&w, all[1], &own);
    assert_eq!(w.reader().lookup(&wanted, &NONE).unwrap().facts.len(), 4);
    assert_eq!(r.lookup(&wanted, &NONE).unwrap().facts.len(), 4);
}

#[test]
fn a_length_that_cannot_be_read_fails_the_sum_of_the_bytes_ahead() {
    let mut w = world(4);
    let all = w.sealed();
    let (first, _) = w.sequences(all[1]);
    let mut r = w.reader();
    let after = Position {
        generation: 0,
        sequence: first,
    };
    assert!(r.start_after(after).unwrap());
    let len = w.fs.read(&w.path(all[2])).unwrap().len() as u64;
    let whole = r.sealed_bytes_ahead().unwrap();
    w.fs.fail_opens(Some(&stem(all[2])));
    assert!(matches!(
        r.sealed_bytes_ahead(),
        Err(ReaderError::Io { .. })
    ));
    w.fs.fail_opens(None);
    w.fs.remove_file(&w.path(all[2])).unwrap();
    assert_eq!(r.sealed_bytes_ahead().unwrap(), whole - len);
}

#[test]
fn the_sum_of_the_bytes_ahead_ends_at_the_limit_of_absent_segments() {
    let mut w = world(4);
    let all = w.sealed();
    let (first, _) = w.sequences(all[1]);
    let mut r = w.reader();
    let after = Position {
        generation: 0,
        sequence: first,
    };
    assert!(r.start_after(after).unwrap());
    let whole = r.sealed_bytes_ahead().unwrap();
    let near = r.read_mark().unwrap();
    r.probe_limit = 3;
    let path = Path::new("s")
        .join(crate::store::LOG_DIR)
        .join(crate::store::MARK);
    let last = all.last().unwrap().file_id;
    for (counter, file_id, fits) in [(1, last + 3, true), (2, u64::MAX, false)] {
        let mark = crate::mark::MarkSlot {
            counter: near.counter + counter,
            file_id,
            ..near
        };
        w.fs.poke(&path, 0, &crate::mark::encode_mark_file([Some(mark), None]));
        match r.sealed_bytes_ahead() {
            Ok(bytes) => assert!(fits && bytes == whole),
            Err(ReaderError::GapTooLong { from, to }) => {
                assert!(!fits && (from, to) == (last + 1, last + 4));
            }
            Err(e) => panic!("{e:?}"),
        }
    }
}

#[test]
fn a_copy_under_the_marks_name_is_incomplete_not_left_out() {
    let mut w = world(4);
    std::mem::replace(&mut w.log, World::new().log)
        .shutdown()
        .unwrap();
    let mark = w.reader().read_mark().unwrap();
    let all = w.sealed();
    let at_mark = SegmentName {
        generation: mark.generation,
        file_id: mark.file_id,
        sealed: true,
    };
    let wanted = [all_of(series_in(&w, all[0]))];
    for sealed in [false, true] {
        let _ = w.fs.remove_file(&w.path(SegmentName { sealed, ..at_mark }));
    }
    copy(&w, all[0], at_mark);
    let mut r = w.reader();
    assert_eq!(r.lookup(&wanted, &NONE).unwrap().complete, [false]);
    assert!(!r.position_at(i64::MAX, &NONE).unwrap().complete);
    let at = [WantedAt {
        series_id: 1,
        t: 0,
        position: Position {
            generation: mark.generation,
            sequence: mark.last_sequence,
        },
    }];
    assert!(matches!(
        w.reader().lookup_at(&at, &NONE),
        Err(ReaderError::Io { .. })
    ));
}

#[test]
fn a_copy_over_a_segment_a_lookup_took_a_fact_from_leaves_its_lookups_incomplete() {
    let mut w = world(4);
    let all = w.sealed();
    let wanted = [all_of(series_in(&w, all[0]))];
    let mut r = w.reader();
    assert_eq!(r.lookup(&wanted, &NONE).unwrap().complete, [true]);
    w.fs.remove_file(&w.path(all[0])).unwrap();
    copy(&w, all[1], all[0]);
    r.caches.limit(0, PIECE);
    r.caches.trim();
    for _ in 0..2 {
        assert_eq!(r.lookup(&wanted, &NONE).unwrap().complete, [false]);
    }
}

#[test]
fn a_listed_segment_with_another_header_leaves_the_range_incomplete() {
    let mut w = world(4);
    let all = w.sealed();
    let wanted = [all_of(series_in(&w, all[2]))];
    let early = commits(&mut w)[0].1;
    list_sealed(&w.fs, &all[1..3]);
    swap(&w, all[1], all[2]);
    let mut r = w.reader();
    for _ in 0..2 {
        assert_eq!(r.lookup(&wanted, &NONE).unwrap().complete, [false]);
    }
    assert!(!r.position_at(early, &NONE).unwrap().complete);
    let (first, _) = w.sequences(all[0]);
    let after = |sequence| Position {
        generation: 0,
        sequence,
    };
    let (next, _) = w.sequences(all[3]);
    assert!(matches!(
        w.reader().start_after(after(next - 2)),
        Err(ReaderError::Io { .. })
    ));
    assert!(w.reader().start_after(after(first)).is_err());
    assert!(w.reader().start_after(after(next)).unwrap());

    // A newer version of a listed segment is no refusal by name either.
    edit_header(&w, all[0], |h| h.format_major = crate::FORMAT_MAJOR + 1);
    list_sealed(&w.fs, &all[..1]);
    let got = w.reader().lookup(&wanted, &NONE).unwrap();
    assert_eq!(got.complete, [false]);
}

#[test]
fn position_at_takes_nothing_from_a_misnamed_segment() {
    let mut w = world(4);
    let all = w.sealed();
    let commits = commits(&mut w);
    let (_, last) = w.sequences(all[1]);
    let at = commits.iter().find(|c| c.0.sequence == last).unwrap().1;
    let mut r = w.reader();
    swap(&w, all[1], all[2]);
    misnamed(r.position_at(at, &NONE), &all[1..3]);
}

#[test]
fn a_segment_of_a_newer_major_or_another_kind_met_at_first_use_is_unsupported() {
    let edits: [fn(&mut FileHeader); 2] = [
        |h| h.format_major = crate::FORMAT_MAJOR + 1,
        |h| h.kind = kind::LOG_SEGMENT + 1,
    ];
    for edit in edits {
        let mut w = world(4);
        let all = w.sealed();
        let wanted = [all_of(series_in(&w, all[3]))];
        let early = commits(&mut w)[0].1;
        edit_header(&w, all[1], edit);
        unsupported(w.reader().lookup(&wanted, &NONE), all[1]);
        unsupported(w.reader().position_at(early, &NONE), all[1]);
        unsupported(w.reader().start_past(0, all[0].file_id), all[1]);
        unsupported(w.reader().refresh(), all[1]);
    }
}

#[test]
fn a_segment_of_another_store_generation_or_file_id_is_misnamed_at_first_use() {
    let edits: [fn(&mut FileHeader); 3] = [
        |h| h.store_id[0] ^= 1,
        |h| h.generation += 1,
        |h| h.file_id += 100,
    ];
    for edit in edits {
        let mut w = world(4);
        let all = w.sealed();
        let wanted = [all_of(series_in(&w, all[3]))];
        edit_header(&w, all[1], edit);
        misnamed(w.reader().lookup(&wanted, &NONE), &all[1..2]);
        misnamed(w.reader().start_past(0, all[0].file_id), &all[1..2]);
        misnamed(w.reader().refresh(), &all[1..2]);
    }
}

fn flip_a_header_byte(w: &World, n: SegmentName) {
    let b = w.fs.read(&w.path(n)).unwrap()[20];
    w.fs.poke(&w.path(n), 20, &[b ^ 0x5A]);
}

/// Q-12818.
#[test]
fn a_hole_after_a_segment_whose_header_does_not_decode_is_still_incomplete() {
    let mut w = world(5);
    let all = w.sealed();
    let wanted = [all_of(series_in(&w, all[3]))];
    let (first, last) = w.sequences(all[2]);
    flip_a_header_byte(&w, all[1]);
    assert_eq!(w.reader().lookup(&wanted, &NONE).unwrap().complete, [true]);
    w.fs.remove_file(&w.path(all[2])).unwrap();
    let mut r = w.reader();
    for _ in 0..2 {
        assert_eq!(r.lookup(&wanted, &NONE).unwrap().complete, [false]);
    }
    record_lost(&w.fs, all[2].file_id, first, last);
    assert_eq!(w.reader().lookup(&wanted, &NONE).unwrap().complete, [true]);
}

/// Q-12818.
#[test]
fn a_segment_whose_header_does_not_decode_is_never_ruled_out_by_its_index() {
    let mut w = world(4);
    let all = w.sealed();
    let wanted = [all_of(series_in(&w, all[2]))];
    let commits = commits(&mut w);
    let want = w.reader().lookup(&wanted, &NONE).unwrap();
    // Its own batches still read: it is scanned, and found to hold nothing wanted.
    flip_a_header_byte(&w, all[1]);
    let got = w.reader().lookup(&wanted, &NONE).unwrap();
    assert_eq!(got.complete, [true]);
    assert_eq!(got.facts, want.facts);
    assert_eq!(got.segments_read, want.segments_read + 1);
    let (position, at) = commits[0];
    let got = w.reader().position_at(at, &NONE).unwrap();
    assert!(got.complete && got.position >= Some(position));

    // Another segment's bytes under its name: the index would rule it out, the scan finds none of its own batches.
    w.fs.remove_file(&w.path(all[2])).unwrap();
    copy(&w, all[3], all[2]);
    flip_a_header_byte(&w, all[2]);
    let mut r = w.reader();
    for _ in 0..2 {
        assert_eq!(r.lookup(&wanted, &NONE).unwrap().complete, [false]);
    }
    assert!(!r.position_at(at, &NONE).unwrap().complete);
}

#[test]
fn an_agreeing_store_is_looked_up_with_no_manifest_read_and_one_header_read_a_segment() {
    let w = world(4);
    let all = w.sealed();
    let wanted = [all_of(series_in(&w, all[1]))];
    let (h, mut r) = hiding(&w.fs, Vec::new(), crate::store::MANIFEST);
    let opened = h.opens.load(Ordering::SeqCst);
    r.lookup(&wanted, &NONE).unwrap();
    r.position_at(i64::MIN, &NONE).unwrap();
    assert_eq!(h.opens.load(Ordering::SeqCst), opened);
    r.refresh().unwrap();
    assert_eq!(
        h.opens.load(Ordering::SeqCst),
        opened + 1,
        "the refresh's own"
    );
}

#[test]
fn a_listed_misnamed_segment_near_the_mark_passes_the_open_check() {
    let w = world(3);
    let all = w.sealed();
    edit_header(&w, all[1], |h| h.file_id += 100);
    let check = || crate::sealed_check::check_near(&*w.fs, Path::new("s"));
    assert!(matches!(check(), Err(StoreError::SegmentMisnamed { .. })));
    list_sealed(&w.fs, &all[1..2]);
    check().unwrap();
}
