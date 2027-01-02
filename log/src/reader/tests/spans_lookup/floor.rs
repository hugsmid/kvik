//! Lookups for positions above a bound: where the summary and the walk begin, and what they make of the segments below.

use super::replaced::drop_last;
use super::summary::{after, look, whole};
use super::*;
use crate::body::TRAILER_LEN;
use crate::manifest::RECORD_SEALED;
use crate::reader::lookup::Floor;
use crate::reader::tests::continuity::{append, description};

fn above(sequence: u64) -> Within {
    Within {
        above: Some(Position {
            generation: 0,
            sequence,
        }),
        ..Within::default()
    }
}

fn within(r: &mut LogReader, series_id: u32, within: Within) -> Lookup {
    r.lookup_within(&[all_of(series_id)], &NONE, within)
        .unwrap()
}

fn walks(mut r: LogReader) -> LogReader {
    r.caches.spans_off();
    r
}

fn floor(w: &World, n: SegmentName) -> Option<Floor> {
    let last = after(w, n).above.unwrap();
    let file_id = n.file_id;
    Some(Floor { file_id, last })
}

/// Rewrites the trailer of sealed segment `n` in place, its checksums valid.
fn rewrite_trailer(w: &World, n: SegmentName, edit: impl FnOnce(&mut Trailer)) {
    let path = w.path(n);
    let bytes = w.fs.read(&path).unwrap();
    let at = decode_end_marker(&bytes[bytes.len() - END_MARKER_LEN..]).unwrap();
    let mut t = Trailer::decode(read_block(&bytes, at, bytes.len() as u64).unwrap().body).unwrap();
    edit(&mut t);
    let mut out = Vec::new();
    encode_block(block_type::TRAILER, 1, &t.encode(), &mut out).unwrap();
    assert_eq!(out.len(), BLOCK_HEADER_LEN + TRAILER_LEN);
    w.fs.poke(&path, at as usize, &out);
}

/// Has every reader of `seen` find the mark under another reset stamp.
fn stamp_again(w: &Timed, seen: &Seen) {
    let mut m = w.mark();
    m.stamp.nonce += 1;
    *seen.mark.lock().unwrap() = Some(encode_mark_file([Some(m), None]).to_vec());
}

#[test]
fn the_first_lookup_above_a_bound_opens_as_many_segments_at_1_000_seals_below_it_as_at_10_000() {
    let mut w = Timed::new();
    let mut costs = Vec::new();
    for below in [1_000, 10_000] {
        w.seal(below + 3);
        w.advance(1);
        let all = w.sealed();
        assert_eq!(all.len(), below + 3);
        let bound = after(&w, all[below - 1]);
        let shapes = [
            vec![all_of(1)],
            times_of(&w, all[below + 1])[..1].to_vec(),
            (0..200).map(all_of).collect(),
        ];
        for wanted in shapes {
            for by_walk in [false, true] {
                let (mut r, seen) = watched(&mut w, SetAside::default());
                if by_walk {
                    r = walks(r);
                }
                let got = r.lookup_within(&wanted, &NONE, bound).unwrap();
                assert!(whole(&got) && !got.facts.is_empty());
                costs.push(seen.take());
            }
        }
    }
    let (few, many) = costs.split_at(6);
    assert_eq!(few, many);
    // The three above the bound and the one it ends in.
    assert!(few.iter().all(|c| (c.1, c.2) == (4, 1)), "{few:?}");
    assert!(few.iter().all(|c| c.0 <= 24), "{few:?}");
}

/// Q-13723: on the way down or for its index, not for both.
#[test]
fn a_lookup_above_a_bound_opens_each_segment_from_its_floor_up_once_and_a_later_one_none_again() {
    const ALL: u64 = 60;
    let mut w = Timed::new();
    w.seal(ALL as usize);
    w.advance(1);
    let all = w.sealed();
    let bounds = [57, 30].map(|k| (after(&w, all[k]), ALL - k as u64));
    let mut opens = |bound: Within, by_walk: bool| {
        let (mut r, seen) = watched(&mut w, SetAside::default());
        if by_walk {
            r = walks(r);
        }
        [(); 3].map(|()| {
            assert!(whole(&within(&mut r, 9, bound)));
            seen.take().0
        })
    };
    for by_walk in [false, true] {
        let unbounded = opens(Within::default(), by_walk);
        // The mark's segment, by either name; the walk asks once more for each.
        let beside = if by_walk { 4 } else { 2 };
        for (bound, held) in bounds.into_iter().chain([(above(1), ALL)]) {
            let got = opens(bound, by_walk);
            assert_eq!(got[0], held + beside, "{held} by walk: {by_walk}");
            assert_eq!(got[1..], unbounded[1..], "{held} by walk: {by_walk}");
        }
    }
}

/// The indexes pass the caches' bytes on the way down: those that made way are read again, and no answer differs.
#[test]
fn a_summary_built_above_a_bound_with_little_room_for_indexes_is_the_same() {
    let mut w = Timed::new();
    w.seal(12);
    w.advance(1);
    let bound = above(1);
    let want = within(&mut w.reader(), 1, bound);
    for cap in [0, 600, 1_200] {
        let (mut r, seen) = watched(&mut w, SetAside::default());
        r.caches.limit(cap, PIECE);
        let got = within(&mut r, 1, bound);
        assert!(whole(&got) && r.caches.bytes() <= cap);
        assert_eq!(
            (got.facts, got.listed),
            (want.facts.clone(), want.listed.clone())
        );
        assert_eq!(r.caches.spans().unwrap().slots(), 12);
        assert!(seen.take().0 > 12);
    }
}

#[test]
fn the_summary_begins_at_the_first_sealed_segment_at_or_below_the_bound() {
    let mut w = Timed::new();
    w.seal(8);
    w.advance(1);
    let all = w.sealed();
    let every = look(&mut w.reader(), &[all_of(1)]).facts;
    let (first, last) = w.sequences(all[4]);
    for (bound, at) in [(last, 4), (last - 1, 3), (first + 1, 3), (first - 1, 3)] {
        let mut r = w.reader();
        let got = within(&mut r, 1, above(bound));
        assert_eq!(r.caches.floor(), floor(&w, all[at]), "above {bound}");
        let slots = r.caches.spans().unwrap().slots();
        assert_eq!(slots as usize, all.len() - at);
        let mut walk = walks(w.reader());
        let walked = within(&mut walk, 1, above(bound));
        assert_eq!(got.listed, walked.listed);
        for got in [got, walked] {
            let above = every.iter().filter(|f| f.position.sequence > bound);
            assert!(whole(&got) && got.facts.iter().eq(above));
        }
    }
    // Below every sealed segment's end, and with no bound, it is whole.
    for bound in [above(1), Within::default()] {
        let mut r = w.reader();
        assert!(whole(&within(&mut r, 1, bound)));
        assert_eq!(r.caches.floor(), None);
        assert_eq!(r.caches.spans().unwrap().slots(), 8);
    }
}

/// These histories seal no segment without batches, so a trailer that says so is written over one's.
#[test]
fn a_sealed_segment_without_batches_or_with_an_unreadable_header_does_not_end_the_walk_down() {
    for empty in [true, false] {
        let mut w = Timed::new();
        w.seal(8);
        let all = w.sealed();
        let every = look(&mut w.reader(), &[all_of(1)]).facts;
        let bound = after(&w, all[3]);
        let last = bound.above.unwrap();
        let (hurt, at, lost) = if empty { (6, 3, 6..7) } else { (3, 2, 0..0) };
        let begins = floor(&w, all[at]);
        let lost: Vec<_> = all[lost].iter().map(|&n| w.sequences(n)).collect();
        if empty {
            rewrite_trailer(&w, all[hurt], |t| {
                (t.batch_count, t.first_sequence, t.last_sequence) = (0, 0, 0);
            });
        } else {
            let byte = w.fs.read(&w.path(all[hurt])).unwrap()[20];
            w.fs.poke(&w.path(all[hurt]), 20, &[!byte]);
        }
        let mut r = w.reader();
        let got = within(&mut r, 1, bound);
        assert_eq!(r.caches.floor(), begins);
        let walked = within(&mut walks(w.reader()), 1, bound);
        assert_eq!(walked.listed[0], all[at].file_id);
        let held = |f: &FoundFact| {
            let s = f.position.sequence;
            f.position > last && !lost.iter().any(|(a, z)| (a..=z).contains(&&s))
        };
        for got in [got, walked] {
            let found = got.facts.iter().filter(|f| held(f));
            assert!(found.eq(every.iter().filter(|f| held(f))));
        }
    }
}

#[test]
fn a_hole_below_the_bound_is_passed_over_and_one_across_or_above_it_leaves_the_range_incomplete() {
    // Between two sealed segments, and up to the one in use.
    for gone in [3, 7] {
        let mut w = Timed::new();
        w.seal(8);
        w.advance(1);
        let all = w.sealed();
        assert_eq!(all.len(), 8);
        let mut standing = [w.reader(), walks(w.reader())];
        for r in &mut standing {
            assert!(whole(&look(r, &[all_of(9)])));
        }
        let (first, last) = w.sequences(all[gone]);
        remove(&w, &all[gone..=gone]);
        let bounds = [
            (last + 1, true),
            (last, true),
            (last - 1, false),
            (first, false),
            (first - 1, false),
            (w.sequences(all[1]).1, false),
            (last, true),
        ];
        for (bound, answered) in bounds {
            let mut fresh = [w.reader(), walks(w.reader())];
            for (k, r) in fresh.iter_mut().chain(&mut standing).enumerate() {
                let got = within(r, 1, above(bound));
                assert_eq!(whole(&got), answered, "reader {k} above {bound} of {last}");
            }
        }
    }
}

/// The floor's segment is gone when it is to be read, or later: the gap after it is still judged.
#[test]
fn a_hole_just_above_the_floor_is_seen_when_the_floors_segment_leaves_too() {
    for by_walk in [false, true] {
        let mut w = Timed::new();
        w.seal(8);
        let all = w.sealed();
        let bound = after(&w, all[3]);
        remove(&w, &all[4..5]);
        let (mut r, seen) = watched(&mut w, SetAside::default());
        if by_walk {
            r = walks(r);
        }
        *seen.fleeting.lock().unwrap() = Some((all[3].to_string(), false));
        assert!(!whole(&within(&mut r, 1, bound)));

        let mut r = w.reader();
        if by_walk {
            r = walks(r);
        }
        assert!(!whole(&within(&mut r, 1, bound)));
        remove(&w, &all[3..4]);
        for _ in 0..3 {
            assert!(!whole(&within(&mut r, 1, bound)));
        }
    }
}

#[test]
fn a_lookup_with_a_lower_bound_or_none_builds_the_summary_lower_and_counts_nothing_vanished() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let every = look(&mut w.reader(), &[all_of(1)]).facts;
    let (mut r, seen) = watched(&mut w, SetAside::default());
    let bounds = [5, 2, 4, 6].map(|k| Some(all[k]));
    let steps = bounds.into_iter().chain([None, Some(all[5])]);
    let floors = [5, 2, 2, 2].map(|k| floor(&w, all[k]));
    let floors = floors.into_iter().chain([None, None]);
    for ((bound, floor), listings) in steps.zip(floors).zip([1, 1, 0, 0, 1, 0]) {
        let bound = bound.map_or(Within::default(), |n| after(&w, n));
        let got = within(&mut r, 1, bound);
        assert!(whole(&got) && got.vanished == 0);
        let of = every.iter().filter(|f| Some(f.position) > bound.above);
        assert!(got.facts.iter().eq(of));
        assert_eq!((r.caches.floor(), seen.take().2), (floor, listings));
    }
}

#[test]
fn a_segment_gone_before_the_summary_is_built_lower_counts_as_vanished_once() {
    // One that leaves a gap, and the lowest ones.
    for gone in [6..7, 0..6] {
        let mut w = Timed::new();
        w.seal(8);
        let all = w.sealed();
        let mut r = w.reader();
        assert_eq!(within(&mut r, 9, after(&w, all[5])).vanished, 0);
        remove(&w, &all[gone]);
        for _ in 0..2 {
            let got = look(&mut r, &[all_of(9)]);
            assert_eq!((whole(&got), got.vanished), (false, 1));
        }
    }
}

/// The build fails, so nothing says what the summary it was to replace held.
#[test]
fn a_summary_dropped_to_be_built_lower_counts_as_vanished_when_the_build_fails() {
    let mut w = Timed::new();
    w.seal(8);
    w.advance(1);
    let all = w.sealed();
    let mut r = w.reader();
    let bound = after(&w, all[5]);
    assert_eq!(within(&mut r, 9, bound).vanished, 0);
    let open = SegmentName {
        file_id: w.mark().file_id,
        sealed: false,
        ..all[7]
    };
    let away = w.path_of("away");
    w.fs.rename(&w.path(open), &away).unwrap();
    let failed = look(&mut r, &[all_of(9)]);
    assert_eq!((whole(&failed), failed.vanished), (false, 1));
    w.fs.rename(&away, &w.path(open)).unwrap();
    let got = look(&mut r, &[all_of(9)]);
    assert_eq!((whole(&got), got.vanished), (true, 1));
}

#[test]
fn a_segment_facts_were_taken_from_below_the_floor_does_not_hold_back_a_bounded_lookup() {
    for by_walk in [false, true] {
        let mut w = Timed::new();
        w.seal(8);
        let all = w.sealed();
        let (mut r, seen) = watched(&mut w, SetAside::default());
        if by_walk {
            r = walks(r);
        }
        assert!(whole(&look(&mut r, &[all_of(1)])));
        let bound = after(&w, all[4]);
        remove(&w, &all[2..3]);
        stamp_again(&w, &seen);
        for _ in 0..2 {
            assert!(whole(&within(&mut r, 1, bound)));
            // It is noted for a call that may need it, and that call holds back no bounded one.
            assert!(!whole(&look(&mut r, &[all_of(1)])));
        }
        assert!(!whole(&within(&mut r, 1, after(&w, all[1]))));
        assert!(r.caches.stood.contains_key(&all[2].file_id));
        let opens = [(); 2].map(|()| {
            seen.take();
            assert!(whole(&within(&mut r, 9, bound)));
            seen.take().0
        });
        assert!(opens[1] <= 3, "the way down is known: {opens:?}");
    }
}

/// Q-13723: the reader held the end of the segment above the one gone, which was cut short since to end at the bound.
#[test]
fn a_segment_gone_below_one_cut_short_to_the_bound_does_not_hold_back_a_bounded_lookup() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let (mut r, seen) = watched(&mut w, SetAside::default());
    assert!(whole(&look(&mut r, &[all_of(1)])));
    remove(&w, &all[2..3]);
    stamp_again(&w, &seen);
    assert!(!whole(&look(&mut r, &[all_of(1)])));
    assert!(whole(&within(&mut r, 1, after(&w, all[3]))));
    for _ in 0..2 {
        let (first, last) = drop_last(&w, all[3]);
        record_lost_in(&w.fs, 0, all[3].file_id, (first, last));
        for _ in 0..2 {
            assert!(whole(&within(&mut r, 1, above(first - 1))));
        }
        assert!(!whole(&within(&mut r, 1, above(first - 2))));
    }
}

/// Q-13724: no segment there says that it ended below the bound.
#[test]
fn a_segment_facts_were_taken_from_that_was_the_last_below_the_bound_holds_back_that_reader_alone()
{
    for by_walk in [false, true] {
        let mut w = Timed::new();
        w.seal(8);
        let all = w.sealed();
        let (mut r, seen) = watched(&mut w, SetAside::default());
        if by_walk {
            r = walks(r);
        }
        assert!(whole(&look(&mut r, &[all_of(1)])));
        let [last, next] = [3, 4].map(|k| after(&w, all[k]));
        remove(&w, &all[3..4]);
        stamp_again(&w, &seen);
        assert!(!whole(&within(&mut r, 1, last)));
        assert!(whole(&within(&mut r, 1, next)));
        for mut new in [w.reader(), walks(w.reader())] {
            assert!(whole(&within(&mut new, 1, last)));
        }
    }
}

#[test]
fn a_walk_whose_bound_rises_counts_no_segment_vanished() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let mut r = walks(w.reader());
    for k in [1, 3, 5, 3] {
        let got = within(&mut r, 9, after(&w, all[k]));
        assert_eq!((whole(&got), got.vanished), (true, 0));
    }
    // One below the bound is counted by the first walk that goes as low.
    remove(&w, &all[1..2]);
    for (bound, vanished) in [
        (Some(3), 0),
        (Some(5), 0),
        (None, 1),
        (Some(5), 1),
        (None, 1),
    ] {
        let bound = bound.map_or(Within::default(), |k: usize| after(&w, all[k]));
        assert_eq!(within(&mut r, 9, bound).vanished, vanished);
    }
}

#[test]
fn position_at_below_the_floor_equals_the_listing() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let bound = after(&w, all[5]);
    let read = w.reader();
    let trailers = all.iter().map(|&n| read.read_trailer(n).unwrap().1);
    let times: Vec<_> = trailers
        .flat_map(|t| [t.first_commit_time, t.last_commit_time])
        .collect();
    let (mut r, seen) = watched(&mut w, SetAside::default());
    let vanished = within(&mut r, 1, bound).vanished;
    seen.take();
    for (k, at) in [i64::MIN, i64::MAX].into_iter().chain(times).enumerate() {
        let want = w.reader().position_at(at, &NONE).unwrap();
        assert!(want.complete);
        assert_eq!(r.position_at(at, &NONE).unwrap(), want);
        // The times of the floor's segment and of those above it need no listing: the last five.
        let listed = k != 1 && k < 2 + 2 * 5;
        assert_eq!(seen.take().2, u64::from(listed), "time {k}");
        assert_eq!(r.caches.floor(), floor(&w, all[5]));
    }
    let got = within(&mut r, 1, bound);
    assert_eq!((whole(&got), got.vanished), (true, vanished));
    assert_eq!(seen.take().2, 0, "the summary was kept");
}

/// Q-268: their ids say nothing of the order of their positions.
#[test]
fn a_restored_stores_older_ids_above_the_mark_have_no_floor() {
    let mut w = Timed::new();
    w.seal(5);
    let (mut w, _) = restore(w, 1);
    let all = w.sealed();
    let bound = after(&w, all[2]).above;
    let mut r = w.reader();
    let before = w.mark();
    assert_eq!(before.file_id, 0, "no segment of its own yet");
    assert_eq!(r.floor_at(&all, bound, &before), Some(2));
    let own = MarkSlot {
        file_id: all[3].file_id,
        ..before
    };
    assert_eq!(r.floor_at(&all, bound, &own), None);
}

/// The lowest segment of the restored store's own generation is gone, so each later seal lists the log once.
#[test]
fn a_listing_for_a_gap_above_the_floor_does_not_take_the_segments_below_it_as_missed() {
    let mut w = Timed::new();
    w.seal(4);
    let (mut w, aside) = restore(w, 1);
    w.seal(8);
    let all = w.sealed();
    assert_eq!((all[3].generation, all[4].generation), (0, 1));
    remove(&w, &all[4..5]);
    let bound = after(&w, all[2]);
    let (mut r, seen) = watched(&mut w, aside);
    let first = within(&mut r, 1, bound);
    assert_eq!(seen.take().2, 2);
    for sealed in [8, 9] {
        w.seal(sealed);
        let got = within(&mut r, 1, bound);
        assert_eq!((got.vanished, whole(&got)), (first.vanished, whole(&first)));
        assert_eq!(seen.take().2, 1);
        assert_eq!(r.caches.floor(), floor(&w, all[2]));
    }
}

#[test]
fn what_was_released_is_said_above_a_bound_as_a_whole_summary_says_it() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let mut standing = w.reader();
    look(&mut standing, &[all_of(9)]);
    let lasts: Vec<_> = all[..3].iter().map(|&n| (n, w.sequences(n).1)).collect();
    let bounds = [0, 1, 2, 3, 5].map(|k| after(&w, all[k]));
    record_released_through(&w.fs, &lasts);
    remove(&w, &all[..3]);
    let mut later = w.reader();
    assert!(look(&mut later, &[all_of(1)]).released.is_some());
    for (k, bound) in bounds.into_iter().enumerate() {
        let want = within(&mut later, 1, bound);
        assert_eq!(later.caches.floor(), None);
        assert_eq!(want.released.is_some(), k < 2);
        for r in [&mut standing, &mut w.reader(), &mut walks(w.reader())] {
            let got = within(r, 1, bound);
            assert!(whole(&got));
            assert_eq!((got.released, &got.facts), (want.released, &want.facts));
        }
    }
}

/// Q-13864: nothing says of the lowest segment that it is gone, nor is it looked for below the floor.
#[test]
fn a_segment_back_below_the_floor_is_read_by_the_first_lookup_that_goes_as_low() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let first = w.fs.read(&w.path(all[0])).unwrap();
    let mut r = w.reader();
    look(&mut r, &[all_of(9)]);
    let needs = times_of(&w, all[0]);
    remove(&w, &all[..1]);
    assert!(look(&mut r, &needs).facts.is_empty());
    assert!(r.caches.away.contains(&(0, all[0].file_id)));
    // Built again, now from a floor.
    r.caches.drop_slots();
    let bound = after(&w, all[5]);
    assert!(whole(&within(&mut r, 1, bound)));
    assert_eq!(r.caches.floor(), floor(&w, all[5]));
    let vanished = r.caches.vanished();
    put_back(&w, all[0], &first);
    for _ in 0..2 {
        assert!(whole(&within(&mut r, 1, bound)));
        assert_eq!(r.caches.floor(), floor(&w, all[5]));
    }
    assert_eq!(r.caches.vanished(), vanished);
    let got = look(&mut r, &needs);
    assert!(whole(&got) && !got.facts.is_empty());
}

/// Q-13723: the summary begins with one of them, and nothing says what is below it, so it is built again.
#[test]
fn the_floors_segment_gone_with_the_one_above_it_is_missed_and_counts_as_vanished_once() {
    for by_walk in [false, true] {
        let mut w = Timed::new();
        w.seal(8);
        let all = w.sealed();
        let bound = after(&w, all[3]);
        let mut r = w.reader();
        if by_walk {
            r = walks(r);
        }
        // No fact is taken from either.
        assert!(whole(&within(&mut r, 9, bound)));
        remove(&w, &all[3..5]);
        for _ in 0..2 {
            assert!(!whole(&within(&mut r, 1, bound)), "by walk: {by_walk}");
        }
        let got = look(&mut r, &[all_of(1)]);
        assert_eq!(
            (whole(&got), got.vanished),
            (false, 1),
            "by walk: {by_walk}"
        );
    }
}

/// Q-13994: what the damaged segment held is served, and what the one gone held is recorded.
#[test]
fn a_recorded_loss_above_a_damaged_segment_at_the_bound_does_not_hold_back_a_bounded_lookup() {
    for by_walk in [false, true] {
        let mut w = Timed::new();
        w.seal(8);
        let all = w.sealed();
        let bound = after(&w, all[3]);
        let mut r = w.reader();
        if by_walk {
            r = walks(r);
        }
        r.serve_through(&[(0, bound.above.unwrap().sequence)].into());
        let below = |f, _, _| f <= all[3].file_id;
        let mut asked = || whole(&r.lookup_within(&[all_of(1)], &below, bound).unwrap());
        assert!(asked());
        let (first, last) = w.sequences(all[4]);
        let len = w.fs.read(&w.path(all[3])).unwrap().len();
        w.fs.poke(&w.path(all[3]), 0, &vec![0; len]);
        remove(&w, &all[4..5]);
        for _ in 0..2 {
            assert!(!asked(), "by walk: {by_walk}");
        }
        if last > first {
            record_lost_in(&w.fs, 0, all[4].file_id, (first + 1, last));
            assert!(!asked(), "by walk: {by_walk}");
        }
        record_lost_in(&w.fs, 0, all[4].file_id, (first, last));
        for _ in 0..2 {
            assert!(asked(), "by walk: {by_walk}");
        }
        // The next lookup does not meet it again.
        let kept = r.caches.spans().and_then(|s| s.slot_of(all[4].file_id));
        assert_eq!(kept, None);
    }
}

/// Q-13994: the end of the damaged segment is judged from where the caller stops serving.
#[test]
fn a_damaged_segment_that_is_served_is_read_complete_beside_a_listed_one_that_is_lost() {
    for recorded in [false, true] {
        let mut w = Timed::new();
        w.seal(8);
        let all = w.sealed();
        append(&w.fs, RECORD_SEALED, &[(1, description(all[4]))]);
        let (_, through) = w.sequences(all[3]);
        let lost = w.sequences(all[4]);
        let len = w.fs.read(&w.path(all[3])).unwrap().len();
        w.fs.poke(&w.path(all[3]), 0, &vec![0; len]);
        remove(&w, &all[4..5]);
        if recorded {
            record_lost_in(&w.fs, 0, all[4].file_id, lost);
        }
        let mut r = w.reader();
        r.serve_through(&[(0, through)].into());
        let below = |f, _, _| f <= all[3].file_id;
        let got = r.lookup_within(&[all_of(1)], &below, Within::default());
        assert_eq!(whole(&got.unwrap()), recorded);
    }
}
