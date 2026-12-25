use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use proptest::prelude::*;

use super::*;

fn p(sequence: u64) -> LogPos {
    LogPos {
        generation: 1,
        sequence,
    }
}

fn root(seq: u64, k: LogPos) -> Root {
    Root {
        header: kvik_log::header::FileHeader::new(kvik_tree::root::KIND, 1, seq, 0, [7; 16]),
        seq,
        checkpoint: k,
        lost: 0,
        reset: kvik_log::mark::ResetStamp::default(),
        next_file_id: 1,
        floor: 0,
        levels: kvik_tree::LEVELS.to_vec(),
        parts: Vec::new(),
        covered: Vec::new(),
        floors: Vec::new(),
        retired: Vec::new(),
    }
}

fn serving(d: Dirty) -> Dirty {
    d.serve_from(&root(0, LogPos::default()));
    d
}

/// The marks of `s` over `[from, to)`, by asking for each quarter-hour of it.
fn marked(d: &Dirty, s: u32, from: i64, to: i64) -> Vec<i64> {
    let x = d.dirty_in(s, from, to).expect("serving");
    (from..to)
        .step_by(QUARTER as usize)
        .filter(|&q| x.marks(q))
        .collect()
}

#[test]
fn dirty_in_answers_through_keys_days_and_series_marks() {
    let d = serving(Dirty::with_bounds(3, 100));
    // Keys: within the range, at its end and of another series.
    d.begin(&[(1, QUARTER), (1, DAY), (2, 2 * QUARTER)]);
    let x = d.dirty_in(1, 0, DAY).unwrap();
    assert_eq!((x.whole, x.days.len()), (false, 0));
    assert_eq!(x.quarters, [QUARTER]);
    assert_eq!(marked(&d, 1, 0, DAY), [QUARTER]);
    // From inside a quarter-hour, that quarter-hour is in the range.
    let inside = d.dirty_in(1, QUARTER + 5, DAY).unwrap();
    assert_eq!(inside.quarters, [QUARTER]);
    // A fourth key folds the series with the most into day marks, over quarter-hours no key named.
    d.begin(&[(1, 2 * QUARTER)]);
    let x = d.dirty_in(1, 5 * QUARTER, DAY + QUARTER).unwrap();
    assert_eq!(
        (x.whole, &x.days[..], x.quarters.len()),
        (false, &[0, DAY][..], 0)
    );
    assert!(x.marks(5 * QUARTER) && x.marks(DAY));
    assert_eq!(marked(&d, 2, 0, DAY), [2 * QUARTER]);
    // A series mark covers every quarter-hour.
    d.rebuild(1);
    assert!(d.dirty_in(1, 40 * DAY, 41 * DAY).unwrap().whole);
    assert_eq!(marked(&d, 1, 40 * DAY, 41 * DAY).len(), 96);
    assert!(!d.dirty_in(2, 40 * DAY, 41 * DAY).unwrap().whole);
}

#[test]
fn dirty_in_answers_at_the_ends_of_time() {
    let d = serving(Dirty::default());
    d.begin(&[(1, 0)]);
    for (from, to) in [(i64::MIN, i64::MAX), (i64::MIN, 1), (0, i64::MAX)] {
        assert_eq!(d.dirty_in(1, from, to).unwrap().quarters, [0]);
    }
    for (from, to) in [(5, 5), (i64::MIN, i64::MIN), (i64::MAX, i64::MAX), (9, 3)] {
        assert!(d.dirty_in(1, from, to).unwrap().days.is_empty());
    }
}

#[test]
fn dirty_in_says_nothing_before_the_start_scan_has_filled_the_set() {
    let d = Dirty::default();
    d.begin(&[(1, 0)]);
    assert!(d.dirty_in(1, 0, DAY).is_none());
    // A root published before then does not make the set complete.
    d.root_moved(&root(4, p(3)));
    d.checkpointed((&[], &[], &BTreeSet::new()), p(3), &root(5, p(3)));
    assert!(d.dirty_in(1, 0, DAY).is_none());
    d.serve_from(&root(5, p(3)));
    assert_eq!(d.dirty_in(1, 0, DAY).unwrap().root.seq, 5);
    d.root_moved(&root(6, p(3)));
    assert_eq!(d.dirty_in(1, 0, DAY).unwrap().root.seq, 6);
}

/// A quarter-hour seen without its mark is seen with a root that covers the fact.
#[test]
fn a_checkpoints_root_and_its_clearing_are_seen_together() {
    let d = serving(Dirty::default());
    let (settled, done) = (AtomicU64::new(0), AtomicBool::new(false));
    let key = [(1, 0)];
    std::thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    let at = settled.load(Ordering::SeqCst);
                    let x = d.dirty_in(1, 0, DAY).unwrap();
                    assert!(
                        x.marks(0) || x.root.checkpoint.sequence >= at,
                        "no mark over a root at {:?}, a fact at {at}",
                        x.root.checkpoint
                    );
                }
            });
        }
        for i in 1..=30_000u64 {
            d.begin(&key);
            d.settle(&key, Ok(Some(p(i))));
            settled.store(i, Ordering::SeqCst);
            d.checkpointed((&key, &[], &BTreeSet::new()), p(i), &root(i, p(i)));
        }
        done.store(true, Ordering::SeqCst);
    });
}

#[derive(Clone, Debug)]
enum Op {
    Begin(Vec<Key>),
    Settle(usize, bool),
    Rebuild(u32),
    Escalate(usize),
    Checkpoint(u64),
}

fn key() -> impl Strategy<Value = Key> {
    (0u32..3, 0i64..4, 0i64..96).prop_map(|(s, d, q)| (s, d * DAY + q * QUARTER))
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => prop::collection::vec(key(), 1..12).prop_map(Op::Begin),
        3 => (any::<usize>(), any::<bool>()).prop_map(|(i, ok)| Op::Settle(i, ok)),
        1 => (0u32..3).prop_map(Op::Rebuild),
        1 => (1usize..200).prop_map(Op::Escalate),
        2 => (0u64..4).prop_map(Op::Checkpoint),
    ]
}

proptest! {
    /// `dirty_in` marks exactly the quarter-hours some mark covers, whatever the marks were folded into.
    #[test]
    fn dirty_in_marks_what_the_set_covers(
        ops in prop::collection::vec(op(), 1..40),
        bounds in (4usize..40, 1usize..6),
        (series, from, len) in (0u32..3, 0i64..4 * 96, 1i64..3 * 96),
    ) {
        let d = serving(Dirty::with_bounds(bounds.0, bounds.1));
        let mut open: Vec<Vec<Key>> = Vec::new();
        let mut at = 0;
        let mut seq = 0;
        for o in ops {
            match o {
                Op::Begin(ks) => {
                    d.begin(&ks);
                    open.push(ks);
                }
                Op::Settle(i, ok) if !open.is_empty() => {
                    let ks = open.swap_remove(i % open.len());
                    at += 1;
                    d.settle(&ks, Ok(ok.then(|| p(at))));
                }
                Op::Settle(..) => {}
                Op::Rebuild(s) => {
                    at += 1;
                    d.rebuild(s);
                    d.settle_rebuild(s, Ok(Some(p(at))));
                }
                Op::Escalate(n) => {
                    d.bound_work(n);
                }
                Op::Checkpoint(behind) => {
                    let k = p(at.saturating_sub(behind));
                    let (keys, days, series) = d.take();
                    seq += 1;
                    d.checkpointed((&keys, &days, &series), k, &root(seq, k));
                }
            }
            let (from, to) = (from * QUARTER, (from + len) * QUARTER);
            let x = d.dirty_in(series, from, to).unwrap();
            prop_assert_eq!(x.root.seq, seq);
            for q in (from..to).step_by(QUARTER as usize) {
                prop_assert_eq!(x.marks(q), d.covering((series, q)).is_some(), "{}", q);
            }
        }
    }
}
