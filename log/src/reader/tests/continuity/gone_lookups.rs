//! Lookups of a reader that took facts from a segment since taken away: they go on once recorded losses hold every
//! position it may have held (Q-13151, Q-13453, Q-13454), each by the summary and by the walk.

use super::gone::{running, take_away};
use super::*;
use crate::reader::{FoundFact, Lookup};

const NONE: fn(u64, u64, u64) -> bool = |_, _, _| false;

fn opened(fs: &Arc<MemFs>, id: u8, walks: bool) -> LogReader {
    let mut r = reader(fs, id);
    if walks {
        r.caches.spans_off();
    }
    r
}

/// A lookup of everything, made again once when a segment was released, as a caller does.
fn ask(r: &mut LogReader) -> Lookup {
    match r.lookup(&wanted(), &NONE) {
        Err(ReaderError::Released { .. }) => r.lookup(&wanted(), &NONE).unwrap(),
        got => got.unwrap(),
    }
}

fn whole(l: &Lookup) -> bool {
    l.complete.iter().all(|&c| c)
}

/// A reader that took facts from every segment.
fn warm(fs: &Arc<MemFs>, walks: bool) -> LogReader {
    let mut r = opened(fs, 50, walks);
    assert!(whole(&ask(&mut r)));
    let mark = r.read_mark().unwrap().file_id;
    for n in names(fs).iter().filter(|n| n.file_id <= mark) {
        assert!(r.caches.stood.contains_key(&n.file_id), "{n:?}");
    }
    r
}

fn agrees(r: &mut LogReader, fs: &Arc<MemFs>, walks: bool, what: &str) -> Vec<FoundFact> {
    let new = ask(&mut opened(fs, 51, walks));
    assert!(whole(&new), "{what}: new");
    for call in 0..2 {
        let got = ask(r);
        assert!(whole(&got), "{what}: call {call}");
        assert!(got.facts == new.facts, "{what}: call {call}");
        assert_eq!(got.released, new.released, "{what}: call {call}");
    }
    new.facts
}

fn incomplete(r: &mut LogReader, what: &str) {
    for call in 0..2 {
        assert!(!whole(&ask(r)), "{what}: call {call}");
    }
}

fn lose(fs: &MemFs, spans: &Spans, n: SegmentName) {
    let (first, last) = spans[&n.file_id];
    record_lost(fs, n.file_id, first, last);
}

fn both(f: impl Fn(bool)) {
    for walks in [false, true] {
        f(walks);
    }
}

#[test]
fn a_lookup_goes_on_once_losses_hold_all_of_a_segment_taken_away_that_it_took_facts_from() {
    both(|walks| {
        let (.., all, _) = running();
        for k in [0, 2, all.len() - 1] {
            let (fs, log, all, spans) = running();
            let what = format!("{k}, walks {walks}");
            let mut r = warm(&fs, walks);
            let before = ask(&mut r).facts;
            let gone = all[k];
            lose(&fs, &spans, gone);
            take_away(&fs, &[gone]);
            let after = agrees(&mut r, &fs, walks, &what);
            let (first, last) = spans[&gone.file_id];
            let kept = before
                .into_iter()
                .filter(|f| !(first..=last).contains(&f.position.sequence));
            assert!(kept.eq(after), "{what}");
            assert!(!r.caches.stood.contains_key(&gone.file_id));
            let sealed = names(&fs).len();
            for t in 300..400 {
                let items = (0..20).map(|i| fact(i, t, t as u64)).collect();
                log.submit(items).unwrap().wait().unwrap();
            }
            log.shutdown().unwrap();
            assert!(names(&fs).len() > sealed);
            agrees(&mut r, &fs, walks, &format!("{what}, written on"));
        }
    });
}

#[test]
fn a_segment_taken_away_that_losses_hold_only_in_part_leaves_lookups_incomplete() {
    both(|walks| {
        for k in [0, 2] {
            for short in [None, Some((1, 0)), Some((0, 1))] {
                let (fs, all, spans) = stopped();
                let what = format!("{k}, {short:?}, walks {walks}");
                let mut r = warm(&fs, walks);
                let gone = all[k];
                let (first, last) = spans[&gone.file_id];
                take_away(&fs, &[gone]);
                if let Some((a, z)) = short {
                    record_lost(&fs, gone.file_id, first + a, last - z);
                }
                incomplete(&mut r, &what);
                match short {
                    None => lose(&fs, &spans, gone),
                    Some((1, _)) => record_lost(&fs, gone.file_id, first, first),
                    Some(_) => record_lost(&fs, gone.file_id, last, last),
                }
                agrees(&mut r, &fs, walks, &what);
            }
        }
    });
}

#[test]
fn two_segments_taken_away_side_by_side_are_forgotten_only_once_both_are_lost() {
    both(|walks| {
        for (one, other) in [(1, 2), (2, 1), (1, 3), (3, 1), (0, 1), (1, 0)] {
            let (fs, all, spans) = stopped();
            let what = format!("{one} then {other}, walks {walks}");
            let mut r = warm(&fs, walks);
            take_away(&fs, &[all[one], all[other]]);
            lose(&fs, &spans, all[one]);
            incomplete(&mut r, &what);
            lose(&fs, &spans, all[other]);
            agrees(&mut r, &fs, walks, &what);
        }
    });
}

/// The gap up to the next segment was found covered while the first of the two was there.
#[test]
fn a_covered_gap_that_widens_is_judged_again() {
    both(|walks| {
        let (fs, all, spans) = stopped();
        let what = format!("walks {walks}");
        lose(&fs, &spans, all[2]);
        take_away(&fs, &[all[2]]);
        // Nothing is taken from the one that goes next.
        let mut r = opened(&fs, 50, walks);
        let none = Wanted {
            series_id: 99,
            ..wanted()[0]
        };
        let got = r.lookup(&[none], &NONE).unwrap();
        assert!(whole(&got) && got.facts.is_empty(), "{what}");
        take_away(&fs, &[all[1]]);
        incomplete(&mut r, &what);
        lose(&fs, &spans, all[1]);
        agrees(&mut r, &fs, walks, &what);
    });
}

#[test]
fn the_lowest_segment_above_a_released_prefix_is_forgotten_once_lost() {
    both(|walks| {
        for ranged in [true, false] {
            let (fs, all, spans) = stopped();
            let what = format!("ranged {ranged}, walks {walks}");
            list_sealed(&fs, &all);
            let mut r = warm(&fs, walks);
            let released: Vec<_> = (all[..2].iter())
                .map(|n| (*n, spans[&n.file_id].1))
                .collect();
            if ranged {
                record_released_through(&fs, &released);
            } else {
                record_released(&fs, &all[..2]);
            }
            take_away(&fs, &all[..3]);
            incomplete(&mut r, &what);
            let (first, last) = spans[&all[2].file_id];
            record_lost(&fs, all[2].file_id, first + 1, last);
            incomplete(&mut r, &what);
            record_lost(&fs, all[2].file_id, first, first);
            if ranged {
                agrees(&mut r, &fs, walks, &what);
            } else {
                // Where the released prefix ends is not known.
                incomplete(&mut r, &what);
            }
        }
    });
}

#[test]
fn a_released_segment_that_losses_cover_is_still_released_to_a_lookup() {
    both(|walks| {
        for released in [1, 3] {
            let (fs, all, spans) = stopped();
            let what = format!("{released}, walks {walks}");
            list_sealed(&fs, &all);
            let mut r = warm(&fs, walks);
            let through: Vec<_> = (all[..released].iter())
                .map(|n| (*n, spans[&n.file_id].1))
                .collect();
            record_released_through(&fs, &through);
            for &n in &all[..released] {
                lose(&fs, &spans, n);
            }
            take_away(&fs, &all[..released]);
            let mark = r.read_mark().unwrap().segment();
            for n in &all[..released] {
                assert!(!r.wholly_lost(n.file_id, 0, mark).unwrap(), "{what}");
            }
            let got = ask(&mut r);
            assert!(got.released.is_some() && whole(&got), "{what}");
            assert_eq!(got.vanished, 0, "{what}");
            agrees(&mut r, &fs, walks, &what);
        }
    });
}

#[test]
fn a_segment_gone_below_a_released_one_is_not_told_lost() {
    let (fs, all, spans) = stopped();
    list_sealed(&fs, &all);
    let r = reader(&fs, 50);
    let mark = r.read_mark().unwrap().segment();
    lose(&fs, &spans, all[1]);
    take_away(&fs, &all[1..3]);
    assert!(!r.wholly_lost(all[1].file_id, 0, mark).unwrap());
    record_released_through(&fs, &[(all[2], spans[&all[2].file_id].1)]);
    assert!(!r.wholly_lost(all[1].file_id, 0, mark).unwrap());
    lose(&fs, &spans, all[2]);
    assert!(!r.wholly_lost(all[1].file_id, 0, mark).unwrap());
}

#[test]
fn the_marks_own_segment_is_never_forgotten_as_lost() {
    both(|walks| {
        let (fs, ..) = stopped();
        let mut r = warm(&fs, walks);
        let mark = r.read_mark().unwrap().segment();
        let own = *names(&fs).iter().find(|n| n.file_id == mark.1).unwrap();
        take_away(&fs, &[own]);
        record_lost(&fs, own.file_id, 1, u64::MAX);
        incomplete(&mut r, "the mark's");
        for file_id in [own.file_id, own.file_id + 1] {
            assert!(!r.wholly_lost(file_id, 0, mark).unwrap());
        }
        assert!(r.caches.stood.contains_key(&own.file_id));
    });
}

#[test]
fn a_segment_still_there_is_never_told_lost() {
    let (fs, all, spans) = stopped();
    lose(&fs, &spans, all[2]);
    let r = reader(&fs, 50);
    let mark = r.read_mark().unwrap().segment();
    let id = all[2].file_id;
    assert!(!r.wholly_lost(id, 0, mark).unwrap());
    let open = segment_path(SegmentName {
        sealed: false,
        ..all[2]
    });
    fs.rename(&segment_path(all[2]), &open).unwrap();
    assert!(!r.wholly_lost(id, 0, mark).unwrap());
    fs.remove_file(&open).unwrap();
    assert!(r.wholly_lost(id, 0, mark).unwrap());
}

#[test]
fn position_at_is_complete_after_a_wholly_lost_segment_is_taken_away() {
    both(|walks| {
        for k in [0, 2] {
            let (fs, all, spans) = stopped();
            let what = format!("{k}, walks {walks}");
            let mut r = warm(&fs, walks);
            let (_, t, _) = r.read_trailer(all[k]).unwrap_or_else(|_| panic!("{what}"));
            let at = t.last_commit_time;
            take_away(&fs, &[all[k]]);
            for _ in 0..2 {
                assert!(!r.position_at(at, &NONE).unwrap().complete, "{what}");
            }
            lose(&fs, &spans, all[k]);
            let new = reader(&fs, 51).position_at(at, &NONE).unwrap();
            assert!(new.complete, "{what}: new");
            for _ in 0..2 {
                assert_eq!(r.position_at(at, &NONE).unwrap(), new, "{what}");
            }
        }
    });
}

#[test]
fn a_read_of_two_passes_sees_a_lost_segment_vanish_between_them() {
    both(|walks| {
        let (fs, all, spans) = stopped();
        let mut r = warm(&fs, walks);
        assert_eq!(ask(&mut r).vanished, 0);
        lose(&fs, &spans, all[2]);
        take_away(&fs, &all[2..3]);
        for _ in 0..3 {
            assert_eq!(ask(&mut r).vanished, 1, "walks {walks}");
        }
    });
}

#[test]
fn a_lookup_asks_the_manifest_of_a_lost_segment_only_until_it_is_forgotten() {
    both(|walks| {
        let (fs, all, spans) = stopped();
        let (mut r, c) = super::released::counting(&fs, 50);
        if walks {
            r.caches.spans_off();
        }
        let mut opens = || {
            let before = c.manifest_opens.load(Ordering::SeqCst);
            assert!(whole(&ask(&mut r)));
            c.manifest_opens.load(Ordering::SeqCst) - before
        };
        opens();
        assert_eq!((opens(), opens()), (0, 0));
        lose(&fs, &spans, all[2]);
        assert_eq!(opens(), 0, "still there");
        take_away(&fs, &all[2..3]);
        assert!(opens() > 0);
        assert_eq!((opens(), opens()), (0, 0));
    });
}

/// Q-13453: neither the present segment before it nor the released prefix says where it began, though the losses hold
/// every position from the first on.
#[test]
fn a_lost_segment_whose_first_position_cannot_be_told_is_not_told_lost() {
    let (fs, all, spans) = stopped();
    let r = reader(&fs, 50);
    let mark = r.read_mark().unwrap().segment();
    for n in &all[..2] {
        lose(&fs, &spans, *n);
    }
    take_away(&fs, &all[1..2]);
    assert!(r.wholly_lost(all[1].file_id, 0, mark).unwrap());
    let path = segment_path(all[0]);
    let len = fs.read(&path).unwrap().len();
    fs.poke(&path, len - 64, &[0xff; 64]);
    assert!(!r.wholly_lost(all[1].file_id, 0, mark).unwrap());

    let (fs, all, spans) = stopped();
    let r = reader(&fs, 50);
    let mark = r.read_mark().unwrap().segment();
    for n in &all[1..3] {
        lose(&fs, &spans, *n);
    }
    // The second of the released two is named without its range.
    let ranged = description(all[0]);
    let mut unranged = description(all[1]);
    unranged[2] = 0;
    let mut first = ranged;
    first[32..40].copy_from_slice(&spans[&all[0].file_id].1.to_le_bytes());
    append(
        &fs,
        RECORD_RESIDENCE,
        &[(1, first), (1, unranged), (2, vec![1])],
    );
    take_away(&fs, &all[..3]);
    assert!(!r.wholly_lost(all[2].file_id, 0, mark).unwrap());
}

#[test]
fn a_segment_that_cannot_be_judged_now_is_not_forgotten() {
    let (fs, all, spans) = stopped();
    let mut r = warm(&fs, false);
    let mark = r.read_mark().unwrap().segment();
    let id = all[2].file_id;
    take_away(&fs, &all[2..3]);
    fs.fail_reads(Some("MANIFEST"));
    assert!(r.wholly_lost(id, 0, mark).is_err());
    assert_eq!(r.unlost(vec![id], mark), [id]);
    assert!(r.caches.stood.contains_key(&id));
    fs.fail_reads(None);
    incomplete(&mut r, "no loss recorded");
    lose(&fs, &spans, all[2]);
    assert!(r.unlost(vec![id], mark).is_empty());
    agrees(&mut r, &fs, false, "lost");
}
