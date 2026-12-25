//! A copy that matches its published hash and has no valid index, so that its series are not known (Q-13257).

use super::super::start::{sync_data, write};
use super::*;
use kvik_files::layout::CompactedLayout;

/// A released store whose compacted file is published again under another id with the same bytes, which its header
/// refuses; it has a verified copy, is damaged on disk and is quarantined.
fn unindexed_store(name: &str) -> (Rig, FileDescription, Vec<u8>) {
    let r = released_store(name);
    let w = Writer::open(&r.config).unwrap();
    let old = live_compacted(&w).remove(0);
    w.shutdown().unwrap();
    drop(w);
    let plain = r.fs.read(&n_path(&r, &old)).unwrap();
    r.fs.remove_file(&n_path(&r, &old)).unwrap();
    let f = FileDescription {
        file_id: old.file_id + (1 << 20),
        inputs: vec![old.file_ref()],
        ..old.clone()
    };
    write(&r, &n_path(&r, &f), &plain);
    sync_data(&r);
    let mut a = appender(&r);
    let of_old = a.catalogue().layout(old.file_ref()).unwrap().clone();
    let layout = CompactedLayout {
        file_id: f.file_id,
        run_id: of_old.run_id + 1,
        run_count: 1,
        ..of_old
    };
    let again = Publish {
        published: vec![f.clone()],
        retired: vec![old],
        layouts: vec![layout],
        ..Publish::default()
    };
    a.append(Body::Publish(again), 11).unwrap();
    drop(a);
    copy_verified(&r, &f, &plain, true);
    (r, f, plain)
}

#[test]
fn a_lost_file_whose_copy_has_no_valid_index_stays_lost_with_nothing_changed_on_disk() {
    let (r, f, plain) = unindexed_store("back-unindexed-lost");
    let source = Fake::new(plain);
    source.set(Answer::Unreachable);
    let w = open_with(&r, &source);
    give_up(&r, &w, &f);
    let e = quarantine_epoch(&w, &f).unwrap();
    let n = r.fs.read(&n_path(&r, &f));
    source.set(Answer::Copy);
    let CopyStep::Refused { file, reason } = swap(&w) else {
        panic!("not refused")
    };
    assert_eq!(
        (file, &*reason),
        (f.file_ref(), "the copy's index is not valid")
    );
    assert!(records(&r).is_lost_file(f.file_ref()));
    assert_eq!(quarantine_epoch(&w, &f), Some(e));
    assert_eq!(r.fs.read(&n_path(&r, &f)), n);
    assert_eq!(r.fs.read(&kept(&r, &f, e)), None);
    w.shutdown().unwrap();
}

/// Its series are asked for only to list a file again.
#[test]
fn a_file_not_lost_is_replaced_by_a_copy_that_has_no_valid_index() {
    let (r, f, plain) = unindexed_store("back-unindexed-kept");
    let source = Fake::new(plain.clone());
    let w = open_with(&r, &source);
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    assert_eq!(r.fs.read(&n_path(&r, &f)), Some(plain));
    w.shutdown().unwrap();
}
