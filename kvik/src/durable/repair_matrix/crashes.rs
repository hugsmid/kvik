//! Row 14: a stop at each file operation of the engine's closing record, by each of its three writers, and of the
//! records of a damaged sealed segment. After the next start and a step of the turn, each record is there once.

use kvik_log::fs::FaultOp;

use super::base::{BARE, COVERED, ONE};
use super::segments::By;
use super::*;
use crate::durable::acks::catalogue;
use crate::durable::repair::driver::closed;

/// The closing records of `identity` on `fs`.
fn closings(p: &Pair, identity: Position) -> usize {
    let c = catalogue(&p.fs, Path::new(DIR), &p.w.store_id).unwrap();
    closed(&c).get(&identity).copied().unwrap_or_default()
}

/// Stops `write` after 0, 1, ... file operations until one run ends whole, each time from the state `before` leaves.
fn one_closing_whatever_the_stop(before: fn(&mut Pair) -> Position, write: fn(&mut Pair)) {
    for power in [false, true] {
        let mut on_disk = BTreeSet::new();
        for n in 0.. {
            let mut p = Pair::new(Base::Released, quiet());
            let lost = before(&mut p);
            assert_eq!(closings(&p, lost), 0);
            p.fs.clear_ops();
            p.fs.crash_after(n);
            write(&mut p);
            let whole = !p.fs.crashed();
            let ops = p.fs.ops();
            // The stop may refuse the last writes of a shutdown; the lock is given back either way.
            let _ = p.w.shutdown();
            p.twin.model.crash();
            if power {
                p.fs.power_loss();
                p.config.env.reboot();
            } else {
                p.fs.restart();
            }
            on_disk.insert(closings(&p, lost));
            p.start();
            p.repair_turn();
            assert_eq!(
                closings(&p, lost),
                1,
                "stopped after {n}, power loss {power}"
            );
            assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
            if whole {
                // Every operation of the whole run was a stop, the record's write and sync among them.
                let manifest = Path::new(DIR).join(kvik_files::MANIFEST);
                for op in [FaultOp::Write, FaultOp::Sync] {
                    assert!(ops.iter().any(|o| o.op == op && o.path == manifest));
                }
                break;
            }
        }
        // A stop before the record's write leaves none, one before its sync leaves it.
        assert_eq!(on_disk, BTreeSet::from([0, 1]));
    }
}

/// A file lost and its wait ended, with no step since.
fn due(p: &mut Pair) -> Position {
    let lost = p.lose(ONE);
    p.advance(DAY);
    lost
}

#[test]
fn row_14_a_crash_at_each_write_of_the_steps_closing_record_leaves_one() {
    one_closing_whatever_the_stop(due, |p| p.tasks.repair_turn());
    one_closing_whatever_the_stop(due, |p| {
        p.w.drive_repair();
    });
}

#[test]
fn row_14_a_crash_at_each_write_of_repair_dones_closing_record_leaves_one() {
    let before = |p: &mut Pair| {
        let lost = p.lose(ONE);
        // `repair_done` is not remembered (`docs/spec.md` §8 Self-repair): the wait ends while the store is stopped.
        p.advance(DAY - TICK);
        lost
    };
    one_closing_whatever_the_stop(before, |p| {
        let lost = p.w.losses()[0].identity;
        let _ = p.w.repair_done(lost);
        p.pass(TICK);
    });
}

#[test]
fn row_14_a_crash_at_each_write_of_the_starts_closing_record_leaves_one() {
    let before = |p: &mut Pair| {
        let lost = p.lose(ONE);
        p.w.shutdown().unwrap();
        p.pass(DAY);
        lost
    };
    one_closing_whatever_the_stop(before, |p| {
        if let Ok(w) = base::try_open(&p.config) {
            p.w = w;
        }
    });
}

/// Stops the examination of segment `k` after 0, 1, ... file operations until one run ends whole. The store's own
/// threads share the count, so the sweep is made again until the disk has shown each of `pairs`, the numbers of
/// quarantine and lost-range records a stop leaves; the last of them is what every next start ends with.
fn one_record_a_region_whatever_the_stop(k: usize, pairs: &[(usize, usize)]) {
    let on_disk = |p: &Pair| (p.quarantines(k), p.lost_ranges(k).len());
    let whole = *pairs.last().unwrap();
    for power in [false, true] {
        let mut left = BTreeSet::new();
        for _ in 0..8 {
            for n in 0.. {
                let mut p = Pair::new(Base::Sealed, quiet());
                p.damage_segment(k);
                p.find_segment(k, By::Check);
                p.fs.crash_after(n);
                p.tasks.examine_turn();
                let ended = !p.fs.crashed();
                // As in the sweep of a closing record.
                let _ = p.w.shutdown();
                // The model writes both records at once, and no time passes before the store has.
                p.segment_in_twin(k);
                p.twin.model.crash();
                if power {
                    p.fs.power_loss();
                    p.config.env.reboot();
                } else {
                    p.fs.restart();
                }
                let found = on_disk(&p);
                assert!(pairs.contains(&found), "stopped after {n}: {found:?}");
                left.insert(found);
                p.start();
                p.examine_segment(k);
                assert_eq!(on_disk(&p), whole, "stopped after {n}, power loss {power}");
                if ended {
                    assert_eq!(found, whole);
                    break;
                }
            }
            if left.len() == pairs.len() {
                break;
            }
        }
        assert_eq!(left, pairs.iter().copied().collect(), "power loss {power}");
    }
}

#[test]
fn row_14_a_crash_at_each_write_of_a_segments_records_leaves_one_record_a_region() {
    one_record_a_region_whatever_the_stop(BARE, &[(0, 0), (1, 0), (1, 1)]);
}

#[test]
fn row_14_a_crash_at_each_write_of_a_covered_segments_quarantine_records_no_loss() {
    one_record_a_region_whatever_the_stop(COVERED, &[(0, 0), (1, 0)]);
}
