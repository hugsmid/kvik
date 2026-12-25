//! What lookups by the summary make of a segment that is gone with no record of it.

use super::summary::{after, look, whole};
use super::*;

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
fn a_vanished_segment_nothing_was_taken_from_is_a_gap_or_passed_over() {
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
        assert_eq!((whole(&got), got.vanished), (!interior, 1));
        assert_eq!(whole(&look(&mut r, &others)), !interior);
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
        assert_eq!((whole(&got), got.vanished), (k == 0 || covered, 1));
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
    remove(&w, &all[..1]);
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
    assert_eq!(
        (r.caches.away.len() as u64, seen.take().0),
        (MANY, usual + 128)
    );
}
