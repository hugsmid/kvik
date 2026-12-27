//! A restore whose record is longer than one block writes, uploads and resumes it in parts (`format.md` A.14 `0x25`
//! field 19; `spec.md` §8 Generations, Restore step 1; Q-13743, Q-13745). A small limit stands in for a block's.

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kvik_backup::envelope::Envelope;
use kvik_backup::fake::{DirectPort, MemSink, TestEnvelope, block_on};
use kvik_backup::keys::Keys;
use kvik_backup::marker::{Marker, Summary};
use kvik_backup::plan::{PlanFn, PlanMode, plan};
use kvik_backup::restore::{
    Prepared, RestoreConfig, RestoreDriver, RestoreError, Restorer, local_restore,
};
use kvik_backup::upload::{BackupDriver, Step, UploadConfig, Uploader};
use kvik_backup::uploaded::UploadedRecord;
use kvik_files::appender::{Appender, Opened};
use kvik_files::catalogue::Tier;
use kvik_files::corruption::Corruption;
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::rebuild::{
    Finality, LocalFile, LocalState, Place, Verdict, Verifier, rebuild_manifest,
};
use kvik_files::record::{
    AckedLoss, Acknowledgement, Body, OUTCOME_REBUILT_IN_PLACE, Publish, Record, Restated,
};
use kvik_files::restore::{PartRecord, RestoreRecord, UNFINISHED, whole_restores};
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::fs::{Fs, MemFs, OpenMode};
use kvik_log::manifest::{LossCause, LostRange};
use support::*;

/// Room for one file a part, and for the findings in the first.
const LIMIT: usize = 300;
/// The files of the source, and so the parts.
const N: u64 = 4;

type Objects = BTreeMap<String, Vec<u8>>;
type R = Restorer<Arc<FaultSink>, TestEnvelope>;

/// A restorer with a fixed run of nonces, so that two runs write the same bytes.
fn with(sink: &Arc<FaultSink>, fs: &MemFs, plan: PlanFn, limit: usize, cfg: RestoreConfig) -> R {
    let mut n = 500;
    let nonce = move || {
        n += 1;
        n
    };
    Restorer::new(
        sink.clone(),
        Box::new(|_| TestEnvelope::new(KEY)),
        local(fs),
        plan,
        Box::new(nonce),
        cfg,
    )
    .with_part_limit(limit)
}

fn parts(sink: &Arc<FaultSink>, fs: &MemFs, mode: PlanMode) -> R {
    with(sink, fs, hand_plan, LIMIT, cfg(mode))
}

fn sink(objects: &Objects) -> Arc<FaultSink> {
    Arc::new(FaultSink::new(mem_with(objects)))
}

fn record(epoch: u64) -> String {
    Keys::new(ID).record(1, epoch)
}

fn marker() -> String {
    Keys::new(ID).marker(1, 1)
}

fn files(fs: &MemFs) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    let paths = fs.paths().into_iter();
    paths.map(|p| (p.clone(), fs.read(&p))).collect()
}

/// The source, its bucket, and what a restore in parts into generation 1 leaves in the bucket and the directory.
struct Clean {
    src: Source,
    before: Objects,
    after: Objects,
    fs: MemFs,
    log: Vec<(&'static str, String)>,
    /// Calls the wrapper answered itself, all before the claim.
    unpassed: u64,
}

/// The bucket also holds a file no record names, so that the restore has a finding to record.
fn clean() -> Clean {
    let mut src = source(ID, N, false);
    let mut before = bucket(&mut src);
    let (d, plain) = source(ID, N + 1, false).segments.pop().unwrap();
    let k = Keys::new(ID).file(&d, 0);
    before.insert(k.clone(), TestEnvelope::new(KEY).seal(&k, &plain).unwrap());
    let s = sink(&before);
    let fs = MemFs::new();
    restore(&mut parts(&s, &fs, PlanMode::Full)).unwrap();
    Clean {
        src,
        before,
        after: s.inner.objects(),
        fs,
        log: s.log(),
        unpassed: s.log().len() as u64 - s.inner.ops(),
    }
}

fn opened(objects: &Objects, key: &str) -> Vec<u8> {
    TestEnvelope::new(KEY).open(key, &objects[key]).unwrap()
}

#[test]
fn a_restore_longer_than_a_block_puts_its_parts_in_order_then_its_marker() {
    let c = clean();
    let puts: Vec<&String> = c
        .log
        .iter()
        .filter(|(op, k)| *op == "put" && (k.contains("/manifest/") || *k == marker()))
        .map(|(_, k)| k)
        .collect();
    let mut want: Vec<String> = (1..=N).map(record).collect();
    want.push(marker());
    assert_eq!(puts, want.iter().collect::<Vec<_>>());
    let up: Vec<UploadedRecord> = (1..=N)
        .map(|e| UploadedRecord::decode(&opened(&c.after, &record(e))).unwrap())
        .collect();
    let records: Vec<Record> = up.iter().map(|u| u.record.clone()).collect();
    assert_eq!(
        up.iter()
            .map(|u| (u.previous, u.record.epoch))
            .collect::<Vec<_>>(),
        (1..=N).map(|e| (e - 1, e)).collect::<Vec<_>>()
    );
    assert_eq!(whole_restores(&records), [1].into());
    assert_eq!(
        manifest(&c.fs).0,
        records,
        "the directory's and the bucket's"
    );
    let m = Marker::decode(&opened(&c.after, &marker())).unwrap();
    assert_eq!(m.summary, Summary::of(&records));
    assert_eq!(m.summary.read, Some((1, N)));
    assert_installed(&c.fs, &c.src, &[]);
    // The findings are in part 1 alone.
    let ignorable = |b: &Body| match b {
        Body::Other { fields, .. } => fields.iter().any(|(id, _)| *id >= 0x8000),
        _ => false,
    };
    assert_eq!(
        records
            .iter()
            .map(|r| ignorable(&r.body))
            .collect::<Vec<_>>(),
        [true, false, false, false]
    );
}

/// The number of the bucket operation that puts `key` in a run without a fault.
fn op(c: &Clean, key: &str) -> u64 {
    let at = |(op, k): &(&str, String)| *op == "put" && k == key;
    c.log.iter().position(at).unwrap() as u64 - c.unpassed
}

/// Runs a restore that stops at `op`; what the bucket and the directory then hold.
fn stopped_at(c: &Clean, op: u64) -> (Arc<FaultSink>, MemFs) {
    let s = sink(&c.before);
    s.inner.kill_at(Some(op));
    let fs = MemFs::new();
    let e = block_on(parts(&s, &fs, PlanMode::Full).prepare(100)).unwrap_err();
    assert!(matches!(e, RestoreError::Sink(_)), "{op}: {e:?}");
    s.inner.kill_at(None);
    (s, fs)
}

#[test]
fn a_crash_after_each_part_resumes_in_the_same_directory() {
    let c = clean();
    let (first, last) = (op(&c, &record(1)), op(&c, &marker()));
    for at in first..=last + 1 {
        for (what, crash) in [
            ("restart", MemFs::restart as fn(&MemFs)),
            ("power loss", MemFs::power_loss),
        ] {
            let (s, fs) = stopped_at(&c, at);
            crash(&fs);
            let (p, _) = restore(&mut parts(&s, &fs, PlanMode::Full)).unwrap();
            assert!(p.resumed, "{what} at {at}");
            assert!(s.inner.objects() == c.after, "{what} at {at}: the bucket");
            assert!(files(&fs) == files(&c.fs), "{what} at {at}: the directory");
        }
    }
}

#[test]
fn a_part_or_marker_stored_and_then_reported_as_failed_is_put_again_on_the_next_call() {
    let c = clean();
    for key in (1..=N).map(record).chain([marker()]) {
        let s = sink(&c.before);
        s.set(&key, Some(Fault::StoreThenMismatch));
        let fs = MemFs::new();
        let mut r = parts(&s, &fs, PlanMode::Full);
        block_on(r.prepare(100)).unwrap_err();
        s.set(&key, None);
        assert!(restore(&mut r).unwrap().0.resumed, "{key}");
        assert!(s.inner.objects() == c.after, "{key}");
        assert!(files(&fs) == files(&c.fs), "{key}");
    }
}

fn accepting(mode: PlanMode, unmarked: bool, earlier: bool) -> RestoreConfig {
    RestoreConfig {
        accept_unmarked: unmarked,
        accept_earlier_state: earlier,
        ..cfg(mode)
    }
}

/// `prepare` in a new directory, which holds a manifest exactly when it passes.
fn prepare(s: &Arc<FaultSink>, cfg: RestoreConfig) -> Result<Prepared, RestoreError> {
    let fs = MemFs::new();
    let r = block_on(with(s, &fs, hand_plan, LIMIT, cfg).prepare(100));
    let there = fs
        .read(&Path::new(DIR).join(kvik_files::MANIFEST))
        .is_some();
    assert_eq!(there, r.is_ok());
    r
}

#[test]
fn a_crash_after_each_part_with_the_directory_lost_restores_from_the_generation_below() {
    let c = clean();
    for stored in 0..=N {
        let next = match stored {
            N => marker(),
            k => record(k + 1),
        };
        for unmarked in [false, true] {
            let (s, _) = stopped_at(&c, op(&c, &next));
            assert_eq!(s.inner.objects().contains_key(&record(1)), stored > 0);
            let fs = MemFs::new();
            let cfg = accepting(PlanMode::Full, unmarked, false);
            let r = restore(&mut with(&s, &fs, hand_plan, LIMIT, cfg));
            if stored == N && !unmarked {
                assert!(
                    matches!(r, Err(RestoreError::MarkerMissing { generation: 1 })),
                    "{r:?}"
                );
                continue;
            }
            let (p, _) = r.unwrap();
            assert_eq!(p.record.generation, 2, "{stored} parts");
            assert_eq!(
                p.record.source_generation,
                u32::from(stored == N),
                "{stored} parts"
            );
            assert_installed(&fs, &c.src, &[]);
        }
        // The next restore reads what that one left, and passes over the unfinished run no more than it did.
        let (s, _) = stopped_at(&c, op(&c, &next));
        if stored < N {
            restore(&mut parts(&s, &MemFs::new(), PlanMode::Full)).unwrap();
            let p = prepare(&s, cfg(PlanMode::Full)).unwrap();
            assert_eq!((p.record.generation, p.record.source_generation), (3, 2));
        }
    }
}

#[test]
fn a_part_the_listing_hides_is_a_lagging_listing_and_not_an_unfinished_restore() {
    let c = clean();
    let lagging = |s: &Arc<FaultSink>, unmarked, what: &str| {
        for mode in [PlanMode::Full, PlanMode::Drill] {
            let r = prepare(s, accepting(mode, unmarked, false));
            assert!(
                matches!(r, Err(RestoreError::ListingIncomplete { generation: 1 })),
                "{what}: {r:?}"
            );
        }
    };
    // Every part is there and the marker is not: the listing ends inside the run.
    let mut objects = c.after.clone();
    objects.remove(&marker());
    for from in 1..=N {
        let s = sink(&objects);
        for e in from..=N {
            s.set(&record(e), Some(Fault::Unlisted));
        }
        for unmarked in [false, true] {
            lagging(&s, unmarked, &format!("parts from {from} on hidden"));
        }
    }
    // An unfinished run whose last part is hidden.
    let (s, _) = stopped_at(&c, op(&c, &record(N)));
    s.set(&record(N - 1), Some(Fault::Unlisted));
    lagging(&s, false, "the last part put");
}

/// Reseals `body` as record `epoch` of generation 1.
fn reseal(objects: &mut Objects, epoch: u64, body: Body) {
    reseal_after(objects, epoch - 1, epoch, body);
}

/// [`reseal`] with `previous` as the record before it.
fn reseal_after(objects: &mut Objects, previous: u64, epoch: u64, body: Body) {
    let k = record(epoch);
    let plain = uploaded(previous, &Record::new(epoch, 1, 100, body));
    objects.insert(k.clone(), TestEnvelope::new(KEY).seal(&k, &plain).unwrap());
}

fn body(objects: &Objects, epoch: u64) -> Body {
    let u = UploadedRecord::decode(&opened(objects, &record(epoch))).unwrap();
    u.record.body
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Broken {
    Missing(u64),
    /// This part again in the place of the next one.
    Repeated(u64),
    /// This part of another restore of the generation.
    Mixed(u64),
}

fn broken(c: &Clean, how: Broken) -> Objects {
    let mut o = c.after.clone();
    match how {
        Broken::Missing(e) => {
            o.remove(&record(e));
        }
        Broken::Repeated(e) => {
            let b = body(&o, e);
            reseal(&mut o, e + 1, b);
        }
        Broken::Mixed(e) => {
            let mut p = PartRecord::from_body(&body(&o, e)).unwrap().unwrap();
            p.record.stamp.nonce += 1;
            reseal(&mut o, e, p.to_body());
        }
    }
    o
}

#[test]
fn a_missing_a_repeated_part_and_mixed_stamps_in_the_bucket_are_refused() {
    let c = clean();
    let all = (1..=N)
        .flat_map(|e| [Broken::Missing(e), Broken::Mixed(e)])
        .chain((1..N).map(Broken::Repeated));
    for how in all {
        for marked in [true, false] {
            let mut objects = broken(&c, how);
            if !marked {
                objects.remove(&marker());
            }
            for (unmarked, earlier) in [(false, false), (true, false), (false, true), (true, true)]
            {
                for mode in [PlanMode::Full, PlanMode::Drill] {
                    let s = sink(&objects);
                    let r = prepare(&s, accepting(mode, unmarked, earlier));
                    let what = format!("{how:?} {marked} {unmarked} {earlier}: {r:?}");
                    // The first parts alone, and no marker: a restore that did not finish.
                    if how == Broken::Missing(N) && !marked {
                        assert_eq!(r.unwrap().record.source_generation, 0, "{what}");
                        continue;
                    }
                    let e = r.unwrap_err();
                    let ok = match how {
                        _ if !marked && !unmarked => {
                            matches!(e, RestoreError::MarkerMissing { generation: 1 })
                        }
                        Broken::Missing(N) if earlier => {
                            matches!(&e, RestoreError::Record { key, source }
                                if *key == record(1) && *source == UNFINISHED)
                        }
                        Broken::Missing(N) => {
                            matches!(e, RestoreError::MarkerUnreached { epoch: N, .. })
                        }
                        Broken::Missing(m) => {
                            matches!(e, RestoreError::BrokenChain { previous, .. } if previous == m)
                        }
                        _ => matches!(&e, RestoreError::Record { key, .. } if *key == record(1)),
                    };
                    assert!(ok, "{what}");
                }
            }
        }
    }
}

/// No restore writes such a run, so it is not an unfinished one to pass over.
#[test]
fn first_parts_that_name_another_record_before_them_are_not_an_unfinished_restore() {
    let c = clean();
    let mut objects = c.after.clone();
    objects.remove(&marker());
    objects.remove(&record(N));
    let p = prepare(&sink(&objects), cfg(PlanMode::Full)).unwrap();
    assert_eq!(p.record.source_generation, 0);
    for (epoch, previous) in [(1, 1), (2, 0), (3, 1)] {
        let mut o = objects.clone();
        let b = body(&o, epoch);
        reseal_after(&mut o, previous, epoch, b);
        let r = prepare(&sink(&o), cfg(PlanMode::Full));
        assert!(
            matches!(r, Err(RestoreError::MarkerMissing { generation: 1 })),
            "{epoch} after {previous}: {r:?}"
        );
    }
}

#[test]
fn a_crash_at_each_file_operation_of_the_manifest_write_leaves_all_parts_or_none() {
    let c = clean();
    let (mut none, mut all) = (0, 0);
    for crash in [
        MemFs::restart as fn(&MemFs),
        MemFs::power_loss,
        |fs: &MemFs| fs.power_loss_partial(7),
    ] {
        for n in 0.. {
            let s = sink(&c.before);
            let fs = MemFs::new();
            fs.crash_after(n);
            let r = block_on(parts(&s, &fs, PlanMode::Full).prepare(100));
            if !fs.crashed() {
                r.unwrap();
                break;
            }
            crash(&fs);
            match local_restore(&local(&fs)).unwrap() {
                Some(found) => {
                    all += 1;
                    assert_eq!(found.record.files.len() as u64, N);
                    assert_eq!(manifest(&fs).0.len() as u64, N);
                }
                None => none += 1,
            }
            let (p, _) = restore(&mut parts(&s, &fs, PlanMode::Full)).unwrap();
            assert_eq!(p.record.files.len() as u64, N);
            assert_installed(&fs, &c.src, &[]);
        }
    }
    assert!(none > 3 && all > 3, "{none} {all}");
}

#[test]
fn a_drill_in_parts_uploads_nothing_and_resumes() {
    let mut src = source(ID, N, false);
    let before = bucket(&mut src);
    let s = sink(&before);
    let fs = MemFs::new();
    let mut r = parts(&s, &fs, PlanMode::Drill);
    let first = block_on(r.prepare(100)).unwrap();
    assert!(first.record.drill && !first.resumed);
    assert_eq!(manifest(&fs).0.len() as u64, N);
    block_on(r.step(Duration::ZERO));
    drop(r);
    fs.power_loss();
    let (p, o) = restore(&mut parts(&s, &fs, PlanMode::Drill)).unwrap();
    assert!(p.resumed);
    assert_eq!((p.record, p.findings), (first.record, first.findings));
    assert_eq!(o.installed.len() as u64, N - 1);
    assert_installed(&fs, &src, &[]);
    assert!(s.log().iter().all(|(op, _)| *op != "put"));
    assert!(s.inner.objects() == before);
}

#[test]
fn the_record_looked_at_before_the_claim_is_not_fetched_twice() {
    let c = clean();
    let mut unmarked = c.after.clone();
    unmarked.remove(&marker());
    unmarked.remove(&record(N));
    for (objects, source) in [(&c.after, 1), (&unmarked, 0)] {
        let s = sink(objects);
        let p = prepare(&s, cfg(PlanMode::Full)).unwrap();
        assert_eq!(p.record.source_generation, source);
        let log = s.log();
        let at = |op: &str, k: &str| log.iter().position(|(o, x)| *o == op && x == k).unwrap();
        assert!(at("get", &record(1)) < at("put", &Keys::new(ID).claim(2)));
        assert_eq!(s.count("get", &record(1)), 1, "source {source}");
    }
    // A retry has its claim and does not look; the copy of the first call is not kept for it.
    let s = sink(&c.after);
    s.set(&record(2), Some(Fault::SlowGet(1)));
    let fs = MemFs::new();
    let mut r = parts(&s, &fs, PlanMode::Full);
    block_on(r.prepare(100)).unwrap_err();
    block_on(r.prepare(100)).unwrap();
    assert_eq!(s.count("get", &record(1)), 2);
}

#[test]
fn a_record_one_block_holds_is_written_as_one_without_a_part_number() {
    let mut src = source(ID, N, false);
    let s = Arc::new(FaultSink::new(MemSink::new()));
    upload(&*s, &mut src);
    use_copies(&src);
    let fs = MemFs::new();
    restore(&mut restorer(s.clone(), &fs, PlanMode::Full, KEY)).unwrap();
    let (records, _) = manifest(&fs);
    assert_eq!(records.len(), 1);
    assert_eq!(
        PartRecord::from_body(&records[0].body)
            .unwrap()
            .unwrap()
            .part,
        None
    );
}

fn loss(file_id: u64, first: u64, last: u64, positions: Option<u64>) -> LostRange {
    LostRange {
        positions,
        identity: (0, first),
        first: (0, first),
        last: (0, last),
        file_id,
        offset: 64,
        length: 32,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    }
}

/// A bucket of generation 0 with something of each kind a restore record carries: six segments, the second rebuilt in
/// place, the fifth without a copy, so that the sixth is set aside; a loss inside the third and a compacted file's,
/// both acknowledged.
fn eventful() -> (Source, Objects) {
    let mut src = source(ID, 6, false);
    let m = MemSink::new();
    upload_files(&m, &mut src);
    let mut objects = m.objects();
    let keys = Keys::new(ID);
    let copied = |d: &FileDescription, copy: DeepCopy| {
        CopyVerified {
            file: d.clone(),
            tier: Tier::Deep,
            copy,
        }
        .to_body()
    };
    let mut bodies = vec![
        Body::Empty,
        Body::Sealed(src.segments.iter().map(|(d, _)| d.clone()).collect()),
    ];
    for (d, _) in &src.segments {
        if d.file_id == 5 {
            objects.remove(&keys.file(d, 0)).unwrap();
        } else {
            bodies.push(copied(d, src.copies[&d.file_ref()].clone()));
        }
    }
    let (d, plain) = &mut src.segments[1];
    plain.iter_mut().for_each(|b| *b ^= 0x5a);
    d.hash = sha256(plain);
    let k = keys.file(d, 1);
    let object = TestEnvelope::new(KEY).seal(&k, plain).unwrap();
    let copy = DeepCopy {
        size: object.len() as u64,
        sha256: sha256(&object),
        restatement: 1,
    };
    objects.insert(k, object);
    bodies.push(Body::Acknowledgement(Acknowledgement {
        outcome: Some(OUTCOME_REBUILT_IN_PLACE),
        restated: Some(Restated {
            restatement: 1,
            description: d.clone(),
        }),
        ..Acknowledgement::default()
    }));
    bodies.push(copied(d, copy));
    bodies.push(Body::Publish(Publish {
        published: vec![FileDescription {
            kind: kind::COMPACTED,
            class: FileClass::Current,
            file_id: 7,
            inputs: vec![src.segments[0].0.file_ref()],
            ..src.segments[0].0.clone()
        }],
        ..Publish::default()
    }));
    let losses = [loss(3, 22, 24, None), loss(7, 1, 10, Some(10))];
    for l in &losses {
        bodies.push(Body::LostRange(l.clone()));
        let finding = Corruption::File {
            file: FileRef {
                kind: kind::COMPACTED,
                file_id: l.file_id,
            },
            epoch: 0,
        };
        bodies.push(Body::Acknowledgement(Acknowledgement {
            losses: vec![AckedLoss {
                identity: l.identity,
                first: l.first,
                last: l.last,
            }],
            seen: l.positions.map(|_| finding).into_iter().collect(),
            ..Acknowledgement::default()
        }));
    }
    let m = mem_with(&objects);
    let records: Vec<Record> = (1..)
        .zip(bodies)
        .map(|(e, b)| Record::new(e, 0, 10, b))
        .collect();
    for r in &records {
        put_record(&m, ID, r.epoch - 1, r);
    }
    put_marker(&m, ID, 0, 1, Summary::of(&records));
    src.segments.remove(4);
    (src, m.objects())
}

/// The store in `fs` seals `n` segments more in `generation` from sequence `from` on; what they hold.
fn seal_more(fs: &MemFs, app: &mut Appender, generation: u32, n: u64) -> Source {
    let mut more = source([generation as u8; 16], n, false);
    for (d, plain) in &mut more.segments {
        d.generation = generation;
        d.file_id += 20;
        d.range = d.range.map(|(a, b)| ((generation, a.1), (generation, b.1)));
        let f = fs.open(&segment_path(d), OpenMode::CreateNew).unwrap();
        f.write_at(plain, 0).unwrap();
        f.sync_all().unwrap();
        app.append(Body::Sealed(vec![d.clone()]), 200).unwrap();
    }
    more
}

fn appender(fs: &MemFs) -> Appender {
    match Appender::open(fs, Path::new(DIR), ID, 0).unwrap() {
        Opened::Ready(a) => *a,
        Opened::Corrupt(_) => panic!("a corrupt manifest"),
    }
}

fn back_up(s: &Arc<FaultSink>, fs: &MemFs, app: Appender) {
    let mut d = Uploader::new(
        s.clone(),
        TestEnvelope::new(KEY),
        Keys::new(ID),
        local(fs),
        DirectPort::new(app, local(fs), ID, 200),
        UploadConfig {
            max_object: 1 << 30,
            retry_first: Duration::from_secs(1),
            retry_max: Duration::from_secs(60),
        },
    );
    for _ in 0..200 {
        match block_on(d.step(Duration::ZERO)) {
            Step::Progress => {}
            Step::Idle => return,
            s => panic!("{s:?}"),
        }
    }
    panic!("not idle");
}

/// A restore of the bucket with the record's limit at `limit`; the directory, the record and how many records hold it.
fn restored(s: &Arc<FaultSink>, limit: usize) -> (MemFs, RestoreRecord, usize) {
    let fs = MemFs::new();
    let (p, _) = restore(&mut with(s, &fs, plan, limit, cfg(PlanMode::Full))).unwrap();
    let n = manifest(&fs).0.len();
    assert_eq!(
        local_restore(&local(&fs)).unwrap().unwrap().record,
        p.record
    );
    (fs, p.record, n)
}

/// What [`restored`] finds twice over with segments sealed and uploaded between, `rebuilt` with the manifest rebuilt
/// before that upload.
fn twice(limit: usize, rebuilt: bool) -> (Vec<RestoreRecord>, Vec<usize>, MemFs, Vec<Source>) {
    let (src, objects) = eventful();
    let s = sink(&objects);
    let (fs, first, n1) = restored(&s, limit);
    let mut app = appender(&fs);
    let more = seal_more(&fs, &mut app, 1, 3);
    if rebuilt {
        drop(app);
        app = rebuild(&fs, &[&src, &more]);
    }
    back_up(&s, &fs, app);
    let (fs, second, n2) = restored(&s, limit);
    (vec![first, second], vec![n1, n2], fs, vec![src, more])
}

struct AllVerify;

impl Verifier for AllVerify {
    fn verify(&self, _: &[&LocalFile], _: &[&LocalFile]) -> Verdict {
        Verdict::Holds
    }
}

fn rebuild(fs: &MemFs, held: &[&Source]) -> Appender {
    let files: Vec<LocalFile> = held
        .iter()
        .flat_map(|s| &s.segments)
        .map(|(d, _)| LocalFile {
            description: d.clone(),
            place: Place::Hot,
            verified: true,
            layout: None,
        })
        .collect();
    let state = LocalState {
        files: &files,
        losses: &[],
        lease_epoch: 0,
        mark_file_id: 0,
    };
    let dir = Path::new(DIR);
    let (app, _) = rebuild_manifest(fs, dir, ID, state, &AllVerify, Finality::Final, 300).unwrap();
    app
}

fn check_twice(rebuilt: bool) {
    let (records, n, fs, held) = twice(LIMIT, rebuilt);
    let (whole, one, whole_fs, _) = twice(1 << 20, rebuilt);
    assert_eq!(one, [1, 1]);
    assert!(n[0] > 5 && n[1] > 8, "{n:?}");
    assert_eq!(records, whole);
    let installed = |fs: &MemFs| {
        let mut f = files(fs);
        f.retain(|(p, _)| !p.ends_with(kvik_files::MANIFEST));
        f
    };
    assert!(installed(&fs) == installed(&whole_fs));
    for src in &held {
        assert_installed(&fs, src, &[]);
    }
    let [a, b] = &records[..] else { unreachable!() };
    assert_eq!((a.generation, a.restored_end), (1, (0, 40)));
    assert_eq!((b.generation, b.source_generation), (2, 1));
    assert_eq!(b.restored_end, (1, 30));
    assert_eq!(
        b.carried_ends,
        a.set_aside().ends(),
        "the sixth stays aside"
    );
    for r in [a, b] {
        assert_eq!((r.losses.len(), r.file_losses.len()), (1, 1));
        assert_eq!((r.acknowledgements.len(), r.file_loss_acks.len()), (2, 1));
        let restated: Vec<u64> = r
            .files
            .iter()
            .filter(|f| f.copy.restatement == 1)
            .map(|f| f.description.file_id)
            .collect();
        assert_eq!(restated, [2]);
    }
}

#[test]
fn a_restore_of_a_restored_store_in_parts_carries_on() {
    check_twice(false);
}

#[test]
fn a_store_rebuilt_after_a_restore_in_parts_restores_again() {
    check_twice(true);
}
