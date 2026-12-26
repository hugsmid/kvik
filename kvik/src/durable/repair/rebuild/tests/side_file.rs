//! The side file a rebuild writes: what stops its swap, and who may read it before the record.

use super::*;

#[test]
fn a_side_file_whose_sync_lied_is_written_again_and_counted() {
    let s = store(Row::Batch, "lied");
    let old = s.r.bytes();
    let tmp = copy_tmp(&s.r.path());
    let mut e = turn(&s);
    while s.r.fs.read(&tmp).is_none() {
        e.step();
    }
    s.r.fs.poke(&tmp, s.r.offsets[2] as usize, &[0; 8]);
    run(&mut e);
    assert_eq!((s.r.bytes(), s.r.fs.read(&tmp)), (old.clone(), None));
    assert_eq!(e.bad_writes(), 1);
    settle(&s, &mut e);
    assert_eq!(s.r.bytes(), planned(&old));
    assert_eq!(e.bad_writes(), 1);
}

#[test]
fn a_side_file_the_job_would_not_take_is_never_swapped_in() {
    let s = store(Row::Batch, "admission");
    s.examined();
    let old = s.r.bytes();
    let mut r = Rebuild::new(Parts {
        intervals: Box::new(|_| Some(HashMap::new())),
        job: None,
        report: None,
        reread: Box::new(|_| {}),
    });
    let mut segments = s.segments(false);
    r.hand(SEG);
    while !matches!(r.work.as_ref().map(|w| &w.phase), Some(Phase::Check(..))) {
        r.step(&mut ctx(&s, &mut segments));
    }
    // The hash is the one written; the losses no longer hold what the file leaves out.
    if let Some(Phase::Check(_, v, _)) = r.work.as_mut().map(|w| &mut w.phase) {
        v.gaps = Gaps::default();
    }
    r.step(&mut ctx(&s, &mut segments));
    assert_eq!(r.next(0), Next::Idle);
    assert_eq!((r.bad_writes, s.r.bytes()), (1, old));
    assert_eq!(state(&s).names.len(), 1);
}

#[test]
fn a_full_disk_at_each_write_removes_the_side_file_and_records_nothing() {
    for op in [FaultOp::Create, FaultOp::Write, FaultOp::Sync] {
        let s = store(Row::Batch, &format!("full-{op:?}"));
        let old = s.r.bytes();
        s.r.fs
            .fail_nth(op, ".copy.tmp", 0, std::io::ErrorKind::StorageFull);
        let mut e = turn(&s);
        run(&mut e);
        let got = state(&s);
        assert_eq!(
            (got.bytes, got.names.len(), got.restated),
            (old, 1, 0),
            "{op:?}"
        );
        settle(&s, &mut e);
        assert_eq!(state(&s).restated, 1, "{op:?}: once there is room");
    }
}

#[test]
fn a_sharing_error_at_the_rename_is_tried_again() {
    let s = store(Row::Batch, "sharing");
    let old = s.r.bytes();
    s.r.fs.fail_nth(
        FaultOp::Rename,
        LOG_DIR,
        0,
        std::io::ErrorKind::ResourceBusy,
    );
    let mut e = turn(&s);
    run(&mut e);
    assert_eq!((s.r.bytes(), state(&s).restated), (old, 0));
    assert!(state(&s).finding.is_some());
    settle(&s, &mut e);
    assert_eq!(state(&s).restated, 1);
}

#[test]
fn a_store_that_cannot_write_leaves_the_unrecorded_state_for_the_run_that_can() {
    for row in [Row::Seal, Row::Batch, Row::SealedBad] {
        let s = store(row, "read-only");
        let mut e = turn(&s);
        fail_the_record(&s, &mut e);
        let mid = state(&s);
        s.r.fs.clear_ops();
        settle(&s, &mut e);
        assert_eq!(s.r.fs.ops(), [], "{row:?}: a faulted store writes nothing");
        assert_eq!(state(&s), mid, "{row:?}");
        assert!(!taken(&s), "{row:?}");
        drop(e);
        let s = s.reopen();
        turns(&s);
        assert_eq!(state(&s).restated, 1, "{row:?}");
    }
}

#[test]
fn a_file_replaced_while_its_side_file_waits_is_judged_anew() {
    let s = store(Row::Batch, "tmp-replaced");
    let tmp = copy_tmp(&s.r.path());
    let mut e = turn(&s);
    while s.r.fs.read(&tmp).is_none() {
        e.step();
    }
    e.step();
    s.r.fs.remove_file(&tmp).unwrap();
    let old = s.r.bytes();
    e.step();
    assert_eq!(s.r.bytes(), old);
    settle(&s, &mut e);
    assert_eq!(state(&s).restated, 1);
}

/// The uploads of the store as a backup's driver would make them.
fn uploads(s: &Store) -> Vec<kvik_backup::upload::Step> {
    use kvik_backup::LocalStore;
    use kvik_backup::fake::{DirectPort, MemSink, TestEnvelope, block_on};
    use kvik_backup::keys::Keys;
    use kvik_backup::upload::{BackupDriver, UploadConfig, Uploader};
    use kvik_files::appender::{Appender, Opened};
    use kvik_log::fs::OpenMode;
    use std::time::Duration;
    let fs = s.r.fs.snapshot();
    let f = fs
        .open(&s.r.dir.join(kvik_log::store::STORE), OpenMode::CreateNew)
        .unwrap();
    f.write_at(b"descriptor", 0).unwrap();
    let Ok(Opened::Ready(a)) = Appender::open(&fs, &s.r.dir, STORE, 0) else {
        panic!("corrupt");
    };
    let local = LocalStore {
        fs: Arc::new(fs),
        dir: s.r.dir.clone(),
    };
    let mut u = Uploader::new(
        MemSink::default(),
        TestEnvelope::new([3; 32]),
        Keys::new(STORE),
        local.clone(),
        DirectPort::new(*a, local, STORE, T0),
        UploadConfig {
            max_object: 1 << 30,
            retry_first: Duration::from_secs(1),
            retry_max: Duration::from_secs(1),
        },
    );
    (0..40)
        .map(|k| block_on(u.step(Duration::from_secs(k))))
        .collect()
}

#[test]
fn a_rebuilt_segment_is_not_taken_before_its_record() {
    use kvik_backup::upload::{Step, UploadError};
    for row in [Row::Batch, Row::SealedBad] {
        let s = store(row, "not-taken");
        let mut e = turn(&s);
        fail_the_record(&s, &mut e);
        drop(e);
        s.r.fs.restart();
        let s = s.reopen();
        assert_ne!(state(&s).description.hash, sha(&s.r.bytes()), "{row:?}");
        assert!(
            uploads(&s).iter().any(
                |u| matches!(u, Step::Failed(UploadError::LocalHash { file }) if *file == FILE)
            ),
            "{row:?}: no upload"
        );
        let hash = state(&s).description.hash;
        let back = swap_file::read_back(&s.r.fs, &s.r.path(), hash).unwrap();
        assert!(!back.matched, "{row:?}: no release by its read-back");
        assert!(!taken(&s), "{row:?}: no compaction");
        turns(&s);
        assert!(taken(&s), "{row:?}");
        assert!(
            !uploads(&s).iter().any(|u| matches!(u, Step::Failed(_))),
            "{row:?}: uploaded once recorded"
        );
    }
}

#[test]
fn a_piece_wise_side_file_equals_the_plan_whole() {
    let r = Rig::new("pieces");
    let old = r.bytes();
    let p = plan(&old, &ID, &HashMap::new()).unwrap();
    let mut fill = |at: u64, buf: &mut [u8]| {
        p.read_at(&old, at, buf);
    };
    swap_file::write_side(&r.fs, &r.path(), p.len(), &mut fill).unwrap();
    assert_eq!(r.fs.read(&copy_tmp(&r.path())).unwrap(), p.bytes(&old));
}
