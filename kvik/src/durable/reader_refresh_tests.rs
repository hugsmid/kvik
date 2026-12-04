//! The reader of the writer's process at each poll (invariant W-3, Q-3280): `live` and `refresh` read no file while
//! the writer's durable position has not moved, and only the mark and the new bytes when it has.

use std::collections::BTreeMap;

use super::wakes_tests::Rig;
use super::windows;

/// The file operations of this thread since the last call.
fn mine(rig: &Rig) -> BTreeMap<&'static str, u64> {
    let me = std::thread::current()
        .name()
        .unwrap_or("caller")
        .to_string();
    let mut ops = rig.fs.ops.lock().unwrap();
    let out = ops
        .iter()
        .filter(|((t, _), _)| *t == me)
        .map(|((_, op), n)| (*op, *n))
        .collect();
    ops.retain(|(t, _), _| *t != me);
    out
}

#[test]
fn w3_live_and_refresh_in_the_writers_process_perform_no_file_operation_while_nothing_moved() {
    let mut rig = Rig::open("w3-still", false);
    let reader = rig.w.reader().unwrap();
    for _ in 0..3 {
        rig.call(false);
        windows::live(&reader, rig.id).unwrap();
        reader.refresh().unwrap();
    }
    rig.settle();
    mine(&rig);
    for _ in 0..100 {
        windows::live(&reader, rig.id).unwrap();
        reader.refresh().unwrap();
    }
    assert_eq!(mine(&rig), BTreeMap::new());
}

#[test]
fn w3_live_in_the_writers_process_reads_only_the_mark_and_the_new_bytes_when_it_moved() {
    let mut rig = Rig::open("w3-moved", false);
    let reader = rig.w.reader().unwrap();
    for _ in 0..3 {
        rig.call(false);
        windows::live(&reader, rig.id).unwrap();
    }
    for i in 0..10 {
        rig.call(false);
        mine(&rig);
        let before = reader.parts_taken();
        windows::live(&reader, rig.id).unwrap();
        assert_eq!(reader.parts_taken(), before + 1, "call {i}");
        assert_eq!(mine(&rig), BTreeMap::from([("read_at", 2)]), "call {i}");
    }
}
