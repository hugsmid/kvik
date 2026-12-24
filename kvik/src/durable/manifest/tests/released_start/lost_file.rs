//! Recording a damaged compacted file lost over a released prefix (corruption-ack design 2, 4 and 5; step 2b).

use super::executor::appender;
use super::*;
use crate::lost::{CompactedFile, LostRefusal, RecordLost, RecordLostError};
use kvik_files::appender::Appender;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_log::manifest::{LossCause, LostRange};

/// Schedules in a row that end with no crash, after which a fault loop stops: the call's file operations are spent.
/// The writer's threads move its crash points by timing (22 to 25 points, all below 31, measured), so the run is
/// counted rather than fixed.
pub(super) const QUIET: usize = 64;

/// The live compacted files the writer's catalogue lists.
pub(super) fn live_compacted(w: &Writer) -> Vec<FileDescription> {
    let s = slot(w);
    let d = s.wait().unwrap();
    d.appender()
        .catalogue()
        .live()
        .filter(|e| e.description.kind == kind::COMPACTED)
        .map(|e| e.description.clone())
        .collect()
}

pub(super) fn damage(r: &Rig, f: &FileDescription) {
    r.fs.poke(
        &final_path(&r.dir, f.generation, f.file_id),
        64,
        b"XXXXXXXX",
    );
}

pub(super) fn call(f: &FileDescription) -> RecordLost {
    RecordLost {
        file: CompactedFile {
            generation: f.generation,
            file_id: f.file_id,
        },
        accept_unreadable: false,
        abandon_sources: false,
    }
}

fn lost_and_retired(w: &Writer, f: &FileDescription) -> (bool, bool) {
    let s = slot(w);
    let d = s.wait().unwrap();
    let c = d.appender().catalogue();
    (
        c.is_lost_file(f.file_ref()),
        c.file(f.file_ref()).is_some_and(|e| !e.is_live()),
    )
}

/// Two of three segments compacted and released but still in the log directory; the writer is shut down.
fn released_not_unlinked(name: &str) -> (Rig, Vec<FileDescription>) {
    let (r, w, id) = sealed_store(name, 3);
    let gone = compact_and_release(&r, &w, 2, true);
    emit(&w, id, 1_000, "ABOVE");
    w.shutdown().unwrap();
    drop(w);
    (r, gone)
}

fn remove_registry(r: &Rig) {
    let reg = r.dir.join(kvik_log::registry::REGISTRY_DIR);
    for p in r.fs.paths() {
        if p.starts_with(&reg) {
            r.fs.remove_file(&p).unwrap();
        }
    }
}

/// W1 and W2 for `f`, as the call writes them, and no retire: a stop between W2 and W3.
fn record_without_retire(a: &mut Appender, f: &FileDescription) {
    for b in w1_w2(a.catalogue(), f) {
        a.append(b, 13).unwrap();
    }
}

/// The bodies of W1 and W2 for `f`.
pub(in crate::durable::manifest::tests) fn w1_w2(
    c: &kvik_files::catalogue::Catalogue,
    f: &FileDescription,
) -> [Body; 2] {
    let q = Quarantine {
        file: f.clone(),
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    let (first, last) = f.range.unwrap();
    let positions = c
        .layout(f.file_ref())
        .unwrap()
        .positions
        .iter()
        .filter(|(g, _)| *g == first.0)
        .map(|(_, n)| *n)
        .sum();
    let l = LostRange {
        identity: first,
        first,
        last,
        file_id: f.file_id,
        offset: 0,
        length: 0,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
        positions: Some(positions),
    };
    [q.to_body(), Body::LostRange(l)]
}

#[test]
fn a_damaged_file_with_no_source_is_recorded_lost_and_retired() {
    let r = released_store("lost-basic");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    let report = w.record_file_lost(call(&f)).unwrap().report;
    assert!(report.recorded && !report.acknowledged, "{report:?}");
    assert_eq!(lost_and_retired(&w, &f), (true, true));
    assert!(
        w.losses()
            .iter()
            .any(|l| l.recorded && l.file_id == Some(f.file_id)),
        "{:?}",
        w.losses()
    );
    w.shutdown().unwrap();
}

#[test]
fn a_segment_unlinked_but_not_synced_is_not_taken_for_released() {
    let (r, gone) = released_not_unlinked("lost-unsynced");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    let log = r.dir.join(LOG_DIR);
    let names: Vec<PathBuf> = gone
        .iter()
        .map(|d| {
            log.join(
                SegmentName {
                    generation: d.generation,
                    file_id: d.file_id,
                    sealed: true,
                }
                .to_string(),
            )
        })
        .collect();
    for n in &names {
        r.fs.remove_file(n).unwrap();
    }
    w.record_file_lost(call(&f)).unwrap();
    r.fs.power_loss();
    let back: Vec<_> = names.iter().filter(|n| r.fs.read(n).is_some()).collect();
    assert!(
        back.is_empty(),
        "a loss was recorded over segments a crash brings back: {back:?}"
    );
}

#[test]
fn a_failed_directory_sync_refuses_listing_failed() {
    let r = released_store("lost-sync-fails");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    r.fs.fail_nth(FaultOp::SyncDir, "data", 0, std::io::ErrorKind::Other);
    let refused = w.record_file_lost(call(&f));
    assert!(
        matches!(
            refused,
            Err(RecordLostError::Refused(LostRefusal::ListingFailed { .. }))
        ),
        "{refused:?}"
    );
    assert_eq!(lost_and_retired(&w, &f), (false, false));
    w.shutdown().unwrap();
}

#[test]
fn an_unseeded_start_between_the_lost_record_and_the_retire_opens() {
    let r = released_store("lost-unseeded-w2");
    let f = {
        let mut a = appender(&r);
        let f = a
            .catalogue()
            .live()
            .find(|e| e.description.kind == kind::COMPACTED)
            .unwrap()
            .description
            .clone();
        record_without_retire(&mut a, &f);
        f
    };
    damage(&r, &f);
    remove_registry(&r);
    let w = Writer::open(&r.config).expect("the start opens over the lost file");
    assert_eq!(
        lost_and_retired(&w, &f),
        (true, true),
        "the start rolled forward"
    );
    w.shutdown().unwrap();
}

/// Q-7082: what an unseeded start over a released prefix does once every file of the run, the definitions' first
/// holder among them, is recorded lost. It opens, degraded by each loss; it does not refuse.
#[test]
fn an_unseeded_start_after_every_file_of_a_released_run_is_recorded_lost_opens_degraded_by_each_loss()
 {
    let r = released_store("lost-q7082");
    let w = Writer::open(&r.config).unwrap();
    let files = live_compacted(&w);
    assert!(!files.is_empty());
    for f in &files {
        damage(&r, f);
        w.record_file_lost(call(f)).unwrap();
    }
    w.shutdown().unwrap();
    drop(w);
    remove_registry(&r);
    let w = Writer::open(&r.config).expect("the unseeded start opens");
    let lost: Vec<_> = w
        .losses()
        .into_iter()
        .filter(|l| l.recorded && l.cause == crate::health::LossCause::Corruption)
        .collect();
    assert_eq!(lost.len(), files.len(), "{lost:?}");
    assert!(matches!(w.health(), Health::Degraded { .. }));
    w.shutdown().unwrap();
}

/// Judge holds and `data/` holds every live compacted file.
fn sound(w: &Writer, r: &Rig) {
    let s = slot(w);
    let d = s.wait().unwrap();
    let c = d.appender().catalogue();
    assert_eq!(
        kvik_files::compaction::judge(c),
        kvik_files::compaction::Judgement::Holds
    );
    for e in c.live().filter(|e| e.description.kind == kind::COMPACTED) {
        let p = final_path(&r.dir, e.description.generation, e.description.file_id);
        assert!(r.fs.read(&p).is_some(), "a live file is missing: {p:?}");
    }
}

/// A-1, A-3, P-3: a kill at every file operation of the call, each followed by a restart (up to 1,024 schedules, ending
/// after [`QUIET`] with no crash; a power loss is Q-7595): after the start and its roll-forward the file is live and
/// not lost, or lost and retired; at most one loss and one quarantine record name it.
#[test]
fn a_kill_at_any_file_operation_of_recording_a_file_lost_leaves_a_holder_or_a_loss() {
    let r = released_store("lost-faults");
    let f = {
        let a = appender(&r);
        a.catalogue()
            .live()
            .find(|e| e.description.kind == kind::COMPACTED)
            .unwrap()
            .description
            .clone()
    };
    damage(&r, &f);
    Writer::open(&r.config).unwrap().shutdown().unwrap();
    let clean = r.fs.snapshot();
    let (mut lost, mut kept) = (0, 0);
    let mut quiet = 0;
    for n in 0..1_024 {
        if quiet == QUIET {
            break;
        }
        let fs = clean.snapshot();
        let run = Rig {
            config: super::super::config_on(&fs, &r.clock, &r.dir, true),
            fs,
            clock: r.clock.clone(),
            dir: r.dir.clone(),
        };
        let w = Writer::open(&run.config).unwrap();
        run.fs.crash_after(n);
        let _ = w.record_file_lost(call(&f));
        drop(w);
        quiet = if run.fs.crashed() { 0 } else { quiet + 1 };
        run.fs.restart();
        let w = Writer::open(&run.config).unwrap_or_else(|e| panic!("{n}: {e}"));
        sound(&w, &run);
        let (is_lost, retired) = lost_and_retired(&w, &f);
        assert_eq!(is_lost, retired, "{n}: lost {is_lost}, retired {retired}");
        let named = w
            .losses()
            .iter()
            .filter(|l| l.recorded && l.file_id == Some(f.file_id))
            .count();
        assert!(named <= 1, "{n}: {named} losses");
        let findings = {
            let s = slot(&w);
            let d = s.wait().unwrap();
            d.appender()
                .catalogue()
                .findings()
                .filter(|c| matches!(c, kvik_files::corruption::Corruption::File { file, .. } if *file == f.file_ref()))
                .count()
        };
        assert!(findings <= 1, "{n}: {findings} quarantine records");
        if is_lost {
            lost += 1;
        } else {
            kept += 1;
        }
        w.shutdown().unwrap();
    }
    assert!(lost > 0 && kept > 0, "lost {lost}, kept {kept}");
}

#[test]
fn a_file_that_reads_back_clean_is_never_recorded_lost() {
    let r = released_store("lost-clean");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    let refused = w.record_file_lost(call(&f));
    assert!(
        matches!(
            refused,
            Err(RecordLostError::Refused(LostRefusal::ReadsClean {
                cleared: false
            }))
        ),
        "{refused:?}"
    );
    assert_eq!(lost_and_retired(&w, &f), (false, false));
    w.shutdown().unwrap();
}

#[test]
fn a_failed_listing_refuses_and_is_not_an_empty_listing() {
    let r = released_store("lost-list-fails");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    damage(&r, &f);
    r.fs.fail_nth(FaultOp::ReadDir, "data", 0, std::io::ErrorKind::Other);
    let refused = w.record_file_lost(call(&f));
    assert!(
        matches!(
            refused,
            Err(RecordLostError::Refused(LostRefusal::ListingFailed { .. }))
        ),
        "{refused:?}"
    );
    assert_eq!(lost_and_retired(&w, &f), (false, false));
    w.shutdown().unwrap();
}

#[test]
fn a_second_call_after_the_loss_is_recorded_returns_the_report_and_writes_only_the_retire() {
    let r = released_store("lost-second");
    let w = Writer::open(&r.config).unwrap();
    let f = live_compacted(&w).remove(0);
    {
        let s = slot(&w);
        let mut d = s.wait().unwrap();
        let (first, last) = f.range.unwrap();
        let l = LostRange {
            identity: first,
            first,
            last,
            file_id: f.file_id,
            offset: 0,
            length: 0,
            cause: LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
            positions: Some(0),
        };
        d.append(Body::LostRange(l), 13).unwrap();
    }
    assert_eq!(lost_and_retired(&w, &f), (true, false));
    let report = w
        .record_file_lost(call(&f))
        .expect("the existing report, not a read-back")
        .report;
    assert!(report.recorded);
    assert_eq!(lost_and_retired(&w, &f), (true, true));
    w.shutdown().unwrap();
}

/// The live compacted files but the one of the definitions, whose range is one position; the widest last.
fn files_of_facts(w: &Writer) -> Vec<FileDescription> {
    let mut files = live_compacted(w);
    files.sort_by_key(windows::width);
    files.remove(0);
    files
}

/// Q-13290: the range of the second file lies inside the first's.
#[test]
fn a_file_lost_inside_a_recorded_loss_returns_the_loss_that_took_it_in() {
    let (r, w, _, _) = windows::two_files("lost-inside", true);
    let files = files_of_facts(&w);
    let [inner, outer] = &files[..] else {
        panic!("{files:?}")
    };
    let record = |f| -> crate::health::LossReport {
        damage(&r, f);
        w.record_file_lost(call(f)).unwrap().report
    };
    let first = record(outer);
    let both = record(inner);
    assert_eq!(lost_and_retired(&w, inner), (true, true));
    assert_eq!(both.identity, first.identity);
    let own = inner.range.unwrap().0;
    let own = crate::types::Position::new(own.0, own.1);
    assert!(both.absorbed.contains(&own), "{both:?}");
    for f in [inner, outer] {
        assert_eq!(w.record_file_lost(call(f)).unwrap().report, both);
    }
    w.shutdown().unwrap();
}

mod abandon;
mod marks;
mod model_twin;
mod power;
mod reads;
mod running;
mod windows;
