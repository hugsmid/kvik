//! What lookups by the summary make of a segment that is gone with no record of it.

use super::summary::{after, look, whole};
use super::*;
use crate::reader::tests::continuity::record_lost;
use crate::reader::tests::continuity::withdrawn::record_withdrawn;

/// Q-12696: a call that provably cannot need it is answered.
#[test]
fn a_vanished_segment_fails_only_the_calls_that_could_need_it() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let mut r = w.reader();
    assert_eq!(look(&mut r, &times_of(&w, all[3])).vanished, 0);
    let (needs, others) = (times_of(&w, all[3]), times_of(&w, all[5]));
    let between = needs[0].to + MINUTE / 2;
    remove(&w, &all[3..4]);
    for _ in 0..2 {
        let x = look(&mut r, &others);
        assert!(whole(&x) && !x.facts.is_empty());
        let got = look(&mut r, &needs);
        assert_eq!(got.complete, [false; 4]);
        assert!(got.facts.is_empty());
        // Both ranges in one call, each on its own.
        let one = [
            needs[1],
            others[1],
            Wanted {
                from: between,
                to: between,
                ..needs[1]
            },
        ];
        assert_eq!(look(&mut r, &one).complete, [false, true, true]);
        // Its index dropped from the caches, the summary still tells.
        r.caches.limit(0, PIECE);
        r.caches.trim();
    }
}

/// The summary chooses by whole seconds, an index to the nanosecond.
#[test]
fn a_chosen_segment_its_held_index_rules_out_is_not_opened() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let (mut r, seen) = watched(&mut w, SetAside::default());
    look(&mut r, &[all_of(9)]);
    let last = times_of(&w, all[3]).iter().map(|x| x.to).max().unwrap();
    let near = [Wanted {
        from: last + 1,
        to: last + 1_000,
        ..all_of(1)
    }];
    let chosen = r.caches.spans().unwrap().candidates(&near, None, None);
    assert_eq!(chosen, [3]);
    seen.take();
    let reads = look(&mut r, &[all_of(9)]).segments_read;
    let none = seen.take();
    for removed in [false, true] {
        if removed {
            // Its index, used by the call before, is not among the first to go.
            r.caches.limit(r.caches.bytes() / 2, PIECE);
            r.caches.trim();
            remove(&w, &all[3..4]);
        }
        let got = look(&mut r, &near);
        assert!(whole(&got) && got.facts.is_empty());
        assert_eq!((got.segments_read, got.vanished), (reads, 0));
        assert_eq!(seen.take(), none);
    }
}

/// Q-1066, Q-8100: nothing was taken from it, so only its gap counts, between the nearest that are there.
#[test]
fn a_vanished_segment_nothing_was_taken_from_is_a_gap_in_the_middle_and_at_the_bottom() {
    for interior in [true, false] {
        let mut w = Timed::new();
        w.seal(8);
        let all = w.sealed();
        let mut r = w.reader();
        look(&mut r, &[all_of(9)]);
        let gone = if interior { 3..5 } else { 0..2 };
        let needs = times_of(&w, all[gone.start]);
        let others = times_of(&w, all[6]);
        remove(&w, &all[gone]);
        assert!(whole(&look(&mut r, &others)), "not noticed yet");
        let got = look(&mut r, &needs);
        assert_eq!((whole(&got), got.vanished), (false, 1));
        assert!(!whole(&look(&mut r, &others)));
        assert!(got.facts.is_empty());
        let fresh = look(&mut w.reader(), &needs);
        assert_eq!((fresh.complete, fresh.facts), (got.complete, got.facts));
    }
}

/// Q-13864: put back, it is read again, also where no gap was held of it: it was the lowest, those below it were released
/// since, or recorded losses covered its positions.
#[test]
fn a_vanished_segment_that_is_back_is_read_by_a_reader_that_forgot_it() {
    let lost = |_, _, _| true;
    for (k, released, covered) in [(0, false, false), (3, true, false), (3, false, true)] {
        let mut w = Timed::new();
        w.seal(6);
        let all = w.sealed();
        let mut r = w.reader();
        look(&mut r, &[all_of(9)]);
        let bytes = w.fs.read(&w.path(all[k])).unwrap();
        let needs = times_of(&w, all[k]);
        remove(&w, &all[k..=k]);
        let got = if covered {
            r.lookup(&needs, &lost).unwrap()
        } else {
            look(&mut r, &needs)
        };
        assert_eq!((whole(&got), got.vanished), (covered, 1));
        assert!(got.facts.is_empty());
        if released {
            record_released(&w.fs, &all[..k]);
            remove(&w, &all[..k]);
            let _ = r.lookup(&[all_of(1)], &NONE);
            assert!(look(&mut r, &needs).facts.is_empty());
        }
        put_back(&w, all[k], &bytes);
        let got = look(&mut r, &needs);
        assert!(whole(&got) && !got.facts.is_empty(), "{k} {released}");
        let fresh = look(&mut w.reader(), &needs);
        assert_eq!((fresh.complete, fresh.facts), (got.complete, got.facts));
    }
}

/// Q-13864: it was the last, recorded losses covered its positions, and the summary was built again without it.
#[test]
fn a_segment_that_is_back_above_the_last_one_of_the_summary_is_read() {
    let lost = |_, _, _| true;
    let mut w = Timed::new();
    w.seal(6);
    let all = w.sealed();
    let mut r = w.reader();
    look(&mut r, &[all_of(9)]);
    let without = |r: &mut LogReader, k: usize| {
        let needs = times_of(&w, all[k]);
        let bytes = w.fs.read(&w.path(all[k])).unwrap();
        remove(&w, &all[k..=k]);
        assert!(r.lookup(&needs, &lost).unwrap().facts.is_empty());
        (needs, bytes)
    };
    let (needs, last) = without(&mut r, 5);
    let (low, first) = without(&mut r, 0);
    put_back(&w, all[0], &first);
    assert!(!r.lookup(&low, &lost).unwrap().facts.is_empty());
    let spans = r.caches.spans().unwrap();
    assert_eq!(spans.name(spans.slots() - 1), Some(all[4]));
    put_back(&w, all[5], &last);
    for _ in 0..2 {
        let got = r.lookup(&needs, &lost).unwrap();
        assert!(whole(&got) && !got.facts.is_empty());
    }
    assert_eq!(r.caches.spans().unwrap().slots(), 6);
}

/// Q-12942: a caller that asks only above its positions is answered, and one that does not still learns that it is gone.
#[test]
fn a_vanished_segment_below_the_positions_asked_for_is_neither_needed_nor_counted() {
    // In the middle, and the last ones sealed, with the segment in use above them.
    for (gone, dropped) in [(2..4, false), (2..4, true), (6..8, false), (6..8, true)] {
        let mut w = Timed::new();
        w.seal(8);
        w.advance(1);
        let all = w.sealed();
        assert_eq!(all.len(), 8);
        let mut r = w.reader();
        let took = look(&mut r, &[all_of(1)]);
        let covered = after(&w, all[gone.end - 1]);
        let short = after(&w, all[gone.end - 2]);
        let from = covered.above.unwrap();
        remove(&w, &all[gone]);
        if dropped {
            r.caches.limit(0, PIECE);
            r.caches.trim();
        }
        let mut within = |within| r.lookup_within(&[all_of(1)], &NONE, within).unwrap();
        for _ in 0..2 {
            let got = within(covered);
            assert_eq!((whole(&got), got.vanished), (true, 0));
            let above = took.facts.iter().filter(|f| f.position > from);
            assert!(got.facts.iter().eq(above));
        }
        assert!(!whole(&within(short)));
        assert!(whole(&within(covered)));
        assert!(!whole(&within(Within::default())));
    }
}

/// Q-11921: the caller serves positions of its generation, so only the gap it leaves counts.
#[test]
fn a_vanished_segment_facts_were_taken_from_is_forgotten_once_its_positions_are_served() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let needs = times_of(&w, all[3]);
    let through = w.sequences(all[3]).1;
    let mut walks = w.reader();
    walks.caches.spans_off();
    let mut readers = [w.reader(), walks];
    for r in &mut readers {
        assert!(!look(r, &needs).facts.is_empty());
    }
    remove(&w, &all[3..4]);
    for r in &mut readers {
        assert_eq!(look(r, &needs).complete, [false; 4]);
        r.serve_through(&[(0, through - 1)].into());
        assert_eq!(look(r, &needs).complete, [false; 4], "one is not served");
        r.serve_through(&[(0, through)].into());
        let got = look(r, &needs);
        assert!(whole(&got) && got.facts.is_empty());
    }
}

/// The mark is that of a time when its segment was in use; the segment has been sealed since, and is the last slot.
#[test]
fn the_marks_own_segment_gone_leaves_every_range_incomplete() {
    let mut w = Timed::new();
    w.seal_in(4, 1);
    for _ in 0..20 {
        w.advance(1);
    }
    let old = w.fs.read(&w.path_of(MARK)).unwrap();
    let named = w.mark().file_id;
    w.seal_in(6, 1);
    let all = w.sealed();
    let at = all.iter().position(|n| n.file_id == named).unwrap();
    let elsewhere = times_of(&w, all[1]);
    let (mut r, seen) = watched(&mut w, SetAside::default());
    *seen.mark.lock().unwrap() = Some(old.clone());
    assert!(whole(&look(&mut r, &elsewhere)));
    let spans = r.caches.spans().unwrap();
    assert_eq!(spans.name(spans.slots() - 1), Some(all[at]));
    remove(&w, &all[at..=at]);
    let (mut walks, also) = watched(&mut w, SetAside::default());
    *also.mark.lock().unwrap() = Some(old);
    walks.caches.spans_off();
    for r in [&mut r, &mut walks] {
        assert_eq!(look(r, &elsewhere).complete, [false; 4]);
    }
}

/// The gap they leave cannot be noted, so neither may be forgotten.
#[test]
fn vanished_segments_beside_one_whose_trailer_was_damaged_since_stay_missed() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let mut r = w.reader();
    look(&mut r, &[all_of(9)]);
    let needs = [times_of(&w, all[3]), times_of(&w, all[4])];
    let path = w.path(all[2]);
    let bytes = w.fs.read(&path).unwrap();
    let at = decode_end_marker(&bytes[bytes.len() - END_MARKER_LEN..]).unwrap() as usize;
    w.fs.poke(
        &path,
        at + BLOCK_HEADER_LEN,
        &[!bytes[at + BLOCK_HEADER_LEN]],
    );
    remove(&w, &all[3..5]);
    for _ in 0..2 {
        for needs in &needs {
            assert_eq!(look(&mut r, needs).complete, [false; 4]);
        }
    }
}

/// The time asked for lies in the segment that is gone, or before the lowest one that is not.
#[test]
fn position_at_past_a_segment_gone_is_never_an_earlier_one() {
    let mut w = Timed::new();
    w.seal(6);
    let all = w.sealed();
    let mut committed = |n| w.reader().read_trailer(n).unwrap().1.last_commit_time;
    let at = [all[3], all[0], all[5]].map(&mut committed);
    let mut readers = [9, 1].map(|series| {
        let mut r = w.reader();
        look(&mut r, &[all_of(series)]);
        r
    });
    assert_eq!(
        readers.each_ref().map(|r| r.caches.stood.is_empty()),
        [true, false]
    );
    remove(&w, &all[3..4]);
    for k in 0..4 {
        let r = &mut readers[k % 2];
        assert!(!r.position_at(at[0], &NONE).unwrap().complete);
        assert!(!r.position_at(at[1], &NONE).unwrap().complete);
        let above = r.position_at(at[2], &NONE).unwrap();
        assert!(above.complete && above.position.is_some());
    }
}

/// Q-13864.
#[test]
fn a_segment_that_is_back_is_read_by_the_lookup_after_one_whose_listing_failed() {
    let mut w = Timed::new();
    w.seal(6);
    let all = w.sealed();
    let (mut r, seen) = watched(&mut w, SetAside::default());
    look(&mut r, &[all_of(9)]);
    let bytes = w.fs.read(&w.path(all[0])).unwrap();
    let needs = times_of(&w, all[0]);
    remove(&w, &all[..1]);
    assert!(look(&mut r, &needs).facts.is_empty());
    put_back(&w, all[0], &bytes);
    seen.failing.store(1, Ordering::SeqCst);
    assert!(matches!(
        r.lookup(&needs, &NONE),
        Err(ReaderError::Io { .. })
    ));
    let got = look(&mut r, &needs);
    assert!(whole(&got) && !got.facts.is_empty());
}

/// Q-13864: 128 names a lookup are tried, each in its turn.
#[test]
fn a_reader_that_forgot_many_segments_tries_a_bounded_number_of_them_a_lookup_and_finds_one_that_is_back()
 {
    const MANY: u64 = 300;
    let mut w = Timed::new();
    w.seal(6);
    let all = w.sealed();
    let (mut r, seen) = watched(&mut w, SetAside::default());
    look(&mut r, &[all_of(9)]);
    let (bytes, needs) = (w.fs.read(&w.path(all[0])).unwrap(), times_of(&w, all[0]));
    let (first, last) = w.sequences(all[0]);
    remove(&w, &all[..1]);
    // No hole says where to look.
    record_lost(&w.fs, all[0].file_id, first, last);
    assert_eq!(look(&mut r, &needs).vanished, 1);
    let none = [all_of(9)];
    seen.take();
    look(&mut r, &none);
    let usual = seen.take().0 - 1;
    r.caches.away.extend((0..MANY).map(|k| (0, 1_000_000 + k)));
    // The one that is back is the last whose turn comes.
    r.caches.away_after = (0, all[0].file_id);
    put_back(&w, all[0], &bytes);
    for tried in [128, 128] {
        assert!(look(&mut r, &needs).facts.is_empty());
        assert_eq!(seen.take().0, usual + tried);
    }
    let got = look(&mut r, &needs);
    assert!(whole(&got) && !got.facts.is_empty());
    seen.take();
    look(&mut r, &none);
    // And the lowest of the summary, below them: a release of one of them takes it too.
    assert_eq!(
        (r.caches.away.len() as u64, seen.take().0),
        (MANY, usual + 128 + 1)
    );
}

/// How a segment that was gone is there again.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Back {
    Whole,
    Damaged(usize),
    /// A byte this far from its end is another.
    DamagedAtEnd(usize),
    Cut(usize),
    /// It holds the bytes of the segment beside it.
    Copied,
    /// As that, with one of them changed: it refuses the lookup, that of a new reader too.
    Misnamed,
    /// A copy under its id in another generation stands beside it, or alone.
    Hidden,
    HiddenAlone,
    /// An unsealed file of its name stands beside it.
    Unsealed,
    /// No listing names it.
    Unlisted,
    /// Records name its positions lost and it withdrawn.
    Withdrawn,
    /// A record names it released.
    Released,
    /// The summary no longer fits in its bytes.
    NoRoom,
    GoneAgain,
}

/// Q-13864: a name is tried until the summary holds the segment, so each state is to end the search or cost no build.
#[test]
fn a_segment_that_is_back_in_any_state_has_the_summary_built_again_once() {
    let lost = |_, _, _| true;
    let mut states = vec![
        Back::Whole,
        Back::Damaged(0),
        Back::Damaged(HEADER_LEN + 9),
        Back::Copied,
        Back::Misnamed,
        Back::Hidden,
        Back::HiddenAlone,
        Back::Unsealed,
        Back::Unlisted,
        Back::Withdrawn,
        Back::Released,
        Back::NoRoom,
        Back::GoneAgain,
    ];
    states.extend([1, END_MARKER_LEN + 9, 200].map(Back::DamagedAtEnd));
    states.extend([0, HEADER_LEN / 2, HEADER_LEN, HEADER_LEN + 500].map(Back::Cut));
    for (back, k) in states.into_iter().flat_map(|b| [(b, 0), (b, 3), (b, 5)]) {
        let mut w = Timed::new();
        w.seal(6);
        w.advance(1);
        let all = w.sealed();
        let (mut r, seen) = watched(&mut w, SetAside::default());
        look(&mut r, &[all_of(9)]);
        let needs = times_of(&w, all[k]);
        let (bytes, span) = (w.fs.read(&w.path(all[k])).unwrap(), w.sequences(all[k]));
        remove(&w, &all[k..=k]);
        let got = r.lookup(&needs, &lost).unwrap();
        assert!(got.facts.is_empty() && r.caches.away.len() == 1);

        let mut now = bytes.clone();
        let other = SegmentName {
            generation: 1,
            ..all[k]
        };
        match back {
            Back::Damaged(at) => now[at] ^= 0xFF,
            Back::DamagedAtEnd(at) => {
                let at = now.len() - at;
                now[at] ^= 0xFF;
            }
            Back::Cut(len) => now.truncate(len),
            Back::Copied => now = w.fs.read(&w.path(all[(k + 1) % 6])).unwrap(),
            Back::Misnamed => {
                now = w.fs.read(&w.path(all[(k + 1) % 6])).unwrap();
                now[HEADER_LEN + 9] ^= 0xFF;
            }
            Back::Hidden | Back::HiddenAlone => put_back(&w, other, &bytes),
            Back::Unsealed => {
                let open = SegmentName {
                    sealed: false,
                    ..all[k]
                };
                put_back(&w, open, &bytes);
            }
            Back::Unlisted => seen.hide(usize::MAX, &all[k..=k]),
            Back::Withdrawn => {
                record_lost(&w.fs, all[k].file_id, span.0, span.1);
                record_withdrawn(&w.fs, all[k], span);
            }
            Back::Released => record_released(&w.fs, &all[k..=k]),
            Back::NoRoom => r.caches.limit_spans(200),
            Back::Whole | Back::GoneAgain => {}
        }
        if back != Back::HiddenAlone {
            put_back(&w, all[k], &now);
        }
        seen.take();
        let before = r.caches.vanished();
        let mut listings = 0;
        for n in 0..50 {
            if back == Back::GoneAgain && n < 8 {
                if n % 2 == 0 {
                    remove(&w, &all[k..=k]);
                } else {
                    put_back(&w, all[k], &now);
                }
            }
            let got = r.lookup(&needs, &lost);
            assert_eq!(got.is_err(), back == Back::Misnamed, "{back:?} {k}");
            listings += seen.take().2;
            if [Back::Unlisted, Back::Unsealed, Back::Withdrawn].contains(&back) {
                assert!(!got.unwrap().facts.is_empty(), "{back:?} {k}");
            }
        }
        let dropped = r.caches.vanished() - before;
        // Without a summary a lookup lists: given up, refused, or with no sealed segment below one that is not.
        let none = r.caches.spans().is_none();
        let known = matches!(back, Back::NoRoom | Back::Misnamed);
        assert_eq!(
            none,
            known || (back == Back::Unsealed && k == 0),
            "{back:?} {k}"
        );
        assert!(dropped <= 2, "{back:?} {k}: {dropped}");
        assert!(none || listings <= 2, "{back:?} {k}: {listings}");
        println!(
            "{back:?} {k}: {listings} listings, {dropped} dropped, away {}",
            r.caches.away.len()
        );
    }
}

/// Q-13864: a listing fails, then a segment that refuses the call ends a build half-way, before one is built.
#[test]
fn a_segment_gone_unnoticed_is_not_forgotten_by_builds_that_fail() {
    let mut w = Timed::new();
    w.seal(6);
    let all = w.sealed();
    let (mut r, seen) = watched(&mut w, SetAside::default());
    look(&mut r, &[all_of(9)]);
    let of = |k: usize| (times_of(&w, all[k]), w.fs.read(&w.path(all[k])).unwrap());
    let ((low, first), (needs, third), (_, last)) = (of(0), of(3), of(5));
    remove(&w, &all[3..=3]);
    assert_eq!(look(&mut r, &needs).complete, [false; 4]);
    let (from, to) = w.sequences(all[0]);
    remove(&w, &all[..1]);
    record_lost(&w.fs, all[0].file_id, from, to);
    assert_eq!(r.caches.away.len(), 1, "the other is not noticed");
    put_back(&w, all[3], &third);
    let mut misnamed = last.clone();
    misnamed[..HEADER_LEN].copy_from_slice(&third[..HEADER_LEN]);
    remove(&w, &all[5..]);
    put_back(&w, all[5], &misnamed);
    for failing in [1, 1, 0, 0] {
        seen.failing.store(failing, Ordering::SeqCst);
        r.lookup(&needs, &NONE).unwrap_err();
        assert!(r.caches.spans().is_none());
    }
    remove(&w, &all[5..]);
    put_back(&w, all[5], &last);
    assert!(whole(&look(&mut r, &needs)));
    assert!(r.caches.away.contains(&(0, all[0].file_id)));
    put_back(&w, all[0], &first);
    let got = look(&mut r, &low);
    assert!(whole(&got) && !got.facts.is_empty());
    assert!(r.caches.away.is_empty());
}

/// Facts were taken from each while it was the mark's, and it went before the summary took it (Q-13151).
#[test]
fn segments_gone_before_the_summary_took_them_are_forgotten_one_by_one_as_they_are_lost() {
    let mut w = Timed::new();
    w.seal(3);
    let mut r = w.reader();
    let wanted = [all_of(1)];
    let mut gone = Vec::new();
    for sealed in [5, 7] {
        w.advance(100);
        let open = w.mark().file_id;
        look(&mut r, &wanted);
        assert!(r.caches.stood.contains_key(&open));
        w.seal(sealed - gone.len());
        let n = *w.sealed().iter().find(|n| n.file_id == open).unwrap();
        gone.push((n, w.sequences(n)));
        remove(&w, &[n]);
        assert!(!whole(&look(&mut r, &wanted)));
    }
    assert!(gone[0].0.file_id + 1 < gone[1].0.file_id);
    for (k, &(n, (first, last))) in gone.iter().enumerate() {
        record_lost(&w.fs, n.file_id, first, last);
        for _ in 0..2 {
            let all = k + 1 == gone.len();
            assert_eq!(whole(&look(&mut r, &wanted)), all, "{k}");
            assert!(!r.caches.stood.contains_key(&n.file_id));
        }
    }
    let new = look(&mut w.reader(), &wanted);
    assert!(whole(&new) && look(&mut r, &wanted).facts == new.facts);
}

/// What stood under a copy's name cannot be told from the copy, so the losses heal only a reader that took nothing there
/// (Q-13151, Q-13455).
#[test]
fn a_reader_stays_incomplete_over_copies_whose_places_are_lost_and_a_new_one_does_not() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let mut r = w.reader();
    let wanted = [all_of(1)];
    assert!(whole(&look(&mut r, &wanted)));
    let copy = w.fs.read(&w.path(all[6])).unwrap();
    let gone: Vec<_> = all[2..5].iter().map(|&n| (n, w.sequences(n))).collect();
    for &(n, _) in &gone {
        remove(&w, &[n]);
        put_back(&w, n, &copy);
    }
    for (k, &(n, (first, last))) in gone.iter().enumerate() {
        assert!(!whole(&look(&mut w.reader(), &wanted)), "{k}");
        record_lost(&w.fs, n.file_id, first, last);
        for _ in 0..2 {
            assert!(!whole(&look(&mut r, &wanted)), "{k}");
        }
    }
    assert!(whole(&look(&mut w.reader(), &wanted)));
}

/// Q-13864: a mark that went back leaves a segment of its generation above it, which no build takes.
#[test]
fn a_segment_back_above_an_older_mark_has_no_summary_built_again() {
    let mut w = Timed::new();
    w.seal_in(4, 1);
    let old = w.fs.read(&w.path_of(MARK)).unwrap();
    let named = w.mark().file_id;
    w.seal_in(8, 1);
    let all = w.sealed();
    let above = *all.iter().rfind(|n| n.file_id > named + 1).unwrap();
    let (mut r, seen) = watched(&mut w, SetAside::default());
    look(&mut r, &[all_of(9)]);
    let (needs, below) = (times_of(&w, above), times_of(&w, all[1]));
    let bytes = w.fs.read(&w.path(above)).unwrap();
    remove(&w, &[above]);
    assert!(look(&mut r, &needs).facts.is_empty());
    put_back(&w, above, &bytes);
    *seen.mark.lock().unwrap() = Some(old);
    seen.take();
    let before = r.caches.vanished();
    for _ in 0..20 {
        assert!(!look(&mut r, &below).facts.is_empty());
    }
    let (dropped, listings) = (r.caches.vanished() - before, seen.take().2);
    assert!(dropped <= 2 && listings <= 2, "{dropped}, {listings}");
    assert!(r.caches.away.contains(&(above.generation, above.file_id)));
}

/// Q-13864: wholly lost by record when it was forgotten, it came back and was released with those below it, which no range
/// asked for needs.
#[test]
fn a_lost_segment_back_and_released_since_it_was_forgotten_is_told_released() {
    for k in [0, 3] {
        let mut w = Timed::new();
        w.seal(6);
        let all = w.sealed();
        let mut r = w.reader();
        look(&mut r, &[all_of(9)]);
        let lasts: Vec<_> = all.iter().map(|&n| (n, w.sequences(n).1)).collect();
        let (first, last) = w.sequences(all[k]);
        let needs = times_of(&w, all[k]);
        let bytes = w.fs.read(&w.path(all[k])).unwrap();
        record_lost(&w.fs, all[k].file_id, first, last);
        remove(&w, &all[k..=k]);
        for _ in 0..2 {
            let got = look(&mut r, &needs);
            assert!(whole(&got) && got.facts.is_empty() && got.released.is_none());
        }
        put_back(&w, all[k], &bytes);
        record_released_through(&w.fs, &lasts[..=k]);
        remove(&w, &all[..=k]);
        let told = look(&mut w.reader(), &needs).released;
        assert!(told.is_some());
        for _ in 0..2 {
            assert_eq!(look(&mut r, &needs).released, told, "{k}");
        }
    }
}

/// A log of six sealed segments, the fourth recorded lost and forgotten by the reader, its ranges, and its bytes.
fn forgot_the_fourth() -> (Timed, Vec<SegmentName>, LogReader, Vec<Wanted>, Vec<u8>) {
    let mut w = Timed::new();
    w.seal(6);
    let all = w.sealed();
    let mut r = w.reader();
    look(&mut r, &[all_of(9)]);
    let (first, last) = w.sequences(all[3]);
    let needs = times_of(&w, all[3]);
    let bytes = w.fs.read(&w.path(all[3])).unwrap();
    record_lost(&w.fs, all[3].file_id, first, last);
    remove(&w, &all[3..=3]);
    let got = look(&mut r, &needs);
    assert!(whole(&got) && got.released.is_none());
    (w, all, r, needs, bytes)
}

/// Puts the fourth back and releases the segments `gone`, it the last of them.
fn back_and_released(w: &Timed, all: &[SegmentName], gone: std::ops::Range<usize>, bytes: &[u8]) {
    put_back(w, all[3], bytes);
    let last = |&n: &SegmentName| (n, w.sequences(n).1);
    let lasts: Vec<_> = all[gone.clone()].iter().map(last).collect();
    record_released_through(&w.fs, &lasts);
    remove(w, &all[gone]);
}

/// Q-13864: an open that fails for another reason does not say that the lowest segment is there.
#[test]
fn a_forgotten_segment_is_told_released_while_the_lowest_one_does_not_open() {
    let (w, all, mut r, needs, bytes) = forgot_the_fourth();
    back_and_released(&w, &all, 0..4, &bytes);
    w.fs.fail_opens(Some(&all[0].to_string()));
    assert!(look(&mut r, &needs).released.is_some());
}

/// Q-13864: a release passes over a sealed segment of no bytes and takes those above it.
#[test]
fn a_forgotten_segment_is_told_released_above_a_lowest_one_without_a_header() {
    for len in [0, HEADER_LEN - 1] {
        let (w, all, mut r, needs, bytes) = forgot_the_fourth();
        let lowest = w.fs.read(&w.path(all[0])).unwrap();
        remove(&w, &all[..1]);
        put_back(&w, all[0], &lowest[..len]);
        back_and_released(&w, &all, 1..4, &bytes);
        assert!(look(&mut r, &needs).released.is_some(), "{len}");
    }
}

/// Q-13864: by a summary that forgot the segment, one built after the release, and the walk.
#[test]
fn no_lookup_that_cannot_read_what_was_released_is_complete() {
    let (mut w, all, r, needs, bytes) = forgot_the_fourth();
    let mut walks = w.reader();
    walks.caches.spans_off();
    let mut readers = [r, w.reader(), walks];
    back_and_released(&w, &all, 0..4, &bytes);
    w.fs.fail_opens(Some("MANIFEST"));
    for (k, r) in readers.iter_mut().enumerate() {
        let got = r.lookup(&needs, &NONE);
        assert!(matches!(got, Err(ReaderError::Io { .. })), "{k}: {got:?}");
    }
    w.fs.fail_opens(None);
    for r in &mut readers {
        assert!(look(r, &needs).released.is_some());
    }
}

/// Q-13864: the summary was built while the last segment of the older generation was away.
#[test]
fn the_last_segment_before_a_restore_that_is_back_is_read_by_a_summary_that_never_held_it() {
    let mut w = Timed::new();
    w.seal(4);
    let (mut w, aside) = restore(w, 1);
    w.advance(1);
    let last = *w.sealed().last().unwrap();
    let bytes = w.fs.read(&w.path(last)).unwrap();
    let wanted = [all_of(1)];
    remove(&w, &[last]);
    let (mut r, _) = watched(&mut w, aside.clone());
    assert!(!whole(&look(&mut r, &wanted)));
    put_back(&w, last, &bytes);
    let got = look(&mut r, &wanted);
    let (mut new, _) = watched(&mut w, aside);
    let fresh = look(&mut new, &wanted);
    assert!(whole(&fresh) && whole(&got));
    assert_eq!(got.facts, fresh.facts);
}

/// Q-13864: a fact was taken from it while it was the mark's, and it went before the summary took it.
#[test]
fn a_segment_gone_before_the_summary_took_it_is_read_once_it_is_back() {
    for sealed in [4, 6] {
        let mut w = Timed::new();
        w.seal(3);
        let mut r = w.reader();
        let wanted = [all_of(1)];
        w.advance(100);
        let open = w.mark().file_id;
        look(&mut r, &wanted);
        w.seal(sealed);
        w.advance(1);
        let n = *w.sealed().iter().find(|n| n.file_id == open).unwrap();
        let bytes = w.fs.read(&w.path(n)).unwrap();
        remove(&w, &[n]);
        assert!(!whole(&look(&mut r, &wanted)));
        put_back(&w, n, &bytes);
        let got = look(&mut r, &wanted);
        assert!(whole(&got), "{sealed}");
        assert_eq!(got.facts, look(&mut w.reader(), &wanted).facts);
    }
}

/// Q-13248: the hole stands while the lowest segment, though recorded released, is there, and is none once it left.
#[test]
fn a_hole_below_a_released_generation_stands_until_its_segments_leave() {
    let mut w = Timed::new();
    w.seal(3);
    let restored = w.sealed();
    let (mut w, _) = restore(w, 1);
    w.seal(5);
    let recent = times_of(&w, w.sealed()[4]);
    let mut r = w.reader();
    assert!(whole(&look(&mut r, &[all_of(9)])));
    let gone = times_of(&w, restored[0]);
    remove(&w, &restored[..1]);
    assert!(!whole(&look(&mut r, &gone)));
    let last = w.sequences(restored[2]).1;
    record_released_through(&w.fs, &[(restored[1], 0), (restored[2], last)]);
    let got = look(&mut r, &recent);
    assert_eq!(got.complete, [false; 4]);
    assert_eq!(got.hole.unwrap().file_id, restored[1].file_id);
    remove(&w, &restored[1..]);
    let got = r.lookup(&recent, &NONE);
    assert!(matches!(got, Err(ReaderError::Released { .. })), "{got:?}");
    let got = look(&mut r, &recent);
    assert!(whole(&got) && got.hole.is_none());
    let fresh = look(&mut w.reader(), &recent);
    assert_eq!((got.released, got.facts), (fresh.released, fresh.facts));
}

/// Q-13248: a fact was taken from the segment gone above it, so that one's slot stays; its index says that it holds
/// nothing asked for (Q-12696).
#[test]
fn a_released_segment_below_one_that_stays_is_said_once() {
    let mut w = Timed::new();
    w.seal(3);
    let (mut w, one) = restore(w, 1);
    w.seal(6);
    let (mut w, two) = restore(w, 2);
    w.seal(8);
    let all = w.sealed();
    let (b0, b1, b2) = (all[3], all[4], all[5]);
    let recent = times_of(&w, all[7]);
    let ends = one.ends().iter().chain(two.ends()).cloned().collect();
    let (mut r, _) = watched(&mut w, SetAside::new(ends));
    assert!(whole(&look(&mut r, &[all_of(9)])));
    let taken = times_of(&w, b2);
    assert!(!look(&mut r, &taken).facts.is_empty());
    let gone = times_of(&w, b0);
    let last = w.sequences(b1).1;
    remove(&w, &[b0]);
    assert!(!whole(&look(&mut r, &gone)));
    record_released_through(&w.fs, &[(b1, last)]);
    remove(&w, &[b1, b2]);
    let got = r.lookup(&recent, &NONE);
    assert!(matches!(got, Err(ReaderError::Released { .. })), "{got:?}");
    let fresh = look(&mut w.reader(), &recent);
    for _ in 0..3 {
        let got = look(&mut r, &recent);
        assert!(whole(&got) && got.hole.is_none());
        assert_eq!((got.released, &got.facts), (fresh.released, &fresh.facts));
        assert_eq!(look(&mut r, &taken).complete, [false; 4]);
    }
}

/// Q-13248: a slot of a later generation, let go while one that stays is judged, is not judged as if it were there.
#[test]
fn a_released_segment_let_go_beside_one_that_stays_is_said_once() {
    let mut w = Timed::new();
    let mut ends = Vec::new();
    for generation in 1..=3 {
        w.seal(3 * generation as usize);
        let aside;
        (w, aside) = restore(w, generation);
        ends.extend(aside.ends().iter().cloned());
    }
    w.seal(12);
    let all = w.sealed();
    let recent = times_of(&w, all[11]);
    let (mut r, _) = watched(&mut w, SetAside::new(ends));
    assert!(whole(&look(&mut r, &[all_of(9)])));
    let taken = times_of(&w, all[5]);
    look(&mut r, &taken);
    let lasts = [4, 10].map(|k| (all[k], w.sequences(all[k]).1));
    for k in [3, 9] {
        let gone = times_of(&w, all[k]);
        remove(&w, &[all[k]]);
        assert!(!whole(&look(&mut r, &gone)));
    }
    record_released_through(&w.fs, &lasts);
    remove(&w, &[all[4], all[5], all[10]]);
    let got = r.lookup(&recent, &NONE);
    assert!(matches!(got, Err(ReaderError::Released { .. })), "{got:?}");
    let fresh = look(&mut w.reader(), &recent);
    for _ in 0..2 {
        let got = look(&mut r, &recent);
        assert!(whole(&got) && got.hole.is_none());
        assert_eq!((got.released, &got.facts), (fresh.released, &fresh.facts));
        assert_eq!(look(&mut r, &taken).complete, [false; 4]);
    }
}

/// Q-13248: a reader that took nothing from it is told no more than a new one.
#[test]
fn the_last_segment_gone_of_a_generation_names_a_hole_only_if_a_fact_was_taken_from_it() {
    for taken in [false, true] {
        let mut w = Timed::new();
        w.seal(3);
        let restored = w.sealed();
        let (mut w, _) = restore(w, 1);
        w.seal(5);
        let recent = times_of(&w, w.sealed()[4]);
        let mut r = w.reader();
        assert!(whole(&look(&mut r, &[all_of(9)])));
        if taken {
            assert!(!look(&mut r, &times_of(&w, restored[2])).facts.is_empty());
        }
        let gone = times_of(&w, restored[0]);
        remove(&w, &restored[..2]);
        assert!(!whole(&look(&mut r, &gone)));
        remove(&w, &restored[2..]);
        let fresh = look(&mut w.reader(), &recent);
        assert!(whole(&fresh) && fresh.hole.is_none());
        for _ in 0..2 {
            let got = look(&mut r, &recent);
            assert_eq!(got.complete, [!taken; 4]);
            assert_eq!(
                got.hole.map(|h| h.file_id),
                taken.then_some(restored[2].file_id)
            );
            assert_eq!((got.released, &got.facts), (fresh.released, &fresh.facts));
        }
    }
}

/// Q-13248: one of its generation is there above it, so the bottom is judged by that one in the same lookup.
#[test]
fn a_segment_let_go_while_one_that_stays_is_judged_leaves_its_generation_to_the_next() {
    // Whether its own hole was noticed before, and whether only the segment in use is there above it.
    for (noticed, in_use) in [(true, false), (false, false), (false, true)] {
        let mut w = Timed::new();
        let mut ends = Vec::new();
        for generation in 1..=3 {
            w.seal(3 * generation as usize);
            let aside;
            (w, aside) = restore(w, generation);
            ends.extend(aside.ends().iter().cloned());
        }
        w.seal(13);
        let all = w.sealed();
        let elsewhere = times_of(&w, all[7]);
        let (mut r, _) = watched(&mut w, SetAside::new(ends.clone()));
        assert!(whole(&look(&mut r, &[all_of(9)])));
        let next = if in_use {
            w.mark().file_id
        } else {
            all[11].file_id
        };
        let below = w.sequences(all[if in_use { 12 } else { 10 }]).1;
        let lasts = [4, 8].map(|k| (all[k], w.sequences(all[k]).1));
        for k in if noticed { &[3, 9][..] } else { &[3] } {
            let gone = times_of(&w, all[*k]);
            remove(&w, &[all[*k]]);
            assert!(!whole(&look(&mut r, &gone)));
        }
        record_released_through(&w.fs, &lasts);
        remove(&w, &[all[4], all[5], all[8], all[10]]);
        if !noticed {
            remove(&w, &[all[9]]);
        }
        if in_use {
            remove(&w, &all[11..]);
        }
        // Its end does not read, so the released segment above the restored ones stays.
        let path = w.path(all[2]);
        let bytes = w.fs.read(&path).unwrap();
        let at = bytes.len() - END_MARKER_LEN - 20;
        w.fs.poke(&path, at, &[!bytes[at]]);
        let stays = all[4].file_id;
        let lost = move |file: u64, _: u64, _: u64| file == stays;
        let (mut fresh, _) = watched(&mut w, SetAside::new(ends));
        let got = r.lookup(&elsewhere, &lost);
        assert!(matches!(got, Err(ReaderError::Released { .. })), "{got:?}");
        for r in [&mut r, &mut fresh] {
            for _ in 0..2 {
                let got = r.lookup(&elsewhere, &lost).unwrap();
                assert_eq!(got.complete, [false; 4], "{noticed} {in_use}");
                let hole = got.hole.unwrap();
                let through = (hole.first.sequence, hole.last.sequence);
                assert_eq!((hole.file_id, hole.first.generation), (next, 3));
                assert_eq!(through, (1, below));
            }
        }
    }
}

/// What the caches hold of it would stay until their limit.
#[test]
fn the_index_of_a_forgotten_segment_is_dropped() {
    let mut w = Timed::new();
    w.seal(8);
    let all = w.sealed();
    let mut r = w.reader();
    look(&mut r, &[all_of(9)]);
    let needs = times_of(&w, all[3]);
    let bytes = r.caches.bytes();
    remove(&w, &all[3..4]);
    assert_eq!(look(&mut r, &needs).vanished, 1);
    assert!(r.caches.bytes() < bytes);
}
