//! What a release cut short leaves of the segments it recorded released: a start and the next release never see one
//! there below one that is gone (Q-13843).

use super::executor::{TestReleaser, appender, drive, later, releaser, step};
use super::*;
use crate::durable::release_executor::{Did, Records};
use kvik_files::appender::Appender;

/// A closed store of four sealed segments, the lower three compacted and nothing released.
fn three_to_release(name: &str) -> Rig {
    let (r, w, _) = sealed_store(name, 4);
    compact_and_release(&r, &w, 3, false);
    w.shutdown().unwrap();
    r
}

fn on(clean: &kvik_log::fs::MemFs, r: &Rig) -> Rig {
    let fs = clean.snapshot();
    Rig {
        config: super::super::config_on(&fs, &r.clock, &r.dir, true),
        fs,
        clock: r.clock.clone(),
        dir: r.dir.clone(),
    }
}

/// The segments recorded released, lowest first, and whether each is there.
fn recorded(r: &Rig) -> Vec<bool> {
    let bytes = r.fs.read(&r.dir.join(MANIFEST)).unwrap();
    let id = kvik_log::store::read_descriptor(&r.fs, &r.dir).unwrap();
    let m = read_manifest(&bytes, &id.store_id).unwrap();
    let there: Vec<_> = sealed_names(r)
        .iter()
        .map(|n| (n.generation, n.file_id))
        .collect();
    let mut released: Vec<_> = released_segments(&bytes, &m).into_iter().collect();
    released.sort_unstable();
    assert!(released.iter().all(|s| s.0 == released[0].0));
    released.iter().map(|s| there.contains(s)).collect()
}

fn in_order(r: &Rig, what: &str) {
    let there = recorded(r);
    assert!(there.is_sorted(), "{what}: {there:?}");
}

/// Steps until an error, or until nothing is left to do.
fn release(rel: &mut TestReleaser, a: &mut impl Records, r: &Rig) {
    let at = later(r);
    for _ in 0..10_000 {
        match step(rel, a, r, &at, &BTreeSet::new()) {
            Err(_) | Ok(Did::Nothing | Did::Held(_) | Did::Faulted) => return,
            Ok(_) => {}
        }
    }
    panic!("no end");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum After {
    Restart,
    PowerLoss,
    /// Part of what was not synced reaches the device, by this seed.
    Partial(u64),
}

const AFTER: [After; 6] = [
    After::Restart,
    After::PowerLoss,
    After::Partial(1),
    After::Partial(2),
    After::Partial(3),
    After::Partial(4),
];

impl After {
    fn on(self, r: &Rig) {
        match self {
            After::Restart => r.fs.restart(),
            After::PowerLoss => r.fs.power_loss(),
            After::Partial(seed) => r.fs.power_loss_partial(seed),
        }
    }
}

/// Releases with a crash after `n` operations; whether it came.
fn cut_short(r: &Rig, mut a: Appender, n: usize, after: After) -> bool {
    r.fs.crash_after(n);
    release(&mut releaser(), &mut a, r);
    drop(a);
    let crashed = r.fs.crashed();
    after.on(r);
    crashed
}

/// A start of the store, which syncs the log directory before it reads it.
fn start(r: &Rig, after: After) {
    let mut config = r.config.clone();
    if after != After::Restart {
        config.env.reboot();
    }
    let w = Writer::open(&config).unwrap();
    assert!(w.losses().is_empty());
    w.shutdown().unwrap();
}

/// The next release takes every one of the three.
fn finish(r: &Rig, what: &str) {
    drive(&mut releaser(), &mut appender(r), r, &later(r));
    assert_eq!(recorded(r), [false; 3], "{what}");
}

#[test]
fn no_crash_of_a_release_leaves_a_released_segment_below_one_that_is_gone() {
    let r = three_to_release("order-crash");
    let clean = r.fs.snapshot();
    let mut states = BTreeSet::new();
    for after in AFTER {
        for n in 0.. {
            let run = on(&clean, &r);
            let crashed = cut_short(&run, appender(&run), n, after);
            let what = format!("{after:?} at {n}");
            in_order(&run, &what);
            states.insert(recorded(&run));
            start(&run, after);
            in_order(&run, &what);
            finish(&run, &what);
            if !crashed {
                break;
            }
            assert!(n < 500, "no end");
        }
    }
    // One record names all three (Q-12875): they are there, with none, one and two gone below, among them.
    for gone in 0..3 {
        let state: Vec<bool> = (0..3).map(|k| k >= gone).collect();
        assert!(states.contains(&state), "{states:?}");
    }
}

/// The first release ends where a removal may not be on the device; the next one ends in a crash too.
#[test]
fn no_second_crash_after_a_removal_not_synced_leaves_one_below_one_that_is_gone() {
    let r = three_to_release("order-twice");
    let log = r.dir.join(LOG_DIR).to_string_lossy().into_owned();
    for op in [FaultOp::Remove, FaultOp::SyncDir] {
        for k in 0..3 {
            let run = on(&r.fs, &r);
            run.fs.fail_nth(op, &log, k, io::ErrorKind::Other);
            let mut a = appender(&run);
            release(&mut releaser(), &mut a, &run);
            drop(a);
            run.fs.restart();
            let what = format!("{op:?} {k}");
            in_order(&run, &what);
            assert_eq!(recorded(&run).len(), 3, "{what}");
            let gone = k + usize::from(matches!(op, FaultOp::SyncDir));
            let there = recorded(&run).iter().filter(|t| **t).count();
            assert_eq!(there, 3 - gone, "{what}");
            start(&run, After::Restart);
            let clean = run.fs.snapshot();
            for after in AFTER {
                for n in 0.. {
                    let run = on(&clean, &r);
                    let crashed = cut_short(&run, appender(&run), n, after);
                    let what = format!("{what}, then {after:?} at {n}");
                    in_order(&run, &what);
                    if !crashed {
                        break;
                    }
                    assert!(n < 500, "no end");
                }
            }
            finish(&run, &what);
        }
    }
}
