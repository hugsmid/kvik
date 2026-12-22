//! Records true of the attached bucket (backup design A1.2 to A1.4): a fresh copy-verified record goes up only once
//! its object was seen in this bucket (I-11); a directory and a bucket that describe two histories stop at cursor
//! open and stay stopped (I-12); `marked_through` moves only after a claims read that followed its marker (I-13).

mod support;
mod upload_support;

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use kvik_backup::envelope::Envelope;
use kvik_backup::fake::{DirectPort, TestEnvelope, block_on};
use kvik_backup::keys::{Keys, ObjectName};
use kvik_backup::marker::Marker;
use kvik_backup::plan::PlanMode;
use kvik_backup::upload::{BackupDriver, Step, UploadError, Uploader};
use kvik_files::appender::{Appender, Opened};
use kvik_files::catalogue::Tier;
use kvik_files::image;
use kvik_files::record::{Body, Record};
use kvik_files::tier::CopyVerified;
use kvik_log::fs::{Fs, MemFs, OpenMode};
use kvik_log::name::SegmentName;
use kvik_sink_api::{BackupSink, ListPage, SinkFuture, Stored, VerifyError};
use proptest::prelude::*;
use upload_support::*;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Op {
    Put(String),
    Stat { key: String, reported: bool },
    Get(String),
    List(String),
}

/// A sink over the harness's that logs every call, from call `claim_at` on holds a claim of generation 1, and leaves
/// the keys in `hidden` out of its listings.
#[derive(Clone)]
struct Spy {
    inner: RecSink,
    ops: Arc<Mutex<Vec<Op>>>,
    claim_at: Option<usize>,
    hidden: BTreeSet<String>,
}

impl Spy {
    fn before(&self) {
        let n = lock(&self.ops).len();
        if self.claim_at == Some(n) {
            let claim = support::sealed_claim(ID, KEY, 1, 5);
            self.inner.mem.set(&Keys::new(ID).claim(1), &claim);
        }
    }

    fn log(&self, op: Op) {
        lock(&self.ops).push(op);
    }
}

impl BackupSink for Spy {
    fn put<'a>(&'a self, key: &'a str, bytes: Arc<[u8]>, sha: [u8; 32]) -> SinkFuture<'a, Stored> {
        self.before();
        Box::pin(async move {
            let r = self.inner.put(key, bytes, sha).await;
            self.log(Op::Put(key.into()));
            r
        })
    }

    fn stat<'a>(&'a self, key: &'a str) -> SinkFuture<'a, Option<Stored>> {
        self.before();
        Box::pin(async move {
            let r = self.inner.stat(key).await;
            let reported = matches!(r, Ok(Some(_)));
            self.log(Op::Stat {
                key: key.into(),
                reported,
            });
            r
        })
    }

    fn get<'a>(&'a self, key: &'a str, range: Option<Range<u64>>) -> SinkFuture<'a, Vec<u8>> {
        self.before();
        Box::pin(async move {
            let r = self.inner.get(key, range).await;
            self.log(Op::Get(key.into()));
            r
        })
    }

    fn list<'a>(
        &'a self,
        prefix: &'a str,
        start_after: Option<&'a str>,
    ) -> SinkFuture<'a, ListPage> {
        self.before();
        Box::pin(async move {
            let r = self.inner.list(prefix, start_after).await.map(|p| {
                let keys = p.keys.into_iter().filter(|k| !self.hidden.contains(k));
                ListPage::new(keys.collect(), p.more)
            });
            self.log(Op::List(prefix.into()));
            r
        })
    }
}

type SpyDriver = Uploader<Spy, TestEnvelope, Port>;

fn idle<D: BackupDriver>(d: &mut D) {
    let s = run(d, &mut Duration::default(), 10_000);
    assert!(matches!(s, Step::Idle), "{s:?}");
}

fn spy(h: &Harness, claim_at: Option<usize>) -> (SpyDriver, Arc<Mutex<Vec<Op>>>) {
    spy_hiding(h, claim_at, BTreeSet::new())
}

fn spy_hiding(
    h: &Harness,
    claim_at: Option<usize>,
    hidden: BTreeSet<String>,
) -> (SpyDriver, Arc<Mutex<Vec<Op>>>) {
    let ops = Arc::new(Mutex::new(Vec::new()));
    let sink = Spy {
        inner: h.sink.clone(),
        ops: ops.clone(),
        claim_at,
        hidden,
    };
    let d = Uploader::new(
        sink,
        TestEnvelope::new(KEY),
        Keys::new(ID),
        h.local(),
        h.port(),
        cfg(),
    );
    (d, ops)
}

const SEGMENTS: [usize; 4] = [10, 70_000, 3, 500];

fn sealed() -> Harness {
    let mut h = Harness::new();
    for len in SEGMENTS {
        h.seal(len);
    }
    h
}

fn uploaded() -> Harness {
    let h = sealed();
    run_idle(&mut h.driver(), &mut Duration::default());
    h
}

fn record_epochs(objects: &BTreeMap<String, Vec<u8>>) -> Vec<u64> {
    let keys = Keys::new(ID);
    objects
        .keys()
        .filter_map(|k| match keys.parse(k) {
            Some(ObjectName::Record { epoch, .. }) => Some(epoch),
            _ => None,
        })
        .collect()
}

fn top(objects: &BTreeMap<String, Vec<u8>>) -> u64 {
    record_epochs(objects).into_iter().max().unwrap_or(0)
}

fn last_epoch(manifest: &[u8]) -> u64 {
    image::read(manifest, &ID)
        .unwrap()
        .records()
        .last()
        .map_or(0, |r| r.epoch)
}

/// One upload run over `sealed()`, stepped once at a time: the bucket after each record `put` (before its marker),
/// the manifest after each step, and the bucket at the end.
struct History {
    copies: Vec<BTreeMap<String, Vec<u8>>>,
    manifests: Vec<Vec<u8>>,
    end: BTreeMap<String, Vec<u8>>,
    segments: Vec<(kvik_files::desc::FileDescription, Vec<u8>)>,
}

fn history() -> &'static History {
    static H: OnceLock<History> = OnceLock::new();
    H.get_or_init(|| {
        let h = sealed();
        let manifest = || h.fs.read(&h.dir.join("MANIFEST")).unwrap();
        let mut d = h.driver();
        let mut copies = vec![h.sink.mem.objects()];
        let mut manifests = vec![manifest()];
        for _ in 0..10_000 {
            let s = block_on(d.step(Duration::ZERO));
            let objects = h.sink.mem.objects();
            if record_epochs(&objects).len() > record_epochs(copies.last().unwrap()).len() {
                copies.push(objects.clone());
            }
            if manifests.last() != Some(&manifest()) {
                manifests.push(manifest());
            }
            match s {
                Step::Progress => {}
                Step::Idle => break,
                s => panic!("{s:?}"),
            }
        }
        History {
            copies,
            manifests,
            end: h.sink.mem.objects(),
            segments: h.segments.clone(),
        }
    })
}

fn set_bucket(h: &Harness, objects: &BTreeMap<String, Vec<u8>>) {
    for k in h.sink.mem.objects().keys() {
        if !objects.contains_key(k) {
            h.sink.mem.remove(k);
        }
    }
    for (k, v) in objects {
        h.sink.mem.set(k, v);
    }
}

fn write_synced(fs: &MemFs, path: &Path, bytes: &[u8]) {
    let f = fs.open(path, OpenMode::CreateNew).unwrap();
    f.write_at(bytes, 0).unwrap();
    f.sync_all().unwrap();
    drop(f);
    fs.sync_dir(path.parent().unwrap()).unwrap();
}

/// The store's directory put back to `manifest`, then given `more` records written later.
fn put_back(manifest: &[u8], more: u64) -> Harness {
    put_back_leased(manifest, more, 0)
}

/// `put_back` with the store's leases naming `lease`: the appender continues above it (`format.md` A.14).
fn put_back_leased(manifest: &[u8], more: u64, lease: u64) -> Harness {
    let fs = MemFs::new();
    let dir = Path::new("store").to_path_buf();
    write_synced(&fs, &dir.join("MANIFEST"), manifest);
    write_synced(&fs, &dir.join("STORE"), STORE_BYTES);
    for (d, bytes) in &history().segments {
        let name = SegmentName {
            generation: d.generation,
            file_id: d.file_id,
            sealed: true,
        };
        write_synced(&fs, &dir.join("log").join(name.to_string()), bytes);
    }
    let Opened::Ready(mut app) = Appender::open(&fs, &dir, ID, lease).unwrap() else {
        panic!("a corrupt manifest");
    };
    for i in 0..more {
        app.append(Body::Empty, T0 + 1 + i as i64).unwrap();
    }
    let h = Harness::with(fs, dir, Arc::new(Mutex::new(*app)));
    set_bucket(&h, &history().end);
    h
}

/// The first step over a diverged pair fails at once, puts nothing and leaves the figure at 0; later steps call
/// nothing (Q-10411). Returns the epoch reported.
fn assert_diverged(h: &Harness) -> u64 {
    assert_diverged_hiding(h, BTreeSet::new())
}

fn assert_diverged_hiding(h: &Harness, hidden: BTreeSet<String>) -> u64 {
    let (mut d, ops) = spy_hiding(h, None, hidden);
    let s = block_on(d.step(Duration::ZERO));
    let Step::Failed(UploadError::Diverged { epoch }) = s else {
        panic!("{s:?}");
    };
    assert!(
        !lock(&ops).iter().any(|o| matches!(o, Op::Put(_))),
        "{:?}",
        lock(&ops)
    );
    assert_eq!(d.progress().marked_through, 0);
    let calls = lock(&ops).len();
    for _ in 0..3 {
        let s = block_on(d.step(Duration::from_secs(3_600)));
        assert!(
            matches!(s, Step::Failed(UploadError::Diverged { epoch: e }) if e == epoch),
            "{s:?}"
        );
    }
    assert_eq!(lock(&ops).len(), calls, "a bucket call after Diverged");
    epoch
}

fn fresh_copy(r: &Record) -> Option<CopyVerified> {
    match CopyVerified::from_body(&r.body) {
        Some(Ok(c)) if r.old_epoch.is_none() && c.tier == Tier::Deep => Some(c),
        _ => None,
    }
}

#[test]
fn attached_to_a_copy_of_its_bucket_from_any_record_boundary_no_copy_record_goes_up_without_its_object()
 {
    let hist = history();
    assert!(hist.copies.len() > 5);
    let keys = Keys::new(ID);
    let mut stalled = 0;
    for copy in &hist.copies {
        let h = uploaded();
        set_bucket(&h, copy);
        let copy_top = top(copy);
        let lacking = h
            .records()
            .iter()
            .filter(|r| r.epoch > copy_top)
            .find_map(|r| {
                fresh_copy(r)
                    .filter(|c| !copy.contains_key(&keys.file(&c.file, 0)))
                    .map(|c| (r.epoch, keys.file(&c.file, 0)))
            });
        let mut d = h.driver();
        let s = run(&mut d, &mut Duration::default(), 10_000);
        let marked = d.progress().marked_through;
        match lacking {
            Some((epoch, key)) => {
                stalled += 1;
                assert!(
                    matches!(&s, Step::Failed(UploadError::Verify(VerifyError::Reported { key: k, reported: None, .. })) if *k == key),
                    "{s:?}"
                );
                assert!(
                    record_epochs(&h.sink.mem.objects())
                        .iter()
                        .all(|e| *e < epoch),
                    "a record at or above {epoch} went up"
                );
                assert!(marked < epoch, "{marked} >= {epoch}");
            }
            None => {
                assert!(matches!(s, Step::Idle), "{s:?}");
                assert_eq!(marked, top(&h.sink.mem.objects()));
                h.check_done();
            }
        }
    }
    assert!(stalled > 0, "no copy lacked an object");
}

#[test]
fn a_copy_record_left_pending_by_a_kill_costs_one_stat_of_its_object_and_no_put() {
    let h = sealed();
    let keys = Keys::new(ID);
    let mut d = h.driver();
    let copied = loop {
        assert!(matches!(block_on(d.step(Duration::ZERO)), Step::Progress));
        if let Some(c) = h.records().iter().find_map(fresh_copy) {
            break c;
        }
    };
    drop(d);
    h.reopen();
    let key = keys.file(&copied.file, 0);
    let puts = h.puts_of(&key);
    let (mut d, ops) = spy(&h, None);
    idle(&mut d);
    let ops = lock(&ops).clone();
    let stats = ops
        .iter()
        .filter(|o| matches!(o, Op::Stat { key: k, .. } if *k == key))
        .count();
    assert_eq!(stats, 1, "{ops:?}");
    assert_eq!(h.puts_of(&key), puts);
    h.check_done();
}

#[test]
fn a_copy_record_left_pending_whose_object_the_bucket_reports_with_other_content_stalls_below_it() {
    let h = sealed();
    let keys = Keys::new(ID);
    let mut d = h.driver();
    let (epoch, copied) = loop {
        assert!(matches!(block_on(d.step(Duration::ZERO)), Step::Progress));
        let found = h
            .records()
            .iter()
            .find_map(|r| fresh_copy(r).map(|c| (r.epoch, c)));
        if let Some(found) = found {
            break found;
        }
    };
    drop(d);
    h.reopen();
    let key = keys.file(&copied.file, 0);
    h.sink.mem.set(&key, b"other content");
    let mut d = h.driver();
    let s = run(&mut d, &mut Duration::default(), 10_000);
    assert!(
        matches!(&s, Step::Failed(UploadError::Verify(VerifyError::Reported { key: k, reported: Some(_), .. })) if *k == key),
        "{s:?}"
    );
    let bucket = record_epochs(&h.sink.mem.objects());
    assert!(bucket.iter().all(|e| *e < epoch), "{bucket:?} at {epoch}");
    assert!(d.progress().marked_through < epoch);
}

#[test]
fn a_file_this_process_uploaded_is_not_asked_for_again_before_its_copy_record() {
    let h = sealed();
    let keys = Keys::new(ID);
    let (mut d, ops) = spy(&h, None);
    idle(&mut d);
    let ops = lock(&ops).clone();
    for (desc, _) in &h.segments {
        let key = keys.file(desc, 0);
        let stats = ops
            .iter()
            .filter(|o| matches!(o, Op::Stat { key: k, .. } if *k == key))
            .count();
        assert_eq!(stats, 1, "{key}: the verify after its put only");
    }
    h.check_done();
}

#[test]
fn a_directory_put_back_below_the_buckets_records_is_diverged_at_the_buckets_top() {
    let hist = history();
    let u = top(&hist.end);
    let m = hist
        .manifests
        .iter()
        .rfind(|m| last_epoch(m) + 1 < u)
        .unwrap();
    assert_eq!(assert_diverged(&put_back(m, 0)), u);
}

#[test]
fn a_directory_put_back_below_records_the_listing_hides_is_diverged_at_the_top_the_marker_read_finds()
 {
    let hist = history();
    let u = top(&hist.end);
    let m = hist
        .manifests
        .iter()
        .rfind(|m| last_epoch(m) + 2 <= u)
        .unwrap();
    let k = last_epoch(m);
    let h = put_back(m, 0);
    let mut bucket = hist.end.clone();
    for (key, e) in marker_epochs(&hist.end) {
        if e > k {
            bucket.remove(&key);
        }
    }
    set_bucket(&h, &bucket);
    let keys = Keys::new(ID);
    let hidden: BTreeSet<String> = bucket
        .keys()
        .filter(
            |key| matches!(keys.parse(key), Some(ObjectName::Record { epoch, .. }) if epoch > k),
        )
        .cloned()
        .collect();
    assert_eq!(hidden.len() as u64, u - k);
    assert_eq!(assert_diverged_hiding(&h, hidden), u);
}

#[test]
fn a_directory_put_back_to_the_marker_and_written_under_a_lease_is_diverged_at_the_first_record_above_it()
 {
    let hist = history();
    let u = top(&hist.end);
    let m = hist
        .manifests
        .iter()
        .rfind(|m| last_epoch(m) + 2 <= u)
        .unwrap();
    let k = last_epoch(m);
    let h = put_back_leased(m, 3, u);
    let mut bucket = hist.end.clone();
    for (key, e) in marker_epochs(&hist.end) {
        if e > k {
            bucket.remove(&key);
        }
    }
    set_bucket(&h, &bucket);
    assert_eq!(assert_diverged(&h), k + 1);
}

#[test]
fn a_copy_record_the_bucket_held_at_open_that_the_listing_hides_is_not_asked_for() {
    let h = uploaded();
    let keys = Keys::new(ID);
    let objects = h.sink.mem.objects();
    let u = top(&objects);
    let (c, key) = h
        .records()
        .iter()
        .rev()
        .find_map(|r| fresh_copy(r).map(|c| (r.epoch, keys.file(&c.file, 0))))
        .unwrap();
    assert!(u - c < 8, "{c} of {u}");
    let hidden: BTreeSet<String> = objects
        .keys()
        .filter(|k| matches!(keys.parse(k), Some(ObjectName::Record { epoch, .. }) if epoch >= c))
        .cloned()
        .collect();
    let (mut d, ops) = spy_hiding(&h, None, hidden);
    idle(&mut d);
    let ops = lock(&ops).clone();
    assert!(
        !ops.iter()
            .any(|o| matches!(o, Op::Stat { key: k, .. } if *k == key)),
        "{ops:?}"
    );
    h.check_done();
}

#[test]
fn a_directory_put_back_and_written_past_the_buckets_marker_is_diverged_at_the_marked_record() {
    let hist = history();
    let u = top(&hist.end);
    let m = hist
        .manifests
        .iter()
        .rfind(|m| last_epoch(m) + 1 < u)
        .unwrap();
    let more = u + 1 - last_epoch(m);
    assert_eq!(assert_diverged(&put_back(m, more)), u);
}

#[test]
fn a_directory_put_back_below_the_marker_and_written_under_a_lease_at_the_buckets_top_is_diverged_at_the_marked_record()
 {
    let hist = history();
    let u = top(&hist.end);
    let m = hist
        .manifests
        .iter()
        .rfind(|m| last_epoch(m) + 1 < u)
        .unwrap();
    let h = put_back_leased(m, 3, u);
    let local: Vec<u64> = h.records().iter().map(|r| r.epoch).collect();
    assert!(
        !local.contains(&u) && local.iter().any(|e| *e > u),
        "{local:?}"
    );
    assert_eq!(assert_diverged(&h), u);
}

#[test]
fn a_directory_put_back_and_rewritten_above_an_unmarked_record_is_diverged_at_that_record() {
    let hist = history();
    let (copy, m) = hist
        .copies
        .iter()
        .filter(|c| top(c) >= 2)
        .find_map(|c| {
            hist.manifests
                .iter()
                .find(|m| last_epoch(m) + 1 == top(c))
                .map(|m| (c, m))
        })
        .expect("a record boundary with the manifest one record below it");
    let e = top(copy);
    let h = put_back(m, 2);
    set_bucket(&h, copy);
    assert_eq!(assert_diverged(&h), e);
}

#[test]
fn a_restored_store_finds_its_own_claim_also_an_unsealed_one_and_without_it_is_diverged() {
    for (with_claim, sealed) in [(true, true), (true, false), (false, true)] {
        let mut src = support::source(support::ID, 2, false);
        let sink = Arc::new(support::FaultSink::new(support::mem_with(
            &support::bucket(&mut src),
        )));
        let fs = MemFs::new();
        let (p, _) = support::restore(&mut support::restorer(
            sink.clone(),
            &fs,
            PlanMode::Full,
            support::KEY,
        ))
        .unwrap();
        let g = p.record.generation;
        assert!(g >= 1);
        let keys = Keys::new(support::ID);
        if !with_claim {
            sink.inner.remove(&keys.claim(g));
        } else if !sealed {
            // As a restore put it before claims were sealed.
            let claim = support::claim_in(&sink.inner.objects(), support::ID, support::KEY, g);
            sink.inner.set(&keys.claim(g), &claim.encode());
        }
        let Opened::Ready(mut app) =
            Appender::open(&fs, Path::new(support::DIR), support::ID, 0).unwrap()
        else {
            panic!("a corrupt restored manifest");
        };
        app.append(Body::Empty, 200).unwrap();
        app.append(Body::Empty, 200).unwrap();
        let mut d = Uploader::new(
            sink.clone(),
            TestEnvelope::new(support::KEY),
            keys.clone(),
            support::local(&fs),
            DirectPort::new(*app, support::local(&fs), support::ID, 200),
            cfg(),
        );
        let s = run(&mut d, &mut Duration::default(), 1_000);
        if with_claim {
            assert!(matches!(s, Step::Idle), "{s:?}");
            assert!(d.progress().marked_through >= 2);
        } else {
            assert!(
                matches!(s, Step::Failed(UploadError::Diverged { epoch: 0 })),
                "{s:?}"
            );
            assert_eq!(d.progress().marked_through, 0);
            let calls = sink.log().len();
            for _ in 0..3 {
                assert!(matches!(
                    block_on(d.step(Duration::ZERO)),
                    Step::Failed(UploadError::Diverged { epoch: 0 })
                ));
            }
            assert_eq!(sink.log().len(), calls, "a bucket call after Diverged");
        }
    }
}

/// The epoch each marker put names, by its key.
fn marker_epochs(objects: &BTreeMap<String, Vec<u8>>) -> BTreeMap<String, u64> {
    let keys = Keys::new(ID);
    let env = TestEnvelope::new(KEY);
    objects
        .iter()
        .filter(|(k, _)| matches!(keys.parse(k), Some(ObjectName::Marker { .. })))
        .map(|(k, v)| {
            let m = Marker::decode(&env.open(k, v).unwrap()).unwrap();
            (k.clone(), m.summary.epoch)
        })
        .collect()
}

#[test]
fn with_a_claim_at_any_sink_call_the_marked_figure_moves_only_after_a_claims_read_that_followed_its_marker()
 {
    let clean = {
        let h = sealed();
        let (mut d, ops) = spy(&h, None);
        idle(&mut d);
        assert_eq!(d.progress().marked_through, top(&h.sink.mem.objects()));
        lock(&ops).len()
    };
    let claim = Keys::new(ID).claim(1);
    for k in 0..=clean {
        let h = sealed();
        let (mut d, ops) = spy(&h, Some(k));
        let mut end = None;
        for _ in 0..10_000 {
            let before = d.progress().marked_through;
            let s = block_on(d.step(Duration::ZERO));
            let after = d.progress().marked_through;
            if after != before {
                let markers = marker_epochs(&h.sink.mem.objects());
                let ops = lock(&ops);
                let put = ops
                    .iter()
                    .position(|o| matches!(o, Op::Put(key) if markers.get(key) == Some(&after)))
                    .unwrap_or_else(|| panic!("no marker names {after}"));
                assert!(
                    ops[put..].iter().any(|o| *o
                        == Op::Stat {
                            key: claim.clone(),
                            reported: false
                        }),
                    "claim at {k}: {after} published without a claims read after its marker"
                );
            }
            match s {
                Step::Progress => {}
                Step::Failed(UploadError::Superseded { by: 1 }) => {
                    end = Some(true);
                    break;
                }
                Step::Idle => {
                    end = Some(false);
                    break;
                }
                s => panic!("claim at {k}: {s:?}"),
            }
        }
        assert_eq!(end, Some(k < clean), "claim at {k}");
    }
}

fn arb_put_back() -> impl Strategy<Value = (usize, u64)> {
    let hist = history();
    let u = top(&hist.end);
    let below: Vec<usize> = (0..hist.manifests.len())
        .filter(|i| last_epoch(&hist.manifests[*i]) < u)
        .collect();
    (proptest::sample::select(below), 0..=u + 3)
}

proptest! {
    #[test]
    fn i12_a_directory_put_back_to_any_record_boundary_below_the_bucket_is_diverged((i, more) in arb_put_back()) {
        let h = put_back(&history().manifests[i], more);
        assert_diverged(&h);
    }

    #[test]
    fn i12_a_manifest_that_extends_the_buckets_records_never_diverges(
        cut in 0usize..40,
        rebuild in any::<bool>(),
        extra in 0usize..3,
    ) {
        let mut h = sealed();
        let mut d = h.driver();
        for _ in 0..cut {
            if !matches!(block_on(d.step(Duration::ZERO)), Step::Progress) {
                break;
            }
        }
        drop(d);
        h.close();
        if rebuild {
            h.set_app(rebuild_final(&h));
        } else {
            h.reopen();
        }
        for i in 0..extra {
            h.seal(7 + i);
        }
        let mut d = h.driver();
        let s = run(&mut d, &mut Duration::default(), 10_000);
        prop_assert!(matches!(s, Step::Idle), "{:?}", s);
        h.check_done();
    }
}
