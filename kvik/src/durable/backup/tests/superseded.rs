//! backup-81d 3.4: a store a restore superseded is retired for the rest of the process (I-4), and attach reads the
//! claims again after a restart (Q-10243).

use kvik_backup::claim;
use kvik_backup::keys::ClaimMarker;

use super::*;
use crate::backend::Error;
use crate::consume::{Funnel, Select};
use crate::{EmitError, Health, Reading, Value, WriteError};

/// The object of a claim of `generation` as a restore of `s` puts it.
pub(super) fn sealed_claim(s: &Store, generation: u32) -> Vec<u8> {
    let id = w(s).store_id;
    let marker = ClaimMarker {
        generation,
        nonce: 5,
    };
    claim::seal(&ChunkedXChaCha::new([7; 32], id), &Keys::new(id), &marker).unwrap()
}

fn claim(sink: &MemSink, s: &Store, generation: u32) {
    let keys = Keys::new(w(s).store_id);
    sink.set(&keys.claim(generation), &sealed_claim(s, generation));
}

/// New facts past every earlier one, sealed: the next record goes up after a claims read.
fn more(r: &Rig, s: &Store) {
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    emit(s, a, 1_000, 1.0);
    r.seal(s, SRC);
}

fn superseded_health(s: &Store, generation: u32) -> bool {
    match s.health() {
        Health::ReadOnly { cause, reasons } => {
            matches!(cause, crate::Fault::Superseded { generation: g } if g == generation)
                && reasons.contains(&Reason::Superseded { generation })
        }
        _ => false,
    }
}

fn log_stopped(s: &Store) -> bool {
    w(s).log().as_ref().is_some_and(|l| l.fault().is_some())
}

/// I-4: `define_series`, `emit` and consumer writes refuse with the superseded fault (Q-11431).
fn writes_refused(s: &Store, generation: u32) {
    let t = crate::time::Timestamp(1_767_225_600_000_000_000);
    let id = block_on(s.define_series(gauge("site/z/power")));
    assert!(
        matches!(id, Err(crate::DefineError::Write(WriteError::ReadOnly(crate::Fault::Superseded { generation: g }))) if g == generation),
        "{id:?}"
    );
    let c = w(s).route("c", &Funnel::facts(Select::All));
    assert!(
        matches!(c, Err(Error::Superseded(g)) if g == generation),
        "{c:?}"
    );
    let any = crate::SeriesId(1);
    let e = block_on(s.emit(&[Reading::new(any, t, Value::F64(1.0))]));
    assert!(
        matches!(e, Err(EmitError::ReadOnly(crate::Fault::Superseded { generation: g })) if g == generation),
        "{e:?}"
    );
}

#[test]
fn a_claim_found_by_the_upload_thread_retires_the_store_for_the_rest_of_the_process() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 2, 2);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    claim(&sink, &s, 1);
    more(&r, &s);
    until("the upload thread never saw the claim", || {
        superseded_health(&s, 1)
    });
    let puts = sink.puts();
    writes_refused(&s, 1);
    assert!(s.stats().backup.attached);
    assert!(matches!(
        attach(&s, sink.clone()),
        Err(BackupError::ReadOnly(crate::Fault::Superseded {
            generation: 1
        }))
    ));
    until("the log never stopped", || log_stopped(&s));
    for _ in 0..5 {
        r.clock.advance(Duration::from_secs(60));
        let _ = s.tick();
    }
    assert!(superseded_health(&s, 1));
    assert_eq!(sink.puts(), puts);
    assert!(matches!(
        block_on(s.shutdown()),
        Err(WriteError::ReadOnly(crate::Fault::Superseded {
            generation: 1
        }))
    ));
}

#[test]
fn a_superseded_step_of_a_scripted_driver_retires_the_store() {
    let r = Rig::new();
    let s = open(&r);
    let (mut run, shared, _, _) = run_with();
    run.superseder = w(&s).superseder();
    let mut d = ScriptedDriver::default();
    d.steps.push_back(Step::Progress);
    d.steps
        .push_back(Step::Failed(UploadError::Superseded { by: 3 }));
    d.steps.push_back(Step::Progress);
    std::thread::spawn(move || run.go(Box::new(d)))
        .join()
        .unwrap();
    assert_eq!(lock(&shared).steps, 2);
    assert!(superseded_health(&s, 3));
    writes_refused(&s, 3);
}

#[test]
fn a_claim_seen_by_the_probe_refuses_attach_as_superseded_and_retires_the_store() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 2, 2);
    let sink = Arc::new(MemSink::new());
    claim(&sink, &s, 1);
    claim(&sink, &s, 2);
    assert!(matches!(
        attach(&s, sink.clone()),
        Err(BackupError::Superseded { generation: 2 })
    ));
    let puts = sink.puts();
    assert!(superseded_health(&s, 2));
    assert!(!s.stats().backup.attached);
    assert!(!w(&s).backup.gauge.attached.load(Ordering::SeqCst));
    writes_refused(&s, 2);
    assert_eq!(sink.puts(), puts);
}

/// Q-10243: the state is not written down; after a restart ingest is taken until the attach reads the claims.
#[test]
fn after_a_restart_a_superseded_store_takes_ingest_until_attach_refuses_it() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 2, 2);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    claim(&sink, &s, 1);
    more(&r, &s);
    until("the upload thread never saw the claim", || {
        superseded_health(&s, 1)
    });
    drop(s);
    let s = open(&r);
    assert!(matches!(s.health(), Health::Ok), "{:?}", s.health());
    let a = block_on(s.define_series(gauge("site/c/power"))).unwrap();
    emit(&s, a, 50, 1.0);
    assert!(matches!(
        attach(&s, sink),
        Err(BackupError::Superseded { generation: 1 })
    ));
    assert!(superseded_health(&s, 1));
    writes_refused(&s, 1);
}

/// 3.4 step 2 (E14, E15): the chunk job and the tree job stop as for a disk fault.
#[test]
fn a_superseded_store_runs_no_compaction_and_no_tree_work() {
    let r = Rig::new();
    let s = open_with(&r, compaction_on);
    ingest(&r, &s, 6, 2);
    w(&s).supersede(4);
    until("the log never stopped", || log_stopped(&s));
    let runs = s.stats().maintenance.runs;
    let before = r.fs.ops().len();
    for _ in 0..40 {
        r.clock.advance(Duration::from_secs(30));
        let _ = s.tick();
    }
    assert_eq!(s.stats().maintenance.runs, runs);
    // The last status file (Q-13673) is written by `kvik-maint`, which may see the stop after this thread.
    let status = |p: &Path| {
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        name.starts_with("status-")
    };
    let mut ops = r.fs.ops().split_off(before);
    ops.retain(|o| !status(&o.path));
    assert!(ops.is_empty(), "{ops:?}");
    assert!(superseded_health(&s, 4));
}

/// Q-11260: a shutdown while the probe waits leaves no upload thread once the probe ends.
#[test]
fn a_shutdown_while_the_probe_waits_leaves_no_upload_thread() {
    let r = Rig::new();
    let s = open(&r);
    let sink = Arc::new(HoldSink::default());
    sink.hold(true);
    let mut f = std::pin::pin!(s.attach_backup(sink.clone(), KEY));
    let mut cx = Context::from_waker(Waker::noop());
    while sink.pending.load(Ordering::SeqCst) == 0 {
        assert!(f.as_mut().poll(&mut cx).is_pending());
    }
    block_on(s.shutdown()).unwrap();
    sink.hold(false);
    let out = block_on(f);
    assert!(!w(&s).backup.running(), "{out:?}");
}

/// 3.4: the model's `Reason::Superseded` maps to the durable store's fault and reason.
#[test]
fn the_models_health_for_a_superseded_store_matches_the_durable_store() {
    let r = Rig::new();
    let d = open(&r);
    w(&d).supersede(2);
    let r2 = Rig::new();
    let m = block_on(Store::open(r2.config(SRC).backend(crate::Backend::Model))).unwrap();
    m.with_model(|e| {
        e.disk.bucket.reachable = true;
        e.disk.bucket.claims.extend([1, 2]);
        e.upload();
    })
    .unwrap();
    let shape = |h: Health| match h {
        Health::ReadOnly { cause, reasons } => (
            format!("{cause:?}"),
            reasons
                .into_iter()
                .filter(|r| matches!(r, Reason::Superseded { .. }))
                .collect::<Vec<_>>(),
        ),
        h => panic!("{h:?}"),
    };
    let want = shape(d.health());
    assert_eq!(want.1, vec![Reason::Superseded { generation: 2 }]);
    assert_eq!(shape(m.health()), want);
}

/// Q-10338 (as built): a start's rebuild before any attach is final; one that lost every copy record leaves
/// `has_backup()` false, and the attach passes against the whole bucket and uploads to rest again.
#[test]
fn a_rebuild_before_attach_that_lost_every_copy_record_is_final_and_reattaches_to_the_whole_bucket()
{
    use kvik_files::image::read as read_image;
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 4, 2);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    let id = w(&s).store_id;
    assert!(catalogue(&s).has_backup());
    shut(s);
    let path = Path::new(SRC).join(kvik_log::store::MANIFEST);
    let image = read_image(&r.fs.read(&path).unwrap(), &id).unwrap();
    for rec in &image.records[1..image.records.len() - 1] {
        r.fs.poke(&path, rec.offset as usize + 20, b"\xff\xff");
    }
    let s = open(&r);
    let rebuilt = match s.health() {
        Health::Degraded { reasons } => reasons.into_iter().find_map(|r| match r {
            Reason::ManifestRebuilt { provisional, .. } => Some(provisional),
            _ => None,
        }),
        _ => None,
    };
    assert_eq!(rebuilt, Some(false));
    assert!(!catalogue(&s).has_backup());
    attach(&s, sink).unwrap();
    wait_idle(&s);
    assert!(catalogue(&s).has_backup());
    assert!(backup_reason(&s).is_none());
    shut(s);
}

/// I-4 under a kill: a kill at any sink operation after a restore's claim, then a restart; the attach refuses
/// `Superseded`, retires the store and puts nothing.
#[test]
fn a_kill_at_any_sink_operation_after_a_claim_then_restart_and_attach_refuse_superseded() {
    let start = |r: &Rig| {
        let s = open(r);
        ingest(r, &s, 4, 2);
        let sink = Arc::new(MemSink::new());
        attach(&s, sink.clone()).unwrap();
        wait_idle(&s);
        claim(&sink, &s, 1);
        (s, sink)
    };
    let total = {
        let r = Rig::new();
        let (s, sink) = start(&r);
        let from = sink.ops();
        more(&r, &s);
        until("the claim was never seen", || superseded_health(&s, 1));
        sink.ops() - from
    };
    assert!(total > 0);
    for k in 0..=total {
        let r = Rig::new();
        let (s, sink) = start(&r);
        let base = sink.ops();
        sink.kill_at(Some(base + k));
        more(&r, &s);
        until("neither killed nor superseded", || {
            superseded_health(&s, 1) || sink.ops() > base + k
        });
        drop(s);
        sink.kill_at(None);
        let s = open(&r);
        *lock(&w(&s).backup.tuning) = fast();
        let puts = sink.puts();
        let a = attach(&s, sink.clone());
        assert!(
            matches!(a, Err(BackupError::Superseded { generation: 1 })),
            "kill at {k}: {a:?}"
        );
        assert!(superseded_health(&s, 1));
        assert_eq!(sink.puts(), puts, "kill at {k}");
    }
}

/// The upload thread never keeps the store's lock: a store dropped while its thread waits on the sink reopens at once.
#[test]
fn a_store_dropped_while_its_upload_thread_waits_on_the_sink_reopens_at_once() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 2, 2);
    let sink = Arc::new(HoldSink::default());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    sink.hold(true);
    more(&r, &s);
    until("the upload thread never put", || {
        sink.pending.load(Ordering::SeqCst) > 0
    });
    drop(s);
    let s = open(&r);
    let a = block_on(s.define_series(gauge("site/b/power"))).unwrap();
    emit(&s, a, 2_000, 1.0);
    assert!(
        !matches!(s.health(), Health::ReadOnly { .. }),
        "{:?}",
        s.health()
    );
    sink.hold(false);
}

/// Q-13036: only a claim that opens retires a store.
#[test]
fn an_object_that_is_no_claim_stops_uploads_with_a_reason_and_the_store_takes_readings() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 2, 2);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    let key = Keys::new(w(&s).store_id).claim(1);
    sink.set(&key, b"claim");
    more(&r, &s);
    until("the object was never met", || backup_reason(&s).is_some());
    let Some(Reason::BackupStalled { error, .. }) = backup_reason(&s) else {
        panic!("{:?}", s.health());
    };
    assert!(error.contains(&key), "{error}");
    let a = block_on(s.define_series(gauge("site/c/power"))).unwrap();
    emit(&s, a, 2_000, 1.0);
    assert!(
        matches!(s.health(), Health::Degraded { .. }),
        "{:?}",
        s.health()
    );
    assert!(w(&s).backup.superseded().is_none());
    assert!(w(&s).backup.gauge.read(Duration::ZERO).stalled);
    assert_eq!(sink.objects()[&key], b"claim");
    shut(s);
}

#[test]
fn and_uploads_go_on_once_it_is_removed() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 2, 2);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    let key = Keys::new(w(&s).store_id).claim(1);
    sink.set(&key, b"claim");
    more(&r, &s);
    until("the object was never met", || backup_reason(&s).is_some());
    assert!(!all_copied(&s));
    sink.remove(&key);
    wait_idle(&s);
    assert_eq!(backup_reason(&s), None);
    shut(s);
}

/// Q-13173: refused at the attach, not attached and stalled.
#[test]
fn an_attach_beside_it_is_refused_with_its_own_reason_and_the_store_takes_readings() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 2, 2);
    let sink = Arc::new(MemSink::new());
    let key = Keys::new(w(&s).store_id).claim(1);
    sink.set(&key, b"claim");
    let e = attach(&s, sink.clone());
    let refused = BackupRefusal::ForeignClaim { generation: 1 };
    assert!(
        matches!(&e, Err(BackupError::Refused(why)) if *why == refused),
        "{e:?}"
    );
    assert_eq!(backup_reason(&s), Some(Reason::BackupRefused(refused)));
    assert!(!s.stats().backup.attached);
    assert!(w(&s).backup.superseded().is_none());
    more(&r, &s);
    sink.remove(&key);
    attach(&s, sink).unwrap();
    wait_idle(&s);
    assert_eq!(backup_reason(&s), None);
    shut(s);
}
