//! The `tree_reads` example builds its store on a manual clock and must still see the first interval checkpoint
//! publish a tree root, which seals and the checkpoint wait for in process time.

#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "../examples/tree_reads.rs"]
mod example;

use std::sync::mpsc;
use std::time::Duration;

#[test]
fn tree_reads_build_publishes_a_root_on_a_manual_clock_within_two_minutes() {
    let dir = std::env::temp_dir().join(format!("kvik-tree-reads-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let a = example::Args {
        dir: dir.clone(),
        shape: example::Shape::Years,
        years: 1,
        days: 1,
        merge: false,
        windows: false,
        calendar: false,
        quiet_ms: 0,
        runs: 1,
    };
    let (tx, rx) = mpsc::channel();
    let d = dir.clone();
    std::thread::spawn(move || {
        let _ = tx.send(example::build(&d, &a, 1, 6 * 3600, 60));
    });
    let built = rx.recv_timeout(Duration::from_secs(120));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(built.is_ok(), "no tree root within two minutes");
}
