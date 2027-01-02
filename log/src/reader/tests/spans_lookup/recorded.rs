//! What a reader makes of a segment it took facts from once that is gone and its positions are recorded lost (Q-13254).

use super::super::continuity::{record_lost, record_released, record_released_unranged};
use super::summary::{look, whole};
use super::*;

/// A reader by the summary and one by the walk, each having taken every fact there is.
fn took_all(w: &mut Timed) -> [LogReader; 2] {
    let mut walks = w.reader();
    walks.caches.spans_off();
    let mut readers = [w.reader(), walks];
    for r in &mut readers {
        for series in 0..4 {
            assert!(whole(&look(r, &[all_of(series)])));
        }
        assert!(!r.caches.stood.is_empty());
    }
    readers
}

fn every() -> [Wanted; 4] {
    [0, 1, 2, 3].map(all_of)
}

fn lose(w: &Timed, n: SegmentName, (first, last): (u64, u64)) {
    record_lost(&w.fs, n.file_id, first, last);
}

/// The segment of `all` gone is let go of when, and only when, the last of its positions is recorded.
#[test]
fn a_vanished_segment_facts_were_taken_from_is_forgotten_once_its_loss_is_recorded() {
    // The lowest, one in the middle, and the last sealed.
    for k in [0, 3, 7] {
        for missing_first in [true, false] {
            let mut w = Timed::new();
            w.seal(8);
            w.advance(5);
            let all = w.sealed();
            let (first, last) = w.sequences(all[k]);
            let mut readers = took_all(&mut w);
            remove(&w, &all[k..=k]);
            let short = if missing_first {
                (first + 1, last)
            } else {
                (first, last - 1)
            };
            let refused = |r: &mut LogReader, what: &str| {
                for _ in 0..2 {
                    let got = look(r, &every());
                    assert_eq!(got.complete, [false; 4], "{k} {missing_first} {what}");
                    let at = r.position_at(i64::MIN, &NONE).unwrap();
                    assert!(!at.complete, "{k} {missing_first} {what}");
                }
            };
            for r in &mut readers {
                refused(r, "no record");
            }
            lose(&w, all[k], short);
            for r in &mut readers {
                refused(r, "one position unrecorded");
            }
            let left = if missing_first { first } else { last };
            lose(&w, all[k], (left, left));
            let fresh = look(&mut w.reader(), &every());
            assert!(whole(&fresh) && fresh.hole.is_none());
            for r in &mut readers {
                let before = look(r, &[]).vanished;
                let got = look(r, &every());
                assert!(whole(&got) && got.hole.is_none(), "{k} {missing_first}");
                assert_eq!(got.facts, fresh.facts);
                assert!(!r.caches.stood.contains_key(&all[k].file_id));
                assert!(r.position_at(i64::MIN, &NONE).unwrap().complete);
                // Read in passes, the first of them before the record, it is not one read (Q-12936).
                assert!(got.vanished > 0 && got.vanished <= before + 1);
                assert_eq!(look(r, &every()).vanished, got.vanished);
            }
        }
    }
}

#[test]
fn position_at_goes_past_a_vanished_segment_once_its_loss_is_recorded() {
    let mut w = Timed::new();
    w.seal(6);
    let all = w.sealed();
    let at = w.reader().read_trailer(all[3]).unwrap().1.last_commit_time;
    let (first, last) = w.sequences(all[3]);
    let below = w.sequences(all[2]).1;
    let mut readers = took_all(&mut w);
    remove(&w, &all[3..4]);
    lose(&w, all[3], (first, last - 1));
    for r in &mut readers {
        assert!(!r.position_at(at, &NONE).unwrap().complete);
    }
    lose(&w, all[3], (last, last));
    for r in &mut readers {
        let got = r.position_at(at, &NONE).unwrap();
        assert!(got.complete);
        assert_eq!(got.position.unwrap().sequence, below);
        assert!(whole(&look(r, &every())));
    }
}

/// Which of the two a recorded loss names makes no difference: neither is let go of by the other's.
#[test]
fn two_vanished_neighbours_are_forgotten_once_both_losses_are_recorded() {
    for (one, other) in [(3, 4), (4, 3), (0, 1), (1, 0)] {
        let mut w = Timed::new();
        w.seal(8);
        let all = w.sealed();
        let spans = [one, other].map(|k| w.sequences(all[k]));
        let mut readers = took_all(&mut w);
        remove(&w, &[all[one], all[other]]);
        lose(&w, all[one], spans[0]);
        for r in &mut readers {
            for _ in 0..2 {
                assert_eq!(look(r, &every()).complete, [false; 4], "{one} {other}");
                assert!(!r.position_at(i64::MIN, &NONE).unwrap().complete);
            }
        }
        lose(&w, all[other], spans[1]);
        let fresh = look(&mut w.reader(), &every());
        for r in &mut readers {
            let got = look(r, &every());
            assert!(whole(&got), "{one} {other}");
            assert_eq!(got.facts, fresh.facts);
        }
    }
}

/// The facts were taken while it was in use: more was written to it before its seal.
#[test]
fn a_segment_read_while_in_use_is_missed_until_all_it_came_to_hold_is_recorded() {
    let mut w = Timed::new();
    w.seal(3);
    w.advance(5);
    let id = w.mark().file_id;
    let read = w.mark().last_sequence;
    let mut readers = took_all(&mut w);
    w.seal(5);
    let all = w.sealed();
    let n = *all.iter().find(|n| n.file_id == id).unwrap();
    let (first, last) = w.sequences(n);
    assert!((first..last).contains(&read));
    remove(&w, &[n]);
    lose(&w, n, (first, read));
    for r in &mut readers {
        assert_eq!(look(r, &every()).complete, [false; 4]);
    }
    lose(&w, n, (read + 1, last));
    for r in &mut readers {
        assert!(whole(&look(r, &every())));
    }
}

/// Its lower neighbours were released, so its first position is told by the record of that.
#[test]
fn a_vanished_segment_above_a_released_prefix_is_forgotten_once_its_loss_is_recorded() {
    let mut w = Timed::new();
    w.seal(6);
    let all = w.sealed();
    let (first, last) = w.sequences(all[2]);
    let mut readers = took_all(&mut w);
    record_released_through(&w.fs, &[(all[0], 0), (all[1], first - 1)]);
    remove(&w, &all[..3]);
    let settle = |r: &mut LogReader| match r.lookup(&every(), &NONE) {
        Err(ReaderError::Released { .. }) => look(r, &every()),
        got => got.unwrap(),
    };
    for r in &mut readers {
        assert_eq!(settle(r).complete, [false; 4]);
    }
    lose(&w, all[2], (first, last));
    for r in &mut readers {
        let got = settle(r);
        assert!(whole(&got) && got.released.is_some());
    }
}

/// The mark's own segment is where the log goes on, whatever is recorded of it.
#[test]
fn the_marks_own_segment_is_not_let_go_of_by_a_recorded_loss() {
    let mut w = Timed::new();
    w.seal_in(4, 1);
    for _ in 0..20 {
        w.advance(1);
    }
    let old = w.fs.read(&w.path_of(MARK)).unwrap();
    let named = w.mark().file_id;
    w.seal_in(6, 1);
    let all = w.sealed();
    let n = *all.iter().find(|n| n.file_id == named).unwrap();
    let span = w.sequences(n);
    let mut readers = Vec::new();
    for walks in [false, true] {
        let (mut r, seen) = watched(&mut w, SetAside::default());
        *seen.mark.lock().unwrap() = Some(old.clone());
        if walks {
            r.caches.spans_off();
        }
        look(&mut r, &every());
        assert!(r.caches.stood.contains_key(&named));
        readers.push(r);
    }
    remove(&w, &[n]);
    lose(&w, n, span);
    for r in &mut readers {
        assert_eq!(look(r, &every()).complete, [false; 4]);
        assert!(!r.wholly_lost(named, n.generation, (0, named)).unwrap());
    }
}

/// An older generation's last segment: nothing there says where it ended.
#[test]
fn a_vanished_segment_with_none_of_its_generation_above_stays_missed() {
    let mut w = Timed::new();
    w.seal(3);
    let restored = w.sealed();
    let (mut w, _) = restore(w, 1);
    w.seal(5);
    let mut readers = took_all(&mut w);
    let n = restored[2];
    let span = w.sequences(n);
    remove(&w, &[n]);
    lose(&w, n, span);
    for r in &mut readers {
        for _ in 0..2 {
            assert_eq!(look(r, &every()).complete, [false; 4]);
        }
    }
}

/// Whether `r` finds segment `file_id` of generation 0 gone and wholly lost.
fn lost(r: &LogReader, w: &Timed, file_id: u64) -> bool {
    r.wholly_lost(file_id, 0, w.mark().segment()).unwrap()
}

/// The recorded loss is of the gap below it.
#[test]
fn a_segment_still_there_is_not_let_go_of_by_the_loss_of_the_one_below_it() {
    let mut w = Timed::new();
    w.seal(6);
    let all = w.sealed();
    let span = w.sequences(all[2]);
    let r = w.reader();
    remove(&w, &all[2..3]);
    lose(&w, all[2], span);
    // Asked first: its own first position is not known to the reader yet.
    assert!(!lost(&r, &w, all[3].file_id));
    assert!(lost(&r, &w, all[2].file_id));
}

/// Q-7094: such a release gives no bound, so nothing says where the segment above it began.
#[test]
fn a_segment_above_a_release_without_a_range_stays_missed() {
    for ranged in [true, false] {
        let mut w = Timed::new();
        w.seal(6);
        let all = w.sealed();
        let [(_, one), (_, two), (_, last)] = [0, 1, 2].map(|k| w.sequences(all[k]));
        let r = w.reader();
        record_released_through(&w.fs, &[(all[0], one)]);
        if ranged {
            record_released_through(&w.fs, &[(all[1], two)]);
        } else {
            record_released_unranged(&w.fs, all[1]);
        }
        remove(&w, &all[..3]);
        lose(&w, all[2], (one + 1, last));
        assert_eq!(lost(&r, &w, all[2].file_id), ranged);
    }
}

/// Where the reader started says where a segment above that began, not one below.
#[test]
fn a_segment_below_where_the_reader_started_is_not_let_go_of_by_a_loss_above_it() {
    let mut w = Timed::new();
    w.seal(7);
    let all = w.sealed();
    let span = w.sequences(all[4]);
    let mut r = w.reader();
    let after = r.start_past(0, all[3].file_id).unwrap().unwrap();
    assert_eq!(after.sequence + 1, span.0);
    remove(&w, &all[..5]);
    lose(&w, all[4], span);
    assert!(lost(&r, &w, all[4].file_id));
    assert!(!lost(&r, &w, all[2].file_id));
}

/// Only the refreshes start past a segment that is gone.
#[test]
fn a_reader_started_past_a_segment_that_is_gone_looks_up_the_facts_below_it() {
    let mut w = Timed::new();
    w.seal(7);
    let all = w.sealed();
    let before = look(&mut w.reader(), &[all_of(1)]).facts.len();
    let span = w.sequences(all[4]);
    remove(&w, &all[4..5]);
    let mut r = w.reader();
    let run = r.start_past_gone(0, all[4].file_id).unwrap().unwrap();
    assert_eq!((run.first.sequence, run.last.sequence), span);
    assert!(!whole(&look(&mut r, &[all_of(1)])));
    lose(&w, all[4], span);
    let got = look(&mut r, &[all_of(1)]);
    assert!(whole(&got));
    let kept = |f: &&FoundFact| !(span.0..=span.1).contains(&f.position.sequence);
    assert_eq!(got.facts.iter().filter(kept).count(), got.facts.len());
    assert!(got.facts.iter().any(|f| f.position.sequence < span.0));
    assert!(got.facts.len() < before);
}

/// The segment a reader started past is there, or a released one is back, below a hole that stands.
#[test]
fn a_segment_passed_over_below_a_hole_is_not_listed_for_again_at_each_lookup() {
    for released in [false, true] {
        let mut w = Timed::new();
        w.seal(7);
        let all = w.sealed();
        let (mut r, seen) = watched(&mut w, SetAside::default());
        let bytes = w.fs.read(&w.path(all[0])).unwrap();
        if released {
            record_released(&w.fs, &all[..1]);
            remove(&w, &all[..1]);
        } else {
            assert!(r.start_past(0, all[0].file_id).unwrap().is_some());
        }
        remove(&w, &all[1..2]);
        assert!(!whole(&look(&mut r, &[all_of(1)])));
        if released {
            put_back(&w, all[0], &bytes);
        }
        seen.take();
        for _ in 0..3 {
            assert!(!whole(&look(&mut r, &[all_of(1)])));
        }
        assert_eq!(seen.take().2, 0, "released: {released}");
    }
}

/// The reader knows from before where the third segment, which reads no more, began. It is not told of the restore, so
/// that nothing says where the damaged end of the first lies.
#[test]
fn a_loss_at_the_marks_head_does_not_hold_a_segment_gone_in_an_older_generation() {
    let mut w = Timed::new();
    w.seal(3);
    let sealed = w.sealed();
    let first = times_of(&w, sealed[0]);
    let all: Vec<_> = (0..4).map(all_of).collect();
    remove(&w, &sealed[1..2]);
    let (mut w, _) = restore(w, 1);
    w.advance(10);
    let ones = |w: &World, n: SegmentName, back: Option<usize>| {
        let path = w.path(n);
        let len = w.fs.read(&path).unwrap().len();
        let from = back.map_or(0, |b| len - b);
        w.fs.poke(&path, from, &vec![0xFF; len - from]);
    };
    ones(&w, sealed[0], Some(END_MARKER_LEN + 40));
    let mut r = w.reader();
    assert_eq!(r.lookup(&all, &NONE).unwrap().complete, [false; 4]);
    ones(&w, sealed[2], None);
    let mark = w.mark().file_id;
    let open = SegmentName {
        generation: 1,
        file_id: mark,
        sealed: false,
    };
    ones(&w, open, None);
    for _ in 0..2 {
        let got = r.lookup(&first, &|f, _, _| f == mark).unwrap();
        assert_eq!(got.complete, [false; 4]);
    }
}
