//! Lookups of a reader that knew a sealed segment before it was replaced by a shorter one (Q-13152) or taken away under
//! recorded losses (Q-13151): they answer as a new reader's do.

mod swap_rig;

use std::cmp::Ordering;
use std::collections::BTreeSet;

use kvik_log::fs::{Fs, MemFs};
use kvik_log::reader::{LogReader, Wanted, WantedAt};
use kvik_log::writer::Position;
use swap_rig::*;

/// What segment 2 was when the warm reader mapped it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Mapped {
    /// The mark's.
    Live,
    /// Before the mark's, not sealed yet.
    Unsealed,
    Sealed,
}

fn all_of(series_id: u32) -> Wanted {
    Wanted {
        series_id,
        from: i64::MIN,
        to: i64::MAX,
    }
}

fn map(warm: &mut LogReader, fs: &MemFs) {
    let wanted: Vec<_> = (1..=8).map(all_of).collect();
    let got = warm.lookup(&wanted, &|_, _, _| false).unwrap();
    assert!(got.complete.iter().all(|&c| c));
    assert_eq!(got.durable.sequence, mark(fs).last_sequence);
}

fn len(fs: &MemFs, file_id: u64) -> u64 {
    fs.read(&present(fs, file_id)).unwrap().len() as u64
}

/// Segment 2 of batches of `n` facts, but for a few before them, loses the last `dropped` after `mapped`, recorded,
/// and is sealed without them; how the end of its batches lies to the new file's, and its length to the new one.
fn agree_after(mapped: Mapped, series: u32, n: usize, dropped: usize) -> (Ordering, Ordering) {
    let mut rig = Rig::new(false);
    let mut warm = reader(&rig.fs, 1);
    rig.commit_into(2, 6, series);
    while rig.commit(n, series).file_id == 2 {
        if mapped == Mapped::Live {
            map(&mut warm, &rig.fs);
        }
    }
    rig.commit_into(4, 6, series);
    if mapped == Mapped::Unsealed {
        map(&mut warm, &rig.fs);
    }
    let whole = read_all(&rig.fs, 9);
    let all = batches(&rig.fs, 2);
    let (kept, lost) = all.split_at(all.len() - dropped);
    let old = (all[all.len() - 1].end, len(&rig.fs, 2));
    let (fs, old) = if mapped == Mapped::Sealed {
        let fs = rig.restart();
        map(&mut warm, &fs);
        let old = (old.0, len(&fs, 2));
        damage(&fs, 2, lost);
        record(&fs, 2, lost);
        swap(&fs, 2);
        (fs, old)
    } else {
        damage(&rig.fs, 2, lost);
        (rig.restart(), old)
    };
    assert_eq!(batches(&fs, 2), kept);
    let what = format!("{mapped:?}, {series} series, {dropped} dropped of {n}");
    let new = look(&mut reader(&fs, 2), &fs, &whole);
    assert!(new.iter().all(|f| f.1.iter().all(|&c| c)), "{what}");
    for _ in 0..2 {
        assert_eq!(look(&mut warm, &fs, &whole), new, "{what}");
    }
    let now = len(&fs, 2);
    (old.0.cmp(&now), old.1.cmp(&now))
}

#[test]
fn a_warm_and_a_new_reader_agree_after_a_reseal_shorter_by_less_as_much_and_more_than_its_seal_blocks()
 {
    for mapped in [Mapped::Live, Mapped::Unsealed, Mapped::Sealed] {
        let (mut ends, mut lens) = (BTreeSet::new(), BTreeSet::new());
        for (series, n) in (1..=36).flat_map(|s| (1..=4).map(move |n| (s, n))) {
            for dropped in 1..=3 {
                let (end, len) = agree_after(mapped, series, n, dropped);
                ends.insert(end);
                lens.insert(len);
            }
        }
        assert_eq!(ends.len(), 3, "{mapped:?}: {ends:?}");
        // An unsealed file may even be as long as the sealed one that replaces it, or shorter.
        let of = if mapped == Mapped::Sealed { 1 } else { 3 };
        assert_eq!(lens.len(), of, "{mapped:?}: {lens:?}");
    }
}

/// What the warm reader's first call after the segment was replaced is.
#[derive(Clone, Copy, Debug)]
enum First {
    /// Of every series: the segment is read whole.
    Whole,
    /// Of one series, read through the segment's series batches: only its index is held.
    Listed,
    /// By position.
    At,
}

/// The last sealed segment, 3, and one below it.
fn targets() -> impl Iterator<Item = (u64, First)> {
    [2, 3]
        .into_iter()
        .flat_map(|target| [First::Whole, First::Listed, First::At].map(|first| (target, first)))
}

/// Segment `target` is replaced without its last `dropped` batches, of one fact each, a loss recorded for all their
/// positions but the first `untold`; and once more for those.
fn incomplete_until_recorded(target: u64, first: First, dropped: usize, untold: u64) {
    // The running writer seals with series batches; a start does not.
    let mut rig = Rig::new(true);
    rig.commit_into(4, 1, 8);
    let Rig { fs, w, .. } = rig;
    drop(w);
    let whole = read_all(&fs, 9);
    let wanted: Vec<_> = match first {
        First::Whole => (1..=8).map(all_of).collect(),
        First::Listed | First::At => vec![all_of(1)],
    };
    let ask = |r: &mut LogReader| {
        let got = r.lookup(&wanted, &|_, _, _| false).unwrap();
        (got.complete.iter().all(|&c| c), got.segments_listed)
    };
    let mut warm = reader(&fs, 1);
    let listed = !matches!(first, First::Whole);
    let (complete, by_list) = ask(&mut warm);
    assert_eq!((complete, by_list > 1), (true, listed));
    let all = batches(&fs, target);
    let lost = &all[all.len() - dropped..];
    let gap = Batch {
        end: lost[dropped - 1].end,
        last: lost[dropped - 1].last,
        ..lost[0]
    };
    let mut known = [gap; 2];
    known[0].last = gap.first + untold - 1;
    known[1].first = gap.first + untold;
    damage(&fs, target, lost);
    if known[1].first <= gap.last {
        record(&fs, target, &known[1..]);
    }
    swap(&fs, target);
    if matches!(first, First::At) {
        let (sequence, row) = whole.range(all[0].first..).next().unwrap();
        let at = WantedAt {
            series_id: row.series_id,
            t: row.t,
            position: Position {
                generation: 0,
                sequence: *sequence,
            },
        };
        let got = warm.lookup_at(&[at], &|_, _, _| false).unwrap();
        assert_eq!((got.facts.len(), &got.complete[..]), (1, &[true][..]));
    }
    let what = format!("{target}, {first:?}, {dropped} dropped, {untold} untold");
    for call in 0..3 {
        assert!(!ask(&mut warm).0, "{what}: call {call}");
        assert!(!ask(&mut reader(&fs, 2)).0, "{what}: new");
    }
    record(&fs, target, &known[..1]);
    for _ in 0..2 {
        assert!(ask(&mut warm).0, "{what}: recorded");
        assert!(ask(&mut reader(&fs, 2)).0, "{what}: new, recorded");
    }
}

#[test]
fn a_range_over_a_tail_dropped_with_no_loss_recorded_stays_incomplete() {
    for (target, first) in targets() {
        for dropped in [1, 6] {
            incomplete_until_recorded(target, first, dropped, dropped as u64);
        }
    }
}

#[test]
fn a_range_over_a_dropped_tail_recorded_but_for_one_position_stays_incomplete() {
    for (target, first) in targets() {
        for dropped in [2, 6] {
            incomplete_until_recorded(target, first, dropped, 1);
        }
    }
}

/// `target`, first replaced without its last batch if `shorter`, is taken away with all of its batches recorded lost.
fn agree_after_removal(target: u64, shorter: bool, met: bool) {
    let mut rig = Rig::new(true);
    rig.commit_into(6, 3, 8);
    let Rig { fs, w, .. } = rig;
    drop(w);
    let whole = read_all(&fs, 9);
    let mut warm = reader(&fs, 1);
    map(&mut warm, &fs);
    let what = format!("{target}, shorter {shorter}, met {met}");
    let all = batches(&fs, target);
    if shorter {
        let lost = &all[all.len() - 1..];
        damage(&fs, target, lost);
        record(&fs, target, lost);
        swap(&fs, target);
        if met {
            map(&mut warm, &fs);
        }
    }
    record(&fs, target, &all);
    fs.remove_file(&present(&fs, target)).unwrap();
    let new = look(&mut reader(&fs, 2), &fs, &whole);
    assert!(new[0].1.iter().all(|&c| c), "{what}: new");
    let gone = all[0].first..=all[all.len() - 1].last;
    assert!(
        new[0]
            .0
            .iter()
            .all(|f| !gone.contains(&f.position.sequence))
    );
    for _ in 0..2 {
        assert_eq!(look(&mut warm, &fs, &whole), new, "{what}");
    }
}

#[test]
fn a_warm_and_a_new_reader_agree_after_a_segment_is_taken_away_under_recorded_losses() {
    for target in [1, 3, 5] {
        for (shorter, met) in [(false, false), (true, false), (true, true)] {
            agree_after_removal(target, shorter, met);
        }
    }
}
