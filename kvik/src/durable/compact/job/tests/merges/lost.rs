//! The `data/` half of the call's sync-then-list over a merge's retired inputs (corruption-ack design 4, A-12).

use super::*;
use crate::durable::compact::final_path;
use crate::lost::{CompactedFile, LostRefusal, RecordLost, RecordLostError};

/// The twin of `a_segment_unlinked_but_not_synced_is_not_taken_for_released`: the call syncs `data/` before it
/// lists, so inputs it took as gone do not come back after a power loss.
#[test]
fn a_retired_input_unlinked_but_not_synced_is_not_back_after_the_call_and_a_power_loss() {
    let (r, w, job) = side_job("lost-data-unsynced");
    drop(job);
    let id = w.store_id;
    let holder = merged_holder(&r, &id);
    let c = r.catalogue(&id);
    let inputs: Vec<_> = c
        .files()
        .filter(|e| e.description.kind == kind::COMPACTED && e.retired.is_some())
        .map(|e| {
            let d = &e.description;
            final_path(&r.dir, d.generation, d.file_id)
        })
        .filter(|p| r.fs.read(p).is_some())
        .collect();
    assert!(!inputs.is_empty());
    for p in &inputs {
        r.fs.remove_file(p).unwrap();
    }
    r.fs.poke(&final_path(&r.dir, holder.0, holder.1), 64, b"XXXXXXXX");
    let report = w.record_file_lost(RecordLost {
        file: CompactedFile {
            generation: holder.0,
            file_id: holder.1,
        },
        accept_unreadable: false,
        abandon_sources: false,
    });
    // The kept log still holds the file's positions; the directory sync runs before that refusal.
    assert!(
        matches!(
            report,
            Err(RecordLostError::Refused(LostRefusal::LogHolds { .. }))
        ),
        "{report:?}"
    );
    r.fs.power_loss();
    let back: Vec<_> = inputs.iter().filter(|p| r.fs.read(p).is_some()).collect();
    assert!(back.is_empty(), "inputs a crash brings back: {back:?}");
}
