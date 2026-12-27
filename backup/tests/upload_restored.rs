//! The upload driver over a directory a full restore wrote (Q-610): its uploaded form of the restore record is the one
//! the restore put, so a listing that does not show that record only repeats a `put` of identical bytes, and the
//! records after it chain on; its markers follow the restore's, with none repeated for the restore record (Q-614).
//! The attach probe in each order with a restore's (Q-341, I-8), and `backed_up_through` after a restore (Q-342, I-9).

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use kvik_backup::envelope::Envelope;
use kvik_backup::fake::{DirectPort, MemSink, TestEnvelope, block_on};
use kvik_backup::keys::{Keys, ObjectName};
use kvik_backup::marker::{Marker, Summary};
use kvik_backup::plan::{PlanMode, check_chain};
use kvik_backup::upload::{BackupDriver, Refused, Step, UploadConfig, UploadError, Uploader};
use kvik_backup::uploaded::UploadedRecord;
use kvik_files::appender::{Appender, Opened};
use kvik_files::catalogue::Catalogue;
use kvik_files::image;
use kvik_files::record::Body;
use kvik_files::restore::record_bytes;
use kvik_log::fs::{Fs, MemFs, OpenMode};
use kvik_log::manifest::encode_initial;
use support::*;

fn upload_cfg() -> UploadConfig {
    UploadConfig {
        max_object: 1 << 30,
        retry_first: Duration::from_secs(1),
        retry_max: Duration::from_secs(60),
    }
}

fn attach(sink: Arc<MemSink>, fs: &MemFs) -> Uploader<Arc<MemSink>, TestEnvelope, DirectPort> {
    let Opened::Ready(app) = Appender::open(fs, Path::new(DIR), ID, 0).unwrap() else {
        panic!("a corrupt manifest");
    };
    Uploader::new(
        sink,
        TestEnvelope::new(KEY),
        Keys::new(ID),
        local(fs),
        DirectPort::new(*app, local(fs), ID, 200),
        upload_cfg(),
    )
}

fn probe<D: BackupDriver>(d: &mut D) -> Result<(), Refused> {
    static PROBE_NONCE: AtomicU64 = AtomicU64::new(1);
    block_on(d.probe(&mut || PROBE_NONCE.fetch_add(1, Ordering::Relaxed)))
}

/// The store the bucket was uploaded from: its descriptor and an initial manifest of generation 0.
fn original(src: &Source) -> MemFs {
    let fs = MemFs::new();
    for (name, bytes) in [
        ("MANIFEST", encode_initial(ID, 100)),
        ("STORE", src.store.clone()),
    ] {
        let path = Path::new(DIR).join(name);
        let f = fs.open(&path, OpenMode::CreateNew).unwrap();
        f.write_at(&bytes, 0).unwrap();
        f.sync_all().unwrap();
    }
    fs.sync_dir(Path::new(DIR)).unwrap();
    fs
}

fn idle<D: BackupDriver>(d: &mut D) {
    let mut now = Duration::ZERO;
    for _ in 0..1_000 {
        match block_on(d.step(now)) {
            Step::Progress => {}
            Step::Idle => return,
            Step::Retry { after, .. } => now += after,
            s => panic!("{s:?}"),
        }
    }
    panic!("not idle");
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Attach,
    Restore,
}

#[test]
fn i8_the_probe_passes_in_each_order_of_attach_and_restore() {
    for order in [
        [Op::Attach, Op::Attach],
        [Op::Attach, Op::Restore],
        [Op::Restore, Op::Attach],
        [Op::Restore, Op::Restore],
    ] {
        let mut src = source(ID, 2, false);
        let sink = Arc::new(mem_with(&bucket(&mut src)));
        let mut current = original(&src);
        for op in order {
            match op {
                Op::Attach => assert_eq!(
                    probe(&mut attach(sink.clone(), &current)),
                    Ok(()),
                    "{order:?}"
                ),
                Op::Restore => {
                    let fs = MemFs::new();
                    let r = restore(&mut restorer(sink.clone(), &fs, PlanMode::Full, KEY));
                    assert!(r.is_ok(), "{order:?}: {r:?}");
                    current = fs;
                }
            }
        }
    }
}

#[test]
fn q341_an_attach_after_a_full_restore_passes_and_the_superseded_store_is_refused() {
    let mut src = source(ID, 2, false);
    let sink = Arc::new(mem_with(&bucket(&mut src)));
    let before = original(&src);
    let fs = MemFs::new();
    let (p, _) = restore(&mut restorer(sink.clone(), &fs, PlanMode::Full, KEY)).unwrap();
    assert_eq!(probe(&mut attach(sink.clone(), &fs)), Ok(()));
    let mut old = attach(sink.clone(), &before);
    assert_eq!(
        probe(&mut old),
        Err(Refused::Superseded {
            by: p.record.generation
        })
    );
    assert!(matches!(
        block_on(old.step(Duration::ZERO)),
        Step::Failed(UploadError::Superseded { by }) if by == p.record.generation
    ));
}

/// Q-10590: a file the restore recorded lost is a recorded loss, so `backed_up_through` passes over it.
#[test]
fn q10590_backed_up_through_reaches_the_restored_end_over_a_file_the_restore_recorded_lost() {
    let mut src = source(ID, 3, false);
    let objects = bucket(&mut src);
    let lost_key = Keys::new(src.id).file(&src.segments[1].0, 0);
    let sink = Arc::new(FaultSink::new(mem_with(&objects)));
    sink.set(&lost_key, Some(Fault::Lose));
    let fs = MemFs::new();
    let (p, o) = restore(&mut restorer(sink.clone(), &fs, PlanMode::Full, KEY)).unwrap();
    assert_eq!(o.lost.len(), 1);
    let Opened::Ready(app) = Appender::open(&fs, Path::new(DIR), ID, 0).unwrap() else {
        panic!("a corrupt manifest");
    };
    let mut d = Uploader::new(
        sink.clone(),
        TestEnvelope::new(KEY),
        Keys::new(ID),
        local(&fs),
        DirectPort::new(*app, local(&fs), ID, 200),
        upload_cfg(),
    );
    assert_eq!(probe(&mut d), Ok(()));
    idle(&mut d);
    let through = d.progress().backed_up_through;
    assert!(
        through >= Some(p.record.restored_end),
        "{through:?} below {:?}",
        p.record.restored_end
    );
}

#[test]
fn i9_after_a_full_restore_an_attach_uploads_to_idle_backed_up_through_the_restored_end() {
    let mut src = source(ID, 3, false);
    let sink = Arc::new(mem_with(&bucket(&mut src)));
    let fs = MemFs::new();
    let (p, _) = restore(&mut restorer(sink.clone(), &fs, PlanMode::Full, KEY)).unwrap();
    let mut d = attach(sink.clone(), &fs);
    assert_eq!(probe(&mut d), Ok(()));
    idle(&mut d);
    let through = d.progress().backed_up_through;
    assert!(
        through >= Some(p.record.restored_end),
        "{through:?} below {:?}",
        p.record.restored_end
    );
}

#[test]
fn the_upload_driver_over_a_restored_directory_repeats_the_restore_record_byte_for_byte_and_chains_on()
 {
    let mut src = source(ID, 2, false);
    let sink = Arc::new(FaultSink::new(mem_with(&bucket(&mut src))));
    let fs = MemFs::new();
    let (p, _) = restore(&mut restorer(sink.clone(), &fs, PlanMode::Full, KEY)).unwrap();
    let g = p.record.generation;
    let keys = Keys::new(ID);
    let first = keys.record(g, 1);
    let put_by_restore = sink.inner.objects()[&first].clone();
    let puts_before = sink.count("put", &first);
    let Opened::Ready(mut app) = Appender::open(&fs, Path::new(DIR), ID, 0).unwrap() else {
        panic!("a corrupt restored manifest");
    };
    app.append(Body::Empty, 200).unwrap();
    app.append(Body::Empty, 200).unwrap();
    sink.set(&first, Some(Fault::Unlisted));
    let cfg = UploadConfig {
        max_object: 1 << 30,
        retry_first: Duration::from_secs(1),
        retry_max: Duration::from_secs(60),
    };
    let mut d = Uploader::new(
        sink.clone(),
        TestEnvelope::new(KEY),
        keys.clone(),
        local(&fs),
        DirectPort::new(*app, local(&fs), ID, 200),
        cfg,
    );
    let mut now = Duration::ZERO;
    for _ in 0..1_000 {
        match block_on(d.step(now)) {
            Step::Progress => {}
            Step::Idle => break,
            Step::Retry { after, .. } => now += after,
            s => panic!("{s:?}"),
        }
    }
    assert!(
        sink.count("put", &first) > puts_before,
        "the restore record was put again"
    );
    assert_eq!(sink.inner.objects()[&first], put_by_restore);
    let env = TestEnvelope::new(KEY);
    let mut records: Vec<UploadedRecord> = sink
        .inner
        .objects()
        .iter()
        .filter(|(k, _)| matches!(keys.parse(k), Some(ObjectName::Record { generation, .. }) if generation == g))
        .map(|(k, v)| UploadedRecord::decode(&env.open(k, v).unwrap()).unwrap())
        .collect();
    records.sort_by_key(|u| u.record.epoch);
    let links: Vec<(u64, u64)> = records
        .iter()
        .map(|u| (u.previous, u.record.epoch))
        .collect();
    assert_eq!(links, [(0, 1), (1, 2), (2, 3)]);
    assert_eq!(check_chain(&records), Ok(()));
    let markers: Vec<Marker> = sink
        .inner
        .objects()
        .iter()
        .filter(|(k, _)| matches!(keys.parse(k), Some(ObjectName::Marker { generation, .. }) if generation == g))
        .map(|(k, v)| Marker::decode(&env.open(k, v).unwrap()).unwrap())
        .collect();
    let named: Vec<(u64, u64)> = markers
        .iter()
        .map(|m| (m.sequence, m.summary.epoch))
        .collect();
    assert_eq!(named, [(1, 1), (2, 2), (3, 3)]);
    assert_eq!(
        markers[2].summary,
        Summary::of(records.iter().map(|u| &u.record))
    );
}

/// Q-13746: also while the bucket does not answer, and again for each record added.
#[test]
fn progress_gives_the_size_of_the_record_a_restore_would_write() {
    let mut src = source(ID, 3, false);
    let sink = Arc::new(mem_with(&bucket(&mut src)));
    let fs = MemFs::new();
    restore(&mut restorer(sink.clone(), &fs, PlanMode::Full, KEY)).unwrap();
    let want = || {
        let bytes = fs.read(&Path::new(DIR).join(kvik_files::MANIFEST)).unwrap();
        record_bytes(&Catalogue::replay(image::read(&bytes, &ID).unwrap().records()).unwrap())
    };
    let mut d = attach(sink.clone(), &fs);
    assert_eq!(d.progress().restore_bytes, 0);
    sink.kill_at(Some(0));
    let step = block_on(d.step(Duration::ZERO));
    assert!(matches!(step, Step::Retry { .. }), "{step:?}");
    let before = want();
    assert_eq!(d.progress().restore_bytes, before);
    sink.kill_at(None);
    idle(&mut d);
    drop(d);
    let Opened::Ready(mut app) = Appender::open(&fs, Path::new(DIR), ID, 0).unwrap() else {
        panic!("a corrupt manifest");
    };
    let mut more = src.segments[0].0.clone();
    (more.generation, more.file_id, more.range) = (1, 9, Some(((1, 1), (1, 10))));
    app.append(Body::Sealed(vec![more]), 200).unwrap();
    drop(app);
    let mut d = attach(sink, &fs);
    d.recount();
    assert_eq!(d.progress().restore_bytes, want());
    assert!(want() > before + 100);
}
