//! A crash at every file operation of a rebuild, on each row and each way the unsynced work can end.

use std::collections::BTreeSet;

use kvik_log::store::LOG_DIR;
use kvik_log::writer::share::Background;

use super::tests::{ROWS, Row, State, report, settle, state, store, taken, turn, turns};
use super::*;
use crate::durable::repair::segment::loss_tests::Store;
use crate::durable::repair::segment::tests::sha;

/// What the disk keeps of the work no sync covered.
#[derive(Clone, Copy, Debug)]
enum Left {
    Kept,
    Dropped,
    Torn(u64),
}

const LEFT: [Left; 8] = [
    Left::Kept,
    Left::Dropped,
    Left::Torn(1),
    Left::Torn(2),
    Left::Torn(3),
    Left::Torn(4),
    Left::Torn(5),
    Left::Torn(6),
];

/// Where a crash left the rebuild.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum At {
    Before,
    /// The side file is being written.
    Writing,
    /// The side file is whole.
    Written,
    /// The old bytes have their second name.
    Linked,
    /// The old bytes no longer have the segment's name and nothing says so.
    Unrecorded,
    Recorded,
}

struct Run {
    listed: [u8; 32],
    old: Vec<u8>,
    new: Vec<u8>,
}

fn at(s: &Store, r: &Run) -> At {
    let got = state(s);
    let side = s.r.fs.read(&copy_tmp(&s.r.path()));
    if got.restatement == 1 {
        At::Recorded
    } else if got.bytes == r.new {
        At::Unrecorded
    } else if got.names.iter().any(|n| n.contains(".damaged-")) {
        At::Linked
    } else {
        match side {
            None => At::Before,
            Some(b) if b == r.new => At::Written,
            Some(_) => At::Writing,
        }
    }
}

/// What must hold at every start, before any turn.
fn check_start(s: &Store, r: &Run, why: &str) {
    let got = state(s);
    let kept = got
        .names
        .iter()
        .filter(|n| n.contains(".damaged-"))
        .any(|n| s.r.fs.read(&s.r.dir.join(LOG_DIR).join(n)).unwrap() == r.old);
    if got.restatement == 0 {
        assert!(got.bytes == r.old || kept, "{why}: the old bytes are gone");
        assert_eq!(got.description.hash, r.listed, "{why}");
    } else {
        assert_eq!(got.description.hash, sha(&got.bytes), "{why}");
        assert_eq!(
            s.r.fs.read_durable(&s.r.path()).unwrap(),
            got.bytes,
            "{why}"
        );
    }
    if got.description.hash != sha(&got.bytes) {
        assert!(!taken(s), "{why}: taken before its record");
    }
}

/// One run crashed after `n` operations, then the next start's: where the crash left it, and the end state.
/// `None` once the run ends before the crash.
fn crashed(row: Row, n: usize, left: Left, r: &Run) -> Option<(At, State)> {
    let why = format!("{row:?} after {n}, {left:?}");
    let s = store(row, &format!("crash-{n}-{left:?}"));
    let mut e = turn(&s);
    s.r.fs.crash_after(n);
    settle(&s, &mut e);
    if !s.r.fs.crashed() {
        return None;
    }
    drop(e);
    s.r.fs.restart();
    match left {
        Left::Kept => {}
        Left::Dropped => s.r.fs.power_loss(),
        Left::Torn(seed) => s.r.fs.power_loss_partial(seed ^ (n as u64) << 8),
    }
    let s = s.restarted();
    let at = at(&s, r);
    let s = s.reopen();
    check_start(&s, r, &why);
    turns(&s);
    let end = state(&s);
    let s = s.reopen();
    turns(&s);
    assert_eq!(state(&s), end, "{why}: a further start changes nothing");
    Some((at, end))
}

fn sweep(row: Row) {
    let twin = store(row, "crash-twin");
    let (old, listed) = (twin.r.bytes(), state(&twin).description.hash);
    turns(&twin);
    let want = state(&twin);
    assert_eq!(want.restated, 1, "{row:?}");
    let r = Run {
        listed,
        old,
        new: want.bytes.clone(),
    };
    let mut reached = BTreeSet::new();
    let mut n = 0;
    loop {
        let mut whole = false;
        for left in LEFT {
            match crashed(row, n, left, &r) {
                Some((at, end)) => {
                    reached.insert(at);
                    assert_eq!(end, want, "{row:?} after {n}, {left:?}: {at:?}");
                }
                None => whole = true,
            }
        }
        if whole {
            break;
        }
        n += 1;
    }
    let all = [
        At::Before,
        At::Writing,
        At::Written,
        At::Linked,
        At::Unrecorded,
        At::Recorded,
    ];
    assert_eq!(reached, BTreeSet::from(all), "{row:?}: {n} operations");
}

#[test]
fn a_crash_at_every_operation_with_damaged_seal_blocks_ends_as_the_run_without_one() {
    sweep(Row::Seal);
}

#[test]
fn a_crash_at_every_operation_with_a_lost_batch_ends_as_the_run_without_one() {
    sweep(Row::Batch);
}

#[test]
fn a_crash_at_every_operation_on_a_segment_sealed_over_damage_ends_as_the_run_without_one() {
    sweep(Row::SealedBad);
}

#[test]
fn a_crash_at_every_operation_on_a_segment_listed_with_a_bad_trailer_ends_as_the_run_without_one() {
    sweep(Row::BadTrailer);
}

#[test]
fn a_second_crash_in_the_resumed_run_ends_the_same() {
    for row in ROWS {
        let twin = store(row, "twice-twin");
        turns(&twin);
        let want = state(&twin);
        for n in 0..12 {
            let s = store(row, &format!("twice-{n}"));
            let mut e = turn(&s);
            super::tests::fail_the_record(&s, &mut e);
            drop(e);
            s.r.fs.restart();
            let s = s.reopen();
            let mut e = s.rebuilding(false, HashMap::new(), Some(report(&s)));
            s.r.fs.crash_after(n);
            settle(&s, &mut e);
            drop(e);
            s.r.fs.restart();
            s.r.fs.power_loss();
            let s = s.reopen();
            turns(&s);
            assert_eq!(state(&s), want, "{row:?} after {n}");
        }
    }
}

#[test]
fn a_renamed_file_is_not_called_damaged_while_the_interval_lengths_are_unknown() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for row in [Row::Seal, Row::Batch, Row::SealedBad] {
        let twin = store(row, "unknown-twin");
        turns(&twin);
        let want = state(&twin);
        let s = store(row, "unknown");
        let mut e = turn(&s);
        super::tests::fail_the_record(&s, &mut e);
        drop(e);
        s.r.fs.restart();
        let s = s.reopen();
        let mid = state(&s);
        let known = Arc::new(AtomicBool::new(false));
        let k = known.clone();
        let mut e = turn(&s);
        e.rebuild_with(Parts {
            intervals: Box::new(move |_| k.load(Ordering::SeqCst).then(HashMap::new)),
            job: None,
            report: Some(report(&s)),
        });
        // Each wait ends at rest, not in a turn that spins.
        settle(&s, &mut e);
        assert_ne!(e.next(), Next::Idle, "{row:?}: due again");
        assert_eq!(state(&s), mid, "{row:?}: nothing recorded");
        known.store(true, Ordering::SeqCst);
        settle(&s, &mut e);
        assert_eq!(state(&s), want, "{row:?}");
    }
}
