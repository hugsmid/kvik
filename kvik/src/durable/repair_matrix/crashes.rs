//! Row 14: a stop at each file operation of the engine's closing record, by each of its three writers. After the next
//! start and a step of the turn, the loss is closed by one record.

use kvik_log::fs::FaultOp;

use super::base::ONE;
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
