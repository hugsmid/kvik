//! The start's clean-up of `data/` runs on every open, the chunk job and compaction on or off (Q-4453, spec §7).

use kvik_log::fs::{Fs, OpenMode};

use super::*;

fn put(r: &Rig, name: &str) {
    let data = r.dir.join(DATA_DIR);
    r.fs.create_dir_all(&data).unwrap();
    let f = r.fs.open(&data.join(name), OpenMode::CreateNew).unwrap();
    f.write_at(b"x", 0).unwrap();
}

fn leftovers_removed_at_open(job: Job, name: &str) {
    let r = rig(name);
    r.open(job).shutdown().unwrap();
    put(&r, "00000000-0000000000000099.kvc.tmp");
    put(&r, "00000000-0000000000000098.kvc");
    r.open(job).shutdown().unwrap();
    assert_eq!(r.data(), Vec::<String>::new());
}

#[test]
fn open_with_compaction_off_removes_orphan_temporaries_and_unlisted_outputs() {
    leftovers_removed_at_open(Job::Off, "clean-off");
}

#[test]
fn open_with_compaction_on_removes_orphan_temporaries_and_unlisted_outputs() {
    leftovers_removed_at_open(Job::On, "clean-on");
}

#[test]
fn a_shutdown_during_a_run_leaves_no_temporary_after_the_next_open() {
    let r = listed_store("clean-shutdown");
    let w = r.open(Job::Slow);
    r.until("a run writing its output", || {
        r.data().iter().any(|n| n.ends_with(".kvc.tmp"))
    });
    w.shutdown().unwrap();
    assert!(
        r.data().iter().any(|n| n.ends_with(".tmp")),
        "the shutdown left no temporary to remove"
    );
    r.open(Job::Off).shutdown().unwrap();
    assert!(
        r.data().iter().all(|n| !n.ends_with(".tmp")),
        "{:?}",
        r.data()
    );
}
