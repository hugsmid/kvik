//! A settle's exits, its health call, its one-pass memory and its closing check (review w0-read-settle S1, S2, S4, N4).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use super::*;
use crate::durable::pause::{Gate, Point};

const WAIT: Duration = Duration::from_secs(20);

#[test]
fn a_panic_inside_settle_restores_the_paced_steps_and_a_later_settle_returns() {
    let rig = backlog("panic", 1, 1, 600).open();
    let j = rig.job();
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        j.settle(&|| panic!("injected"))
    }));
    assert!(out.is_err());
    assert_ne!(
        j.step(rig.synced(), later(2 * INTERVAL), false),
        Some(super::super::job::PACED_WAIT),
        "paced steps work again"
    );
    let (w, (tx, rx)) = (rig.w.clone(), mpsc::channel());
    std::thread::spawn(move || tx.send(w.settle_tree()));
    rx.recv_timeout(WAIT)
        .expect("a later settle returns")
        .unwrap();
    rig.assert_folded();
}

#[test]
fn a_settle_joined_while_it_panics_returns_a_failure_to_the_joiner() {
    let rig = backlog("panic-join", 1, 1, 600).open();
    let gate = Gate::new(&rig.dir, Point::TreeReaders);
    let j = rig.job();
    let first = std::thread::spawn(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let calls = AtomicUsize::new(0);
            j.settle(&|| calls.fetch_add(1, Ordering::SeqCst) > 0 && panic!("injected"))
        }))
    });
    gate.reached();
    let (w, (tx, rx)) = (rig.w.clone(), mpsc::channel());
    std::thread::spawn(move || tx.send(w.settle_tree()));
    std::thread::sleep(Duration::from_millis(50));
    gate.release();
    assert!(first.join().unwrap().is_err());
    let joined = rx.recv_timeout(WAIT).expect("the joiner returns");
    assert!(
        matches!(joined, Err(crate::SettleError::Failed { .. })),
        "{joined:?}"
    );
}

#[test]
fn health_does_not_wait_for_a_settle_batch() {
    let rig = backlog("health", 2, 2, 300).open();
    let gate = Gate::new(&rig.dir, Point::SettleBatch);
    let w = rig.w.clone();
    let settling = std::thread::spawn(move || w.settle_tree());
    gate.reached();
    let (j, (tx, rx)) = (rig.job(), mpsc::channel());
    std::thread::spawn(move || tx.send(j.behind()));
    let seen = rx.recv_timeout(Duration::from_secs(2));
    gate.release();
    assert!(seen.is_ok(), "behind() waited for the batch");
    settling.join().unwrap().unwrap();
}

#[test]
fn health_reports_the_failure_of_a_settle_without_the_state_lock() {
    let rig = backlog("health-fail", 2, 2, 300).open();
    for op in [kvik_log::fs::FaultOp::Create, kvik_log::fs::FaultOp::Write] {
        for _ in 0..64 {
            rig.fs.fail_nth(op, "/tree/", 0, std::io::ErrorKind::Other);
        }
    }
    assert!(rig.w.settle_tree().is_err());
    assert!(rig.job().behind().is_some());
}

/// A day of a reading a minute for `n` series, closed as a crash leaves it.
fn day_of(name: &str, n: usize) -> Base {
    let mut rig = Rig::new(name, n);
    let slice: Vec<_> = (0..n)
        .flat_map(|i| (1..1_440u64).map(move |m| (i, m * 60, Some((m % 97) as f64))))
        .collect();
    rig.emit(Intent::Normal, &slice);
    rig.into_base()
}

#[test]
fn a_one_pass_checkpoint_of_many_series_stays_within_the_work_memory_it_is_given() {
    let base = day_of("work-memory", 60);
    let budget = 1 << 20;
    let high = |per: bool, memory: usize| {
        let r = base.open();
        r.job().set_per_series(per);
        r.job().set_work_memory(memory);
        r.w.settle_tree().unwrap();
        (r.job().work_high(), r.tree_files())
    };
    let (whole, _) = high(false, 64 << 20);
    assert!(
        whole > 10 * high(true, budget).0,
        "{whole} B: the walk counts every folded day it holds"
    );
    let (one, one_files) = high(false, budget);
    let (per, per_files) = high(true, budget);
    assert!(per > 0 && one > 0);
    assert!(
        one <= budget,
        "{one} B held against {budget} B (per series {per} B)"
    );
    assert_eq!(one_files, per_files, "grouped walk writes the same bytes");
}

#[test]
fn a_group_of_one_series_writes_the_bytes_of_the_series_by_series_walk() {
    let base = day_of("group-one", 5);
    let files = |per: bool| {
        let r = base.open();
        r.job().set_per_series(per);
        r.job().set_work_memory(1);
        r.w.settle_tree().unwrap();
        r.tree_files()
    };
    assert_eq!(files(false), files(true));
}

#[test]
fn a_settle_whose_store_closes_between_its_check_and_its_batch_runs_no_batch() {
    let rig = backlog("closing", 2, 2, 300).open();
    let calls = AtomicUsize::new(0);
    let closed = || calls.fetch_add(1, Ordering::SeqCst) >= 2;
    rig.job().unit_cost(Some(STEP_WORK));
    assert_eq!(rig.job().settle(&closed), Err(Unsettled::Closed));
    assert!(
        calls.load(Ordering::SeqCst) >= 3,
        "the check was taken under the lock"
    );
    assert!(
        rig.job().units_spent().is_zero(),
        "a batch ran after the store closed"
    );
}

#[test]
fn a_group_of_the_one_pass_walk_may_hold_half_the_work_memory() {
    let rig = backlog("half", 1, 1, 600).open();
    rig.job().set_work_memory(1_000);
    assert_eq!(rig.job().group_memory(), 500);
}
