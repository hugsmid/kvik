//! The executor's failed directory sync after an unlink (H-7, Q-7101) and its failed removal.

use super::executor::{TestReleaser, appender, compacted, drive, later, present, releaser, step};
use super::*;
use crate::durable::release_executor::Did;

fn store_manifest(r: &Rig, fault: &Arc<Mutex<Option<kvik_log::writer::Fault>>>) -> StoreManifest {
    StoreManifest {
        latch: Arc::default(),
        appender: appender(r),
        synced: Box::new(|| (u32::MAX, u64::MAX)),
        fault: fault.clone(),
        published: kvik_log::published::Published::new(),
        acks: Arc::default(),
        rebuilds: Arc::default(),
        damaged: Default::default(),
    }
}

/// Steps until the first error; the outcomes before it.
fn until_error(rel: &mut TestReleaser, m: &mut StoreManifest, r: &Rig) -> Vec<Did> {
    let at = later(r);
    let mut out = Vec::new();
    for _ in 0..10_000 {
        match step(rel, m, r, &at, &BTreeSet::new()) {
            Ok(Did::Read) => {}
            Ok(d @ (Did::Nothing | Did::Held(_))) => panic!("no error: {out:?} {d:?}"),
            Ok(d) => out.push(d),
            Err(_) => return out,
        }
    }
    panic!("no end: {out:?}")
}

fn log_dir(r: &Rig) -> String {
    r.dir.join(LOG_DIR).to_string_lossy().into_owned()
}

#[test]
fn a_failed_directory_sync_after_an_unlink_latches_the_executor() {
    let (r, _, descs, _) = compacted("exec-sync-dir");
    let fault = Arc::new(Mutex::new(None));
    let mut m = store_manifest(&r, &fault);
    let mut rel = releaser();
    r.fs.fail_nth(FaultOp::SyncDir, &log_dir(&r), 0, io::ErrorKind::Other);
    let did = until_error(&mut rel, &mut m, &r);
    assert!(matches!(did[..], [Did::Recorded(_)]), "{did:?}");
    assert!(!present(&r, &descs[0]), "the first segment was removed");
    assert!(lock(&fault).is_some(), "Q-7101: the store's fault is set");
    assert_eq!(rel.stats().released_segments, 0, "not counted released");
    assert_eq!(rel.stats().awaiting_why.as_deref(), Some("Fault"));
    let at = later(&r);
    for _ in 0..10 {
        assert_eq!(
            step(&mut rel, &mut m, &r, &at, &BTreeSet::new()).unwrap(),
            Did::Faulted
        );
    }
    let seg = FileRef {
        kind: kind::LOG_SEGMENT,
        file_id: descs[1].file_id,
    };
    assert!(
        !m.appender.catalogue().released().contains_key(&seg),
        "no record for the second"
    );
    assert!(present(&r, &descs[1]), "the second is present");
}

#[test]
fn an_earlier_fault_is_kept_and_the_executor_still_latches() {
    let (r, _, _, _) = compacted("exec-sync-dir-first");
    let first = kvik_log::writer::Fault {
        op: kvik_log::writer::FaultOp::Write,
        path: PathBuf::from("earlier"),
        kind: io::ErrorKind::Other,
        message: "earlier".into(),
    };
    let fault = Arc::new(Mutex::new(Some(first.clone())));
    let mut m = store_manifest(&r, &fault);
    let mut rel = releaser();
    r.fs.fail_nth(FaultOp::SyncDir, &log_dir(&r), 0, io::ErrorKind::Other);
    until_error(&mut rel, &mut m, &r);
    assert_eq!(lock(&fault).as_ref(), Some(&first));
    assert_eq!(
        step(&mut rel, &mut m, &r, &later(&r), &BTreeSet::new()).unwrap(),
        Did::Faulted
    );
}

#[test]
fn a_failed_remove_is_retried_and_faults_nothing() {
    let (r, _, descs, _) = compacted("exec-remove");
    let fault = Arc::new(Mutex::new(None));
    let mut m = store_manifest(&r, &fault);
    let mut rel = releaser();
    r.fs.fail_nth(FaultOp::Remove, &log_dir(&r), 0, io::ErrorKind::Other);
    until_error(&mut rel, &mut m, &r);
    assert!(present(&r, &descs[0]));
    assert!(lock(&fault).is_none(), "nothing was removed: no fault");
    assert_eq!(rel.stats().step_errors, 1);
    let at = later(&r);
    for _ in 0..10_000 {
        match step(&mut rel, &mut m, &r, &at, &BTreeSet::new()).unwrap() {
            Did::Nothing | Did::Held(_) => break,
            Did::Faulted => panic!("latched on a failed remove"),
            _ => {}
        }
    }
    assert!(
        !present(&r, &descs[0]) && !present(&r, &descs[1]),
        "retried and released"
    );
    assert!(lock(&fault).is_none());
}

#[test]
fn after_a_failed_directory_sync_and_a_power_loss_a_restart_releases_both_segments() {
    let (r, id, descs, before) = compacted("exec-sync-dir-crash");
    let fault = Arc::new(Mutex::new(None));
    let mut m = store_manifest(&r, &fault);
    let mut rel = releaser();
    r.fs.fail_nth(FaultOp::SyncDir, &log_dir(&r), 0, io::ErrorKind::Other);
    until_error(&mut rel, &mut m, &r);
    drop(rel);
    drop(m);
    r.fs.power_loss();
    let w = Writer::open(&r.config).unwrap();
    assert!(w.losses().is_empty());
    w.shutdown().unwrap();
    drop(w);
    let mut a = appender(&r);
    drive(&mut releaser(), &mut a, &r, &later(&r));
    drop(a);
    assert!(!present(&r, &descs[0]) && !present(&r, &descs[1]));
    assert_eq!(super::executor::everything(&r, id), before);
}
