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

/// Q-13248: a fact was taken from the segment gone above it, so its slot stays and the hole below it stands.
#[test]
fn a_released_segment_that_cannot_be_let_go_is_not_said_at_every_lookup() {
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
    assert!(!look(&mut r, &times_of(&w, b2)).facts.is_empty());
    let (gone, below) = (times_of(&w, b0), w.sequences(b0).1);
    let last = w.sequences(b1).1;
    remove(&w, &[b0]);
    assert!(!whole(&look(&mut r, &gone)));
    record_released_through(&w.fs, &[(b1, last)]);
    remove(&w, &[b1, b2]);
    for _ in 0..3 {
        let got = look(&mut r, &recent);
        assert_eq!(got.complete, [false; 4]);
        let hole = got.hole.unwrap();
        let through = (hole.first.sequence, hole.last.sequence);
        assert_eq!((hole.file_id, hole.first.generation), (b1.file_id, 1));
        assert_eq!(through, (1, below));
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
    look(&mut r, &times_of(&w, all[5]));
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
    for _ in 0..2 {
        let got = look(&mut r, &recent);
        assert_eq!(got.complete, [false; 4]);
        assert_eq!(got.hole.unwrap().file_id, all[4].file_id);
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
