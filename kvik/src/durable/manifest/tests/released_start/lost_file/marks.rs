//! The read-back's evidence: W0's refusals, W1 and O-1, W7 and A-10 (corruption-ack design 2 and 4; step 2b).

use super::*;
use crate::health::{Alert, CorruptionId};
use kvik_files::damage::Damaged;

fn epoch(w: &Writer, f: &FileDescription) -> Option<u64> {
    let s = slot(w);
    let d = s.wait().unwrap();
    d.appender()
        .catalogue()
        .quarantined()
        .get(&f.file_ref())
        .copied()
}

fn held_after_restart(w: &Writer, f: &FileDescription) -> bool {
    let s = slot(w);
    let d = s.wait().unwrap();
    Damaged::of([], d.appender().catalogue()).contains(&f.file_ref())
}

fn refusal(r: Result<crate::RecordedLoss, RecordLostError>) -> LostRefusal {
    match r {
        Err(RecordLostError::Refused(x)) => x,
        other => panic!("not a refusal: {other:?}"),
    }
}

fn quarantine_by_hand(w: &Writer, f: &FileDescription) -> u64 {
    {
        let s = slot(w);
        let mut d = s.wait().unwrap();
        let q = Quarantine {
            file: f.clone(),
            reason: Reason::DamagedOnHot,
            copy_tried: CopyTried::None,
        };
        d.append(q.to_body(), 13).unwrap();
    }
    w.latch
        .mark_damaged((f.generation, f.file_id), "by hand".into());
    epoch(w, f).unwrap()
}

fn accepting(f: &FileDescription) -> RecordLost {
    RecordLost {
        accept_unreadable: true,
        abandon_sources: false,
        ..call(f)
    }
}

fn manifest_len(r: &Rig) -> usize {
    r.fs.read(&r.dir.join(kvik_log::store::MANIFEST))
        .map_or(0, |b| b.len())
}

fn file_name(f: &FileDescription) -> String {
    final_path(std::path::Path::new(""), f.generation, f.file_id)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn marked(w: &Writer, f: &FileDescription) -> bool {
    w.latch.damage((f.generation, f.file_id)).is_some()
}

type Row<'a> = (
    &'a str,
    Box<dyn Fn() -> RecordLost + 'a>,
    fn(&LostRefusal) -> bool,
);

#[test]
fn each_refusal_alone_refuses_and_appends_nothing() {
    let (r, _) = released_not_unlinked("lost-each-refusal");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    let name = file_name(&f);
    let missing = RecordLost {
        file: CompactedFile {
            generation: f.generation,
            file_id: f.file_id + 999,
        },
        accept_unreadable: false,
        abandon_sources: false,
    };
    let rows: Vec<Row> = vec![
        ("not compacted", Box::new(|| missing), |x| {
            *x == LostRefusal::NotCompacted
        }),
        ("reads clean", Box::new(|| call(&f)), |x| {
            *x == LostRefusal::ReadsClean { cleared: false }
        }),
        (
            "unreadable",
            Box::new(|| {
                r.fs.fail_nth(FaultOp::Read, &name, 0, std::io::ErrorKind::Other);
                call(&f)
            }),
            |x| matches!(x, LostRefusal::Unreadable { .. }),
        ),
        (
            "listing failed",
            Box::new(|| {
                r.fs.fail_nth(FaultOp::Read, &name, 0, std::io::ErrorKind::Other);
                r.fs.fail_nth(FaultOp::ReadDir, "data", 0, std::io::ErrorKind::Other);
                accepting(&f)
            }),
            |x| matches!(x, LostRefusal::ListingFailed { .. }),
        ),
        (
            "log holds",
            Box::new(|| {
                r.fs.fail_nth(FaultOp::Read, &name, 0, std::io::ErrorKind::Other);
                accepting(&f)
            }),
            |x| matches!(x, LostRefusal::LogHolds { .. }),
        ),
    ];
    for (row, arrange, expect) in rows {
        let before = manifest_len(&r);
        let c = arrange();
        let x = refusal(w.record_file_lost(c));
        assert!(expect(&x), "{row}: {x:?}");
        assert_eq!(manifest_len(&r), before, "{row}: appended");
        assert!(!marked(&w, &f), "{row}: marked");
    }
    w.shutdown().unwrap();
}

#[test]
fn an_io_error_is_not_damage_without_accept_unreadable() {
    let r = released_store("lost-io");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    r.fs.fail_nth(FaultOp::Read, &file_name(&f), 0, std::io::ErrorKind::Other);
    let x = refusal(w.record_file_lost(call(&f)));
    assert!(matches!(x, LostRefusal::Unreadable { .. }), "{x:?}");
    assert_eq!(epoch(&w, &f), None);
    assert!(!marked(&w, &f));
    assert_eq!(lost_and_retired(&w, &f), (false, false));
    r.fs.fail_nth(FaultOp::Read, &file_name(&f), 0, std::io::ErrorKind::Other);
    w.record_file_lost(accepting(&f))
        .expect("the operator takes it as damage");
    assert_eq!(lost_and_retired(&w, &f), (true, true));
    let alerts = w.attention();
    assert!(
        alerts.iter().any(|a| matches!(a, Alert::Corruption(c) if c.loss.is_some()
            && matches!(c.id, CorruptionId::File { file_id, epoch: Some(_), .. } if file_id == f.file_id))),
        "no finding written for an accepted io error: {alerts:?}"
    );
    w.shutdown().unwrap();
}

#[test]
fn an_accepted_io_error_refused_later_leaves_no_mark_and_no_quarantine_record() {
    let (r, _) = released_not_unlinked("lost-io-held-back");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    r.fs.fail_nth(FaultOp::Read, &file_name(&f), 0, std::io::ErrorKind::Other);
    let x = refusal(w.record_file_lost(accepting(&f)));
    assert!(matches!(x, LostRefusal::LogHolds { .. }), "{x:?}");
    assert_eq!(epoch(&w, &f), None);
    assert!(!marked(&w, &f));
    w.shutdown().unwrap();
}

#[test]
fn a_hash_mismatch_refused_later_leaves_its_quarantine_record() {
    let (r, _) = released_not_unlinked("lost-mismatch-held");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    let x = refusal(w.record_file_lost(call(&f)));
    assert!(matches!(x, LostRefusal::LogHolds { .. }), "{x:?}");
    assert!(epoch(&w, &f).is_some());
    assert!(marked(&w, &f));
    w.shutdown().unwrap();
}

#[test]
fn the_listing_is_taken_in_the_step_not_from_a_cached_set() {
    let (r, gone) = released_not_unlinked("lost-fresh-listing");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    let x = refusal(w.record_file_lost(call(&f)));
    assert!(matches!(x, LostRefusal::LogHolds { .. }), "{x:?}");
    unlink(&r, &gone);
    w.record_file_lost(call(&f))
        .expect("the second call lists again");
    assert_eq!(lost_and_retired(&w, &f), (true, true));
    w.shutdown().unwrap();
}

#[test]
fn a_call_on_an_unquarantined_file_writes_one_quarantine_record_and_a_second_call_none() {
    let (r, _) = released_not_unlinked("lost-w1-once");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    assert_eq!(epoch(&w, &f), None);
    refusal(w.record_file_lost(call(&f)));
    let first = epoch(&w, &f).expect("W1");
    let before = manifest_len(&r);
    refusal(w.record_file_lost(call(&f)));
    assert_eq!(epoch(&w, &f), Some(first));
    assert_eq!(manifest_len(&r), before, "a second quarantine record");
    w.shutdown().unwrap();
}

#[test]
fn a_file_lost_after_its_corruption_was_seen_degrades_and_alerts_again() {
    let r = released_store("lost-o1");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    let seen = quarantine_by_hand(&w, &f);
    w.acknowledge_corruptions(&[CorruptionId::File {
        kind: kind::COMPACTED,
        file_id: f.file_id,
        epoch: Some(seen),
    }])
    .unwrap();
    damage(&r, &f);
    let report = w.record_file_lost(call(&f)).unwrap().report;
    assert!(!report.acknowledged, "{report:?}");
    let fresh = epoch(&w, &f).unwrap();
    assert_ne!(fresh, seen, "the loss reuses the finding already seen");
    let alerts = w.attention();
    assert!(
        alerts
            .iter()
            .any(|a| matches!(a, Alert::Corruption(c) if c.loss.is_some()
            && c.id
                == CorruptionId::File {
                    kind: kind::COMPACTED,
                    file_id: f.file_id,
                    epoch: Some(fresh),
                })),
        "{alerts:?}"
    );
    assert!(matches!(w.health(), Health::Degraded { .. }));
    w.shutdown().unwrap();
}

#[test]
fn a_quarantined_file_that_reads_back_clean_serves_again() {
    let r = released_store("lost-w7");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    quarantine_by_hand(&w, &f);
    let x = refusal(w.record_file_lost(call(&f)));
    assert_eq!(x, LostRefusal::ReadsClean { cleared: true });
    assert_eq!(epoch(&w, &f), None);
    assert!(!marked(&w, &f));
    assert!(!held_after_restart(&w, &f));
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    assert!(!held_after_restart(&w, &f), "W7 did not outlive the start");
    w.shutdown().unwrap();
}

#[test]
fn a_marked_unquarantined_file_that_reads_back_clean_loses_its_mark_and_writes_nothing() {
    let r = released_store("lost-w7-mark");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    w.latch
        .mark_damaged((f.generation, f.file_id), "transient".into());
    let before = manifest_len(&r);
    let x = refusal(w.record_file_lost(call(&f)));
    assert_eq!(x, LostRefusal::ReadsClean { cleared: false });
    assert!(!marked(&w, &f));
    assert_eq!(manifest_len(&r), before);
    w.shutdown().unwrap();
}

#[test]
fn a_clean_read_back_releases_nothing_while_the_record_is_torn() {
    let mut r = released_store("lost-w7-torn");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    quarantine_by_hand(&w, &f);
    r.fs.fail_nth(
        FaultOp::Sync,
        kvik_log::store::MANIFEST,
        0,
        std::io::ErrorKind::Other,
    );
    let out = w.record_file_lost(call(&f));
    assert!(
        !matches!(
            out,
            Err(RecordLostError::Refused(LostRefusal::ReadsClean {
                cleared: true
            }))
        ),
        "W7 claimed though not synced: {out:?}"
    );
    r.power_loss();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    assert!(epoch(&w, &f).is_some(), "the torn W7 lifted the quarantine");
    assert!(held_after_restart(&w, &f));
    w.shutdown().unwrap();
}

#[test]
fn a_file_marked_again_after_a_clean_read_back_is_quarantined_again() {
    let (r, _) = released_not_unlinked("lost-w7-again");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    let old = quarantine_by_hand(&w, &f);
    assert_eq!(
        refusal(w.record_file_lost(call(&f))),
        LostRefusal::ReadsClean { cleared: true }
    );
    damage(&r, &f);
    refusal(w.record_file_lost(call(&f)));
    let new = epoch(&w, &f).expect("a new quarantine record");
    assert_ne!(new, old);
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    assert!(held_after_restart(&w, &f));
    w.shutdown().unwrap();
}

#[test]
fn a_wrong_generation_for_a_file_already_lost_is_refused_not_compacted_and_appends_nothing() {
    let r = released_store("lost-wrong-generation");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    w.record_file_lost(call(&f)).unwrap();
    let before = manifest_len(&r);
    let wrong = RecordLost {
        file: CompactedFile {
            generation: f.generation + 1,
            file_id: f.file_id,
        },
        accept_unreadable: false,
        abandon_sources: false,
    };
    assert_eq!(
        refusal(w.record_file_lost(wrong)),
        LostRefusal::NotCompacted
    );
    assert_eq!(manifest_len(&r), before);
    w.shutdown().unwrap();
}

#[test]
fn a_failed_log_directory_sync_or_listing_refuses_listing_failed() {
    for (op, row) in [(FaultOp::SyncDir, "sync"), (FaultOp::ReadDir, "listing")] {
        let (r, _) = released_not_unlinked(&format!("lost-log-{row}"));
        let w = Writer::open(&r.config).unwrap();
        // The start's background scan lists the log directory too; the fault is for the call's listing.
        if let Some(scan) = w.scan.lock().unwrap().as_mut() {
            scan.wait();
        }
        let f = live_compacted(&w).remove(0);
        damage(&r, &f);
        let log = r.dir.join(LOG_DIR);
        r.fs.fail_nth(op, &log.to_string_lossy(), 0, std::io::ErrorKind::Other);
        let x = refusal(w.record_file_lost(call(&f)));
        assert!(
            matches!(x, LostRefusal::ListingFailed { .. }),
            "{row}: {x:?}"
        );
        assert_eq!(lost_and_retired(&w, &f), (false, false));
        w.shutdown().unwrap();
    }
}

/// F-3 (Q-7041): a file behind `RangeUnsupported` that reads back clean still gets W7, and the refusal stays
/// `RangeUnsupported`.
#[test]
fn a_quarantined_file_behind_range_unsupported_that_reads_back_clean_serves_again() {
    let r = released_store("lost-w7-spans");
    let w = Writer::open(&r.config).unwrap();
    let g = live_compacted(&w).remove(0);
    quarantine_by_hand(&w, &g);
    crate::durable::lost_file::SPANS.set(true);
    let x = refusal(w.record_file_lost(call(&g)));
    crate::durable::lost_file::SPANS.set(false);
    assert_eq!(x, LostRefusal::RangeUnsupported);
    assert_eq!(
        epoch(&w, &g),
        None,
        "W7 not written behind RangeUnsupported"
    );
    assert!(!marked(&w, &g));
    w.shutdown().unwrap();
}

/// Q-7735: a second call past W1, at a store whose job never plans (compaction off), is not refused `JobHolds`.
#[test]
fn a_second_call_past_w1_with_a_job_that_never_plans_is_not_job_holds() {
    let (r, _) = released_not_unlinked("lost-second-no-plan");
    listing::LISTS.set(true);
    let w = Writer::open(&r.config).unwrap();
    assert!(w.job_task.is_some(), "no job");
    assert!(!r.config.compaction.enabled);
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    let first = w.record_file_lost(call(&f));
    assert!(epoch(&w, &f).is_some(), "no W1: {first:?}");
    let second = w.record_file_lost(call(&f));
    listing::LISTS.set(false);
    assert!(
        !matches!(second, Err(RecordLostError::Refused(LostRefusal::JobHolds))),
        "{second:?}"
    );
    w.shutdown().unwrap();
}
