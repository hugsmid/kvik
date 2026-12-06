//! Settle ends when a target segment cannot be listed, and a set-aside duplicate is no target (Q-4172).

use std::sync::mpsc;

use kvik_log::fs::{Fs, OpenMode};

use super::*;

#[test]
fn settle_fails_naming_a_target_segment_that_can_never_be_listed() {
    let r = listed_store("settle-unlistable");
    let w = r.open(Job::ListOnly);
    let (mut job, _slot) = by_hand(&r, &w, system());
    job.settle_begin();
    let mut target = job.sealed_now().unwrap();
    target.push((1, 999));
    let mut out = None;
    for _ in 0..10_000 {
        match job.settle_step(&target) {
            SettleStep::More | SettleStep::Idle => {}
            s => {
                out = Some(s);
                break;
            }
        }
    }
    assert_eq!(
        out,
        Some(SettleStep::Failed(
            "sealed segment 1/999 cannot be listed in this process".into()
        ))
    );
    w.shutdown().unwrap();
}

#[test]
fn a_set_aside_duplicate_segment_neither_blocks_listing_nor_holds_a_settle() {
    let r = listed_store("settle-duplicate");
    let segs = r.segments();
    let (first, bytes) = segs.iter().next().unwrap();
    let n = SegmentName::parse(first).unwrap();
    let copy = SegmentName {
        file_id: 1_000,
        ..n
    };
    let f =
        r.fs.open(
            &r.dir.join(LOG_DIR).join(copy.to_string()),
            OpenMode::CreateNew,
        )
        .unwrap();
    f.write_at(bytes, 0).unwrap();
    f.sync_data().unwrap();
    let w = r.open(Job::Slow);
    let id = define(&w);
    emit(&w, id, 100);
    r.seal(&w, id, 101);
    let (tx, rx) = mpsc::channel();
    let w2 = w.clone();
    std::thread::spawn(move || tx.send(w2.settle_job()).unwrap());
    let out = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("settle returns");
    assert!(out.is_ok(), "{out:?}");
    assert!(r.caught_up(&w.store_id));
    let store = w.store_id;
    w.shutdown().unwrap();
    r.check(&store);
}
