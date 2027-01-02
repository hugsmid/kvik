//! A crash of the whole store while its maintenance thread rebuilds a segment, at every file operation from just
//! before the rebuild on, then the next start with compaction on. The rebuild's own crash table is `repair::rebuild::crash_tests`.

use std::collections::BTreeSet;

use super::loss::{losses, three_batches};
use super::rebuild::{bytes, damage_batch, found, names, now, restated, restatements, sha};
use super::*;

/// How often one start's clock moves by [`RETRY`].
const MOVES: u32 = 55;

/// Where a crash can leave the segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum At {
    Before,
    /// Rebuilt under its name while the manifest lists the old file.
    Unrecorded,
    Recorded,
}

/// The operations a start makes before its rebuild writes anything, less a margin for the store's other threads,
/// which share the counter.
fn before_the_rebuild(base: &Rig, id: &[u8; 16]) -> usize {
    let r = twin(base);
    r.fs.clear_ops();
    let w = r.open(Job::ListOnly);
    r.until("rebuilt", || restated(&r, id) == 1);
    let at =
        r.fs.ops()
            .iter()
            .position(|o| o.path.to_string_lossy().ends_with(".copy.tmp"));
    w.shutdown().unwrap();
    at.unwrap().saturating_sub(12)
}

/// The same files under a clock of its own: clones of one share its time.
fn twin(base: &Rig) -> Rig {
    Rig {
        fs: base.fs.snapshot(),
        clock: ManualClock::new(base.clock.wall()),
        dir: base.dir.clone(),
    }
}

fn base() -> (Rig, [u8; 16], FileDescription, Vec<u8>) {
    let (r, w, d) = three_batches("rebuild-crash");
    let id = w.store_id;
    found(&w, &d);
    damage_batch(&r, &w, &d, 1);
    w.shutdown().unwrap();
    let old = bytes(&r, &d);
    (r, id, d, old)
}

/// One start crashed after `n` operations and what the disk keeps, then the next start until all is compacted.
fn crashed(base: &Rig, id: &[u8; 16], d: &FileDescription, old: &[u8], n: usize) -> Option<At> {
    let r = twin(base);
    r.fs.crash_after(n);
    if let Ok(w) = r.try_open(Job::ListOnly) {
        r.until("crashed or rebuilt", || {
            r.fs.crashed() || restated(&r, id) == 1
        });
        let _ = w.shutdown();
    }
    if !r.fs.crashed() {
        return None;
    }
    r.fs.restart();
    match n % 3 {
        0 => {}
        1 => r.fs.power_loss(),
        _ => r.fs.power_loss_partial(n as u64),
    }
    let mid = now(&r, id, d);
    let at = match restated(&r, id) {
        1 => At::Recorded,
        _ if bytes(&r, d) == old => At::Before,
        _ => At::Unrecorded,
    };
    if at == At::Unrecorded {
        assert_eq!(mid.hash, d.hash, "after {n}");
        let kept = r.dir.join(LOG_DIR).join(&names(&r, d)[0]);
        assert_eq!(r.fs.read(&kept).unwrap(), old, "after {n}");
    }
    let w = match n % 3 {
        0 => r.open(Job::ReleaseOff),
        _ => r.open_rebooted(Job::ReleaseOff),
    };
    // Under an hour in all, or a merge falls due beside the shutdown; ever slower, so that some are left for a back-off
    // met late.
    let (start, mut moved) = (Instant::now(), 0);
    r.until("rebuilt and compacted", || {
        if moved < MOVES && start.elapsed() >= Duration::from_millis(8) * (moved * moved) {
            r.clock.advance(RETRY);
            moved += 1;
        }
        restated(&r, id) == 1 && r.caught_up(id)
    });
    w.shutdown().unwrap();
    r.check(id);
    assert_eq!(restated(&r, id), 1, "after {n}");
    assert_eq!(now(&r, id, d).hash, sha(&bytes(&r, d)), "after {n}");
    assert_eq!(losses(&r, id, d).len(), 1, "after {n}");
    let c = r.catalogue(id);
    assert!(!c.damaged_on_hot(d.file_ref()), "after {n}");
    // Whatever took the segment took it as rebuilt: its record comes first.
    let taken = c
        .files()
        .find(|e| e.description.inputs.contains(&d.file_ref()));
    assert!(
        taken.unwrap().published > Some(restatements(&r, id)[0]),
        "after {n}"
    );
    Some(at)
}

#[test]
fn a_crash_at_any_operation_while_a_store_rebuilds_ends_rebuilt_and_compacted() {
    let (base, id, d, old) = base();
    let from = before_the_rebuild(&base, &id);
    let mut reached = BTreeSet::new();
    // The store's own threads share the counter, so one sweep may step over a point.
    for _ in 0..10 {
        for n in from.. {
            match crashed(&base, &id, &d, &old, n) {
                Some(at) => reached.insert(at),
                None => break,
            };
        }
        if reached == BTreeSet::from([At::Before, At::Unrecorded, At::Recorded]) {
            return;
        }
    }
    panic!("not every state was reached: {reached:?}");
}
