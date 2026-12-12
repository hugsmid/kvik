//! A compacted file a read refused as a version refusal holds what a damaged one holds, but is never quarantined or
//! repaired (Q-7060).

use super::*;
use crate::durable::compact::job::repair;

fn file_ref(file: (u32, u64)) -> FileRef {
    FileRef {
        kind: kind::COMPACTED,
        file_id: file.1,
    }
}

#[test]
fn an_unsupported_compacted_file_is_never_quarantined_or_recompacted() {
    let (r, w, mut job) = side_job("side-unsupported");
    let id = w.store_id;
    let holder = merged_holder(&r, &id);
    job.latch.mark_unsupported(holder);
    drive(&r, &mut job, 90);
    let rep = job.report();
    let rep = lock(&rep);
    assert_eq!(rep.repaired, 0);
    assert_eq!(rep.repairs_failed, 0);
    assert_eq!(rep.removed, 0, "its inputs stay");
    drop(rep);
    assert!(quarantines(&r, &id).is_empty());
    assert!(job.latch.damage(holder).is_none());
    assert!(r.catalogue(&id).file(file_ref(holder)).unwrap().is_live());
    assert!(retired_on_disk(&r, &id) > 0);
    w.shutdown().unwrap();
}

#[test]
fn an_unsupported_holder_holds_the_release() {
    let latch = crate::durable::loss::Latch::default();
    let file = (0, 9);
    latch.mark_unsupported(file);
    assert!(repair::holding(&latch).contains(&file_ref(file)));
    assert!(
        !repair::damaged(&latch).contains(&file_ref(file)),
        "not damage: no quarantine record"
    );
}
