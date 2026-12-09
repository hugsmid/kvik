//! Reader cuts design RC-13 and Q-4590: the writer's own reader follows merges and repairs with no restart.

use super::*;
use crate::QueryError;
use crate::durable::read::source::{Pass, Read, Source};

/// Rows of every series from `w`'s own reader, read at its latest view.
fn rows(w: &Writer) -> Result<usize, QueryError> {
    let series: Vec<u32> = (0..64).collect();
    let reader = w.reader().unwrap();
    reader.refresh()?;
    let v = reader.snapshot()?;
    let pass = Pass {
        series: &series,
        from: i64::MIN,
        to: i64::MAX,
        above: None,
        upto: v.cut().durable,
        revisions: false,
    };
    let mut src = reader.chunk_source(&v, false);
    match src.read(&pass, u64::MAX / 4, 0)? {
        Read::Rows(rows) => Ok(rows.len()),
        Read::TooMany => panic!("within the budget"),
    }
}

#[test]
fn retired_inputs_are_unlinked_after_the_grace_hour_without_a_restart() {
    let r = three_runs("announce-unlink");
    let w = open_on_clock(&r).unwrap();
    let id = w.store_id;
    let job = w.job.clone().unwrap();
    let before = rows(&w).unwrap();
    r.until("merged", || {
        tick(&r);
        rows(&w).unwrap();
        lock(&job).merges >= 1
    });
    assert!(retired_on_disk(&r, &id) > 0);
    r.until("removed", || {
        tick(&r);
        assert_eq!(rows(&w).unwrap(), before);
        retired_on_disk(&r, &id) == 0
    });
    let announced = w.published.epoch();
    let leases =
        kvik_log::lease::read_leases(&r.fs, &r.dir.join(kvik_log::store::LEASES_DIR), &id).unwrap();
    assert!(
        leases
            .iter()
            .all(|(_, s)| s.is_some_and(|s| s.epoch >= announced)),
        "the lease names the merge's epoch once the superseded view is dropped (N1): {leases:?} {announced}"
    );
    w.shutdown().unwrap();
}

#[test]
fn a_reader_opened_before_a_repair_reads_the_replacement_at_its_next_round() {
    let r = three_runs("announce-repair");
    let w = open_on_clock(&r).unwrap();
    let id = w.store_id;
    let job = w.job.clone().unwrap();
    rows(&w).unwrap();
    r.until("merged", || {
        tick(&r);
        lock(&job).merges >= 1
    });
    let before = rows(&w).unwrap();
    assert!(before > 0);
    let holder = merged_holder(&r, &id);
    let p = super::super::super::super::final_path(&r.dir, holder.0, holder.1);
    let bytes = r.fs.read(&p).unwrap();
    r.fs.poke(&p, 16, &vec![0xa5; bytes.len() - 32]);
    let damaged = rows(&w);
    assert!(
        matches!(damaged, Err(QueryError::Corrupt { .. })),
        "{damaged:?}"
    );
    r.until("repaired", || {
        tick(&r);
        lock(&job).repaired >= 1
    });
    assert_eq!(
        rows(&w).unwrap(),
        before,
        "the same reader, with no restart"
    );
    w.shutdown().unwrap();
}

/// N2: readers of the writer's process race the merge's publish and the unlink of its inputs.
#[test]
fn readers_racing_publish_merge_and_unlink_never_meet_a_missing_file() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let r = three_runs("announce-race");
    let w = open_on_clock(&r).unwrap();
    let id = w.store_id;
    let job = w.job.clone().unwrap();
    let before = rows(&w).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let (w, stop) = (w.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut n = 0u64;
                while !stop.load(Ordering::SeqCst) {
                    assert_eq!(rows(&w).unwrap(), before);
                    n += 1;
                }
                n
            })
        })
        .collect();
    r.until("merged and removed", || {
        tick(&r);
        lock(&job).merges >= 1 && retired_on_disk(&r, &id) == 0
    });
    stop.store(true, Ordering::SeqCst);
    for t in readers {
        assert!(t.join().unwrap() > 0);
    }
    assert_eq!(rows(&w).unwrap(), before);
    w.shutdown().unwrap();
}
