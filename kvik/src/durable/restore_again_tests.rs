//! A restore run again over a directory whose restore is complete (`spec.md` §8 Restore, Failures and end).

use super::*;

fn files(r: &Rig) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    let at = |p: PathBuf| {
        let b = r.fs.read(&p);
        (p, b)
    };
    r.fs.paths().into_iter().map(at).collect()
}

/// A source's bucket and its restore in `DST`.
fn restored(mode: RestoreMode) -> (Rig, SeriesId, Arc<MemSink>, RestoreReport) {
    let r = Rig::new();
    let (a, _) = source(&r, 8, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let report = r.restore_report(DST, sink.clone(), mode).unwrap();
    (r, a, sink, report)
}

/// The boot the mark of `DST` names.
fn mark_boot(r: &Rig) -> [u8; 16] {
    let id = read_descriptor(&r.fs, Path::new(DST)).unwrap().store_id;
    let log = Path::new(DST).join(kvik_log::store::LOG_DIR);
    let b = r.fs.read(&log.join(kvik_log::store::MARK)).unwrap();
    let (_, m) = kvik_log::mark::read_mark(&b, &id).unwrap().unwrap();
    m.boot_id
}

#[test]
fn a_second_full_restore_over_a_store_in_service_is_refused_and_changes_no_file_or_object() {
    for case in ["shut down", "no fact written", "power loss"] {
        let (r, a, sink, _) = restored(RestoreMode::Full);
        let s = r.open(DST).unwrap();
        if case != "no fact written" {
            emit(&s, a, 100, 1.0);
        }
        let served = history(&s, a);
        if case == "power loss" {
            r.fs.crash_after(0);
            drop(s);
            r.fs.power_loss();
            r.boot.reboot();
            r.fs.restart();
        } else {
            shut(s);
        }
        let before = (files(&r), sink.objects(), sink.ops());
        let again = r.restore(DST, sink.clone());
        assert!(
            matches!(again, Err(BackupError::InService { generation: 1 })),
            "{case}: {again:?}"
        );
        assert!(
            (files(&r), sink.objects(), sink.ops()) == before,
            "{case}: a file or an object changed"
        );
        let s = r.open(DST).unwrap();
        assert_eq!(Some(mark_boot(&r)), r.boot.current(), "{case}");
        assert_eq!(history(&s, a), served, "{case}");
        shut(s);
    }
}

#[test]
fn a_drill_restored_again_after_it_was_opened_still_resumes() {
    let (r, a, sink, first) = restored(RestoreMode::Drill);
    let s = r.open(DST).unwrap();
    let served = history(&s, a);
    shut(s);
    let objects = sink.objects();
    let again = r.restore_report(DST, sink.clone(), RestoreMode::Drill);
    assert_eq!(again.unwrap(), first);
    assert_eq!(sink.objects(), objects);
    let s = r.open(DST).unwrap();
    assert_eq!(history(&s, a), served);
    shut(s);
}

#[test]
fn a_full_restore_run_again_before_its_store_is_opened_returns_the_same() {
    let (r, _, sink, first) = restored(RestoreMode::Full);
    let objects = sink.objects();
    let again = r.restore_report(DST, sink.clone(), RestoreMode::Full);
    assert_eq!(again.unwrap(), first);
    assert_eq!(sink.objects(), objects);
}
