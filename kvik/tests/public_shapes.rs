//! Public shapes a caller outside the crate relies on (`docs/api.md` Stable shapes; Q-13686).

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use kvik::env::{FaultOp, Fs, MemFs, MemOp, OpenMode, SyncHook};
use kvik::{CompactedFile, RecordLost};

#[test]
fn a_record_lost_call_is_built_with_neither_flag_and_each_setter_sets_its_own() {
    let file = CompactedFile {
        generation: 1,
        file_id: 2,
    };
    let flags = |c: RecordLost| (c.file, c.accept_unreadable, c.abandon_sources);
    let call = RecordLost::new(file);
    assert_eq!(flags(call), (file, false, false));
    assert_eq!(flags(call.accept_unreadable(true)), (file, true, false));
    assert_eq!(flags(call.abandon_sources(true)), (file, false, true));
}

#[test]
fn the_fault_types_of_the_in_memory_file_system_are_reached_through_env() {
    let fs = MemFs::new();
    fs.create_dir_all(Path::new("d")).unwrap();
    let synced = Arc::new(AtomicUsize::new(0));
    let hook: SyncHook = {
        let synced = synced.clone();
        Arc::new(move |_: &Path| {
            synced.fetch_add(1, Ordering::Relaxed);
        })
    };
    fs.set_sync_hook(Some(hook));
    fs.fail_nth(FaultOp::Write, "f", 0, io::ErrorKind::StorageFull);
    let f = fs.open(Path::new("d/f"), OpenMode::CreateNew).unwrap();
    let full = f.write_at(b"x", 0).unwrap_err();
    assert_eq!(full.kind(), io::ErrorKind::StorageFull);
    f.write_at(b"x", 0).unwrap();
    f.sync_all().unwrap();
    assert_eq!(synced.load(Ordering::Relaxed), 1);
    let writes: Vec<MemOp> = fs
        .ops()
        .into_iter()
        .filter(|o| o.op == FaultOp::Write)
        .collect();
    assert_eq!(
        writes.iter().map(|o| o.ok).collect::<Vec<_>>(),
        [false, true]
    );
}
