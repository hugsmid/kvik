//! The scheduled check of the bucket in a running store (`spec.md` §8 Self-repair; Q-10257).

use std::collections::BTreeSet;
use std::ops::Range;

use kvik_backup::fake::SinkFault;
use kvik_files::desc::FileDescription;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason as Found};
use kvik_files::record::{Body, Record};
use kvik_files::tier::CopyVerified;
use kvik_model::engine::{Config, FileClass, FileId, Model};
use kvik_model::types::{HOUR, SECOND};

use super::*;
use crate::durable::repair::copy::{Attachment, CopyAnswer, CopyOracle, Oracle};
use crate::health::{Alert, BucketCheckStats, CorruptionReport};
use crate::{BackupConfig, Health, LossKind, RepairConfig, ScrubConfig};

const DAY: Duration = Duration::from_secs(86_400);
const MIN: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Put,
    Stat,
    Get,
    List,
}

/// The bucket, with each call's kind and key; calls of a kind held whose key holds a text wait, those refused fail
/// for now.
#[derive(Default)]
struct Watch {
    mem: MemSink,
    calls: Mutex<Vec<(Op, String)>>,
    held: Mutex<Vec<(Op, String)>>,
    refused: Mutex<Vec<(Op, String)>>,
    /// Downloads panic.
    panics: AtomicBool,
    waiting: AtomicU64,
    wakers: Mutex<Vec<Waker>>,
}

struct Turn<'a>(&'a Watch, Op, &'a str, bool);

impl Future for Turn<'_> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        lock(&self.0.wakers).push(cx.waker().clone());
        let held = lock(&self.0.held).clone();
        if !held.iter().any(|(o, k)| *o == self.1 && self.2.contains(k)) {
            return Poll::Ready(());
        }
        if !self.3 {
            self.3 = true;
            self.0.waiting.fetch_add(1, Ordering::SeqCst);
        }
        Poll::Pending
    }
}

impl Watch {
    fn hold(&self, op: Op, key: &str) {
        lock(&self.held).push((op, key.into()));
    }

    fn free(&self) {
        lock(&self.held).clear();
        lock(&self.wakers).drain(..).for_each(Waker::wake);
    }

    fn free_only(&self, op: Op) {
        lock(&self.held).retain(|(o, _)| *o != op);
        lock(&self.wakers).drain(..).for_each(Waker::wake);
    }

    fn refuse(&self, op: Op, key: &str) {
        lock(&self.refused).push((op, key.into()));
    }

    fn accepts(&self, op: Op, key: &str) -> Result<(), SinkError> {
        let refused = lock(&self.refused);
        if refused.iter().any(|(o, k)| *o == op && key.contains(k)) {
            let reason = "refused for now".into();
            return Err(SinkError::Transient { reason });
        }
        Ok(())
    }

    fn turn<'a>(&'a self, op: Op, key: &'a str) -> Turn<'a> {
        lock(&self.calls).push((op, key.into()));
        Turn(self, op, key, false)
    }

    fn count(&self, op: Op, key: &str) -> usize {
        let calls = lock(&self.calls);
        calls.iter().filter(|(o, k)| *o == op && k == key).count()
    }

    fn wait_held(&self) {
        until("no call waited", || self.waiting.load(Ordering::SeqCst) > 0);
    }
}

impl BackupSink for Watch {
    fn put<'a>(&'a self, key: &'a str, bytes: Arc<[u8]>, sha: [u8; 32]) -> SinkFuture<'a, Stored> {
        Box::pin(async move {
            self.turn(Op::Put, key).await;
            self.accepts(Op::Put, key)?;
            self.mem.put(key, bytes, sha).await
        })
    }
    fn stat<'a>(&'a self, key: &'a str) -> SinkFuture<'a, Option<Stored>> {
        Box::pin(async move {
            self.turn(Op::Stat, key).await;
            self.mem.stat(key).await
        })
    }
    fn get<'a>(&'a self, key: &'a str, r: Option<Range<u64>>) -> SinkFuture<'a, Vec<u8>> {
        Box::pin(async move {
            self.turn(Op::Get, key).await;
            assert!(!self.panics.load(Ordering::SeqCst), "no such download");
            self.mem.get(key, r).await
        })
    }
    fn list<'a>(&'a self, prefix: &'a str, after: Option<&'a str>) -> SinkFuture<'a, ListPage> {
        Box::pin(async move {
            self.turn(Op::List, prefix).await;
            self.mem.list(prefix, after).await
        })
    }
}

fn checked(s: &Store) -> BucketCheckStats {
    s.stats().backup.check
}

fn keys(s: &Store) -> Keys {
    Keys::new(w(s).store_id)
}

fn first_segment(s: &Store) -> FileDescription {
    segments(&catalogue(s))[0].description.clone()
}

/// Waits until a pass has ended after the one that ended at `before`.
fn pass_after(s: &Store, before: &BucketCheckStats) {
    until("no pass ended", || {
        checked(s).last_pass_completed > before.last_pass_completed
    });
}

/// Attaches and waits for the uploads and the first pass.
fn attached(r: &Rig, s: &Store) -> Arc<Watch> {
    ingest(r, s, 6, 2);
    let sink = Arc::new(Watch::default());
    attach(s, sink.clone()).unwrap();
    wait_idle(s);
    pass_after(s, &BucketCheckStats::default());
    sink
}

fn lookups_reach(s: &Store, n: u64) {
    until("no lookup", || checked(s).lookups >= n);
}

/// Every record in `SRC`'s manifest.
fn records(r: &Rig) -> Vec<Record> {
    let id = kvik_log::store::read_descriptor(&r.fs, Path::new(SRC))
        .unwrap()
        .store_id;
    let path = Path::new(SRC).join(kvik_log::store::MANIFEST);
    let b = r.fs.read(&path).unwrap();
    let img = kvik_files::image::read(&b, &id).unwrap();
    img.records().cloned().collect()
}

fn findings(r: &Rig) -> Vec<(FileRef, Found)> {
    records(r)
        .iter()
        .filter_map(|x| Quarantine::from_body(&x.body))
        .map(|q| q.unwrap())
        .map(|q| (q.file.file_ref(), q.reason))
        .collect()
}

fn copies(r: &Rig, f: FileRef) -> usize {
    records(r)
        .iter()
        .filter_map(|x| CopyVerified::from_body(&x.body))
        .filter(|c| c.as_ref().unwrap().file.file_ref() == f)
        .count()
}

fn corruptions(s: &Store) -> Vec<CorruptionReport> {
    let alerts = s.attention().into_iter();
    alerts
        .filter_map(|a| match a {
            Alert::Corruption(c) => Some(c),
            #[allow(unreachable_patterns)]
            _ => None,
        })
        .collect()
}

fn append(s: &Store, body: Body) -> u64 {
    let slot = w(s).manifest.as_ref().unwrap().slot.clone().unwrap();
    slot.wait().unwrap().append(body, 0).unwrap()
}

fn finding(d: &FileDescription, reason: Found) -> Body {
    Quarantine {
        file: d.clone(),
        reason,
        copy_tried: CopyTried::Deep,
    }
    .to_body()
}

fn damage(r: &Rig, p: &Path) {
    let len = r.fs.read(p).unwrap().len();
    r.fs.poke(p, len / 2, &[0xa5; 64]);
}

fn compacted_path(d: &FileDescription) -> std::path::PathBuf {
    crate::durable::compact::publish::final_path(Path::new(SRC), d.generation, d.file_id)
}

fn answer(s: &Store, f: FileRef) -> CopyAnswer {
    let g = &w(s).backup.gauge;
    Oracle {
        attachment: Attachment::of(&catalogue(s), g.attached.load(Ordering::SeqCst)),
        answers: &g.answers,
    }
    .answer(f, 0)
}

/// A model store with one uploaded segment and its local copy.
fn modelled() -> (Model, FileId) {
    use kvik_model::types::{Kind, Reading, ValueType};
    let mut m = Model::new(Config::default(), vec![], HOUR);
    let s = m
        .define(
            "plant/line-1/power",
            Kind::Gauge,
            ValueType::Number,
            "kW",
            10 * SECOND,
        )
        .unwrap();
    m.disk.bucket.reachable = true;
    m.seal_active();
    let at = m.ingest(vec![Reading::num(s, m.wall, 1.0)]).unwrap();
    m.seal_active();
    let holds = |f: &&FileId| {
        let file = &m.disk.files[*f];
        file.class == FileClass::Segment && file.entries().any(|e| e.position == at.positions[0])
    };
    let f = *m.disk.hot.iter().find(holds).unwrap();
    assert!(m.upload() > 0);
    (m, f)
}

/// The same losses, unseen corruptions and data loss in health as the model's.
fn agrees(s: &Store, m: &Model) {
    assert_eq!(s.losses().len(), m.losses().len());
    let unseen = m.corruptions().iter().filter(|c| !c.seen).count();
    assert_eq!(corruptions(s).len(), unseen);
    assert!(m.losses().is_empty());
    assert!(matches!(s.health(), Health::Ok), "{:?}", s.health());
}

/// Matrix row 22.
#[test]
fn row_22_an_object_absent_on_two_lookups_then_present_records_nothing() {
    let r = Rig::new();
    let s = open(&r);
    let sink = attached(&r, &s);
    let (mut m, f) = modelled();
    let key = keys(&s).file(&first_segment(&s), 0);
    let (before, epoch) = (checked(&s), catalogue(&s).last_epoch());
    sink.mem.fault(&key, Some(SinkFault::Absent));
    m.lose_object(f);
    r.clock.advance(30 * DAY);
    for n in 1..=2 {
        lookups_reach(&s, before.lookups + n);
        assert_eq!(m.check_bucket().unwrap(), []);
        if n == 2 {
            sink.mem.fault(&key, None);
            m.find_object(f);
        }
        r.clock.advance(6 * MIN);
        m.advance(6 * 60 * SECOND);
    }
    pass_after(&s, &before);
    assert_eq!(m.check_bucket().unwrap(), []);
    assert_eq!(checked(&s).lookups, before.lookups + 3);
    assert_eq!(catalogue(&s).last_epoch(), epoch);
    assert_eq!(findings(&r), []);
    agrees(&s, &m);
    shut(s);
}

/// Matrix row 23.
#[test]
fn row_23_an_object_lost_with_a_clean_local_copy_is_uploaded_again() {
    let r = Rig::new();
    let s = open(&r);
    let sink = attached(&r, &s);
    let (mut m, f) = modelled();
    let d = first_segment(&s);
    let key = keys(&s).file(&d, 0);
    let before = checked(&s);
    assert_eq!(copies(&r, d.file_ref()), 1);
    sink.mem.remove(&key);
    sink.hold(Op::Put, &key);
    m.lose_object(f);
    r.clock.advance(30 * DAY);
    for n in 1..=3 {
        lookups_reach(&s, before.lookups + n);
        assert_eq!(m.check_bucket().unwrap().len(), usize::from(n == 3));
        if n < 3 {
            assert_eq!(findings(&r), []);
            r.clock.advance(6 * MIN);
            m.advance(6 * 60 * SECOND);
        }
    }
    sink.wait_held();
    let e = catalogue(&s).file(d.file_ref()).unwrap().clone();
    assert!(e.deep_verified_at.is_none() && !e.verified.contains(&Tier::Deep));
    assert!(!corruptions(&s)[0].repaired, "not until it is uploaded");
    assert_eq!(answer(&s, d.file_ref()), CopyAnswer::NoCopy);
    sink.free();
    wait_idle(&s);
    pass_after(&s, &before);
    assert_eq!(findings(&r), [(d.file_ref(), Found::LostInBucket)]);
    assert_eq!(copies(&r, d.file_ref()), 2);
    assert!(sink.mem.objects().contains_key(&key));
    assert_eq!((checked(&s).lost, checked(&s).corrupted), (1, 0));
    assert_eq!(answer(&s, d.file_ref()), CopyAnswer::MayCome);
    agrees(&s, &m);
    let c = corruptions(&s);
    assert!(c[0].repaired && c[0].loss.is_none(), "{c:?}");
    block_on(s.acknowledge_corruptions(&[c[0].id])).unwrap();
    assert_eq!(corruptions(&s), []);
    shut(s);
}

#[test]
fn the_check_runs_once_a_period_and_not_again_after_a_restart() {
    let r = Rig::new();
    let s = open(&r);
    let sink = attached(&r, &s);
    let log = keys(&s).logs_prefix();
    let first = checked(&s);
    assert!(first.objects_checked >= 3 && first.sampled == 1 && first.sampled_bytes > 0);
    assert_eq!(first.error, None);
    let gets = |sink: &Watch| {
        let calls = lock(&sink.calls);
        let file = |c: &&(Op, String)| c.0 == Op::Get && c.1.starts_with(&log);
        calls.iter().filter(file).count()
    };
    let (listed, got) = (sink.count(Op::List, &log), gets(&sink));
    r.clock.advance(29 * DAY);
    idle_steps(&s);
    shut(s);
    let s = open(&r);
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    idle_steps(&s);
    assert_eq!((sink.count(Op::List, &log), gets(&sink)), (listed, got));
    assert_eq!(checked(&s).pass_started, first.pass_started);
    assert_eq!(checked(&s).last_pass_completed, first.last_pass_completed);
    r.clock.advance(DAY);
    pass_after(&s, &first);
    assert_eq!(
        (sink.count(Op::List, &log), gets(&sink)),
        (listed + 1, got + 1)
    );
    shut(s);
}

/// Lets the thread take a few more steps at rest.
fn idle_steps(s: &Store) {
    let shared = w(s).backup.shared().unwrap();
    let from = lock(&shared).steps;
    until("the thread stopped stepping", || {
        lock(&shared).steps >= from + 4
    });
}

#[test]
fn the_check_is_off_with_the_scrub() {
    let r = Rig::new();
    let s = open_with(&r, |c| c.scrub(ScrubConfig { period: None }));
    ingest(&r, &s, 4, 2);
    let sink = Arc::new(Watch::default());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    r.clock.advance(60 * DAY);
    idle_steps(&s);
    assert_eq!(sink.count(Op::List, &keys(&s).logs_prefix()), 0);
    assert_eq!(checked(&s), BucketCheckStats::default());
    shut(s);
}

#[test]
fn a_store_with_sampling_off_downloads_nothing() {
    let r = Rig::new();
    let s = open_with(&r, |c| {
        c.backup(BackupConfig::default().sample_download(false))
    });
    let sink = attached(&r, &s);
    let first = checked(&s);
    r.clock.advance(30 * DAY);
    pass_after(&s, &first);
    assert!(checked(&s).objects_checked >= 3);
    assert_eq!((checked(&s).sampled, checked(&s).sampled_bytes), (0, 0));
    let file = |k: &str| k.contains("/files/") || k.contains("/log/");
    let calls = lock(&sink.calls).clone();
    assert!(!calls.iter().any(|(o, k)| *o == Op::Get && file(k)));
    shut(s);
}

/// The bucket is of another history, or another store's generation: its missing objects say nothing.
#[test]
fn a_diverged_or_superseded_backup_judges_no_object() {
    for diverged in [true, false] {
        let mut r = Rig::new();
        let quick = |c: StoreConfig| {
            c.repair(
                RepairConfig::default()
                    .lost_tries(1)
                    .lost_over(Duration::ZERO),
            )
        };
        let s = open_with(&r, quick);
        let sink = attached(&r, &s);
        let keys = keys(&s);
        shut(s);
        if diverged {
            // The bucket goes on with this store; an older copy of its directory comes back.
            let older = r.fs.snapshot();
            let s = open_with(&r, quick);
            ingest(&r, &s, 12, 1);
            attach(&s, sink.clone()).unwrap();
            wait_idle(&s);
            shut(s);
            r.fs = older;
        }
        let s = open_with(&r, quick);
        for k in sink.mem.objects().keys() {
            if k.starts_with(&keys.logs_prefix()) {
                sink.mem.remove(k);
            }
        }
        let listed = sink.count(Op::List, &keys.logs_prefix());
        r.clock.advance(40 * DAY);
        if !diverged {
            // The claim lands after the probe, so the thread meets it at its next record.
            sink.hold(Op::List, &keys.records_prefix(0));
        }
        attach(&s, sink.clone()).unwrap();
        if !diverged {
            sink.wait_held();
            let a = block_on(s.define_series(gauge("site/c/power"))).unwrap();
            emit(&s, a, 1_000, 1.0);
            r.seal(&s, SRC);
            sink.mem
                .set(&keys.claim(1), &superseded::sealed_claim(&s, 1));
            sink.free();
            until("never superseded", || w(&s).backup.superseded().is_some());
        } else {
            until("never stalled", || backup_reason(&s).is_some());
            let why = format!("{:?}", backup_reason(&s));
            assert!(why.contains("diverged"), "{why}");
            idle_steps(&s);
        }
        assert_eq!(findings(&r), [], "diverged {diverged}");
        assert_eq!(sink.count(Op::List, &keys.logs_prefix()), listed);
        drop(s);
    }
}

#[test]
fn a_store_that_cannot_write_judges_nothing_and_judges_after_it_can() {
    let r = Rig::new();
    let s = open(&r);
    let sink = attached(&r, &s);
    let d = first_segment(&s);
    let before = checked(&s);
    *lock(&w(&s).own_fault) = Some(kvik_log::writer::Fault {
        op: kvik_log::writer::FaultOp::Sync,
        path: "x".into(),
        kind: std::io::ErrorKind::Other,
        message: "x".into(),
    });
    sink.mem.remove(&keys(&s).file(&d, 0));
    r.clock.advance(30 * DAY);
    for n in 1..=3 {
        lookups_reach(&s, before.lookups + n);
        r.clock.advance(6 * MIN);
    }
    until("the append was not refused", || {
        checked(&s).error.is_some_and(|e| e.contains("read-only"))
    });
    idle_steps(&s);
    assert_eq!(findings(&r), []);
    assert_eq!(checked(&s).lost, 0);
    assert_eq!(backup_reason(&s), None, "a check that fails stalls nothing");
    *lock(&w(&s).own_fault) = None;
    until("never judged", || checked(&s).lost == 1);
    wait_idle(&s);
    pass_after(&s, &before);
    assert_eq!(checked(&s).error, None);
    assert_eq!(findings(&r), [(d.file_ref(), Found::LostInBucket)]);
    shut(s);
}

/// Seals two more segments and damages the second before it goes up; its description.
fn stall(r: &Rig, s: &Store, sink: &Watch) -> FileDescription {
    let old: BTreeSet<FileRef> = refs(s);
    sink.hold(Op::Put, "/");
    let a = block_on(s.define_series(gauge("site/c/power"))).unwrap();
    for i in 0..2 {
        emit(s, a, 1_000 + i, 1.0);
        r.seal(s, SRC);
    }
    let c = catalogue(s);
    let new = segments(&c);
    let d = new
        .iter()
        .rfind(|e| !old.contains(&e.description.file_ref()))
        .unwrap();
    let d = d.description.clone();
    damage(r, &segment_path(&d));
    sink.free();
    until("never stalled", || backup_reason(s).is_some());
    d
}

fn refs(s: &Store) -> BTreeSet<FileRef> {
    let c = catalogue(s);
    let all = segments(&c).into_iter();
    all.map(|e| e.description.file_ref()).collect()
}

#[test]
fn a_stalled_upload_does_not_stop_the_check() {
    let r = Rig::new();
    let s = open(&r);
    let sink = attached(&r, &s);
    let d = first_segment(&s);
    stall(&r, &s, &sink);
    let before = checked(&s);
    sink.mem.remove(&keys(&s).file(&d, 0));
    r.clock.advance(30 * DAY);
    until("the lost object was never judged", || {
        r.clock.advance(MIN);
        findings(&r).contains(&(d.file_ref(), Found::LostInBucket))
    });
    pass_after(&s, &before);
    shut(s);
}

/// A first pass over a half-uploaded store would put the check of the rest off by a period.
#[test]
fn no_first_pass_starts_before_the_uploads_were_idle() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 6, 2);
    let c = catalogue(&s);
    let d = segments(&c).last().unwrap().description.clone();
    damage(&r, &segment_path(&d));
    attach(&s, Arc::new(Watch::default())).unwrap();
    until("never stalled", || backup_reason(&s).is_some());
    idle_steps(&s);
    assert!(
        catalogue(&s)
            .live()
            .any(|e| e.verified.contains(&Tier::Deep))
    );
    assert_eq!(checked(&s).pass_started, None);
    shut(s);
}

#[test]
fn a_stop_during_a_check_download_ends_the_thread() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 4, 2);
    let sink = Arc::new(Watch::default());
    sink.hold(Op::Get, &keys(&s).logs_prefix());
    attach(&s, sink.clone()).unwrap();
    sink.wait_held();
    assert!(all_copied(&s));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        shut(s);
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(30))
        .expect("shutdown waited on the held download");
}

#[test]
fn release_holds_from_the_finding_until_the_new_copy_is_uploaded() {
    let r = Rig::new();
    let s = open(&r);
    // Three segments: the newest is never released.
    ingest(&r, &s, 12, 4);
    shut(s);
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    let s = open_with(&r, |c| {
        let mut c = compaction_on(c).repair(
            RepairConfig::default()
                .lost_tries(1)
                .lost_over(Duration::ZERO),
        );
        c.log.release_after = Some(40 * DAY);
        c.backup(never_stalled())
    });
    crate::durable::LOG_ON_ENV_CLOCK.set(false);
    let sink = Arc::new(Watch::default());
    attach(&s, sink.clone()).unwrap();
    until_published(&r, &s, 0);
    wait_idle(&s);
    pass_after(&s, &BucketCheckStats::default());
    let d = segments(&catalogue(&s))[1].description.clone();
    let other = first_segment(&s);
    let key = keys(&s).file(&d, 0);
    sink.mem.remove(&key);
    sink.hold(Op::Put, &key);
    r.clock.advance(30 * DAY);
    until("never judged", || {
        findings(&r) == [(d.file_ref(), Found::LostInBucket)]
    });
    sink.wait_held();
    let released = |d: &FileDescription| catalogue(&s).released().contains_key(&d.file_ref());
    let step = || {
        r.clock.advance(Duration::from_secs(600));
        s.tick().unwrap();
        crate::settle_retry::settle_retrying(|| s.settle());
    };
    r.clock.advance(20 * DAY);
    until("the other segment was never released", || {
        step();
        released(&other)
    });
    for _ in 0..20 {
        step();
        assert!(!released(&d), "released with its only copy lost");
    }
    sink.free();
    until("the segment was never released", || {
        step();
        released(&d)
    });
    assert_eq!(copies(&r, d.file_ref()), 2);
    shut(s);
}

/// Q-12778.
#[test]
fn a_released_segment_lost_in_the_bucket_stalls_no_upload_and_records_no_loss() {
    let r = Rig::new();
    let s = open(&r);
    let sink = attached(&r, &s);
    let d = first_segment(&s);
    release_first(&r, &s, true);
    let before = checked(&s);
    sink.mem.remove(&keys(&s).file(&d, 0));
    r.clock.advance(30 * DAY);
    for n in 1..=3 {
        lookups_reach(&s, before.lookups + n);
        r.clock.advance(6 * MIN);
    }
    pass_after(&s, &before);
    assert_eq!(findings(&r), [(d.file_ref(), Found::LostInBucket)]);
    let a = block_on(s.define_series(gauge("site/c/power"))).unwrap();
    emit(&s, a, 1_000, 1.0);
    r.seal(&s, SRC);
    until("a later segment never went up", || {
        let c = catalogue(&s);
        let shared = w(&s).backup.shared().unwrap();
        let idle = lock(&shared).idle;
        idle && segments(&c)
            .iter()
            .all(|e| e.description == d || e.verified.contains(&Tier::Deep))
    });
    assert_eq!(backup_reason(&s), None);
    assert!(s.losses().iter().all(|l| l.kind != LossKind::DataLost));
    assert_eq!(corruptions(&s).len(), 1);
    shut(s);
}

/// Q-10247: at the head of the queue, long before the segment's own turn in the pass.
#[test]
fn a_local_file_that_fails_its_hash_at_upload_is_read_next_by_the_scheduled_check() {
    let r = Rig::new();
    let s = open(&r);
    let sink = attached(&r, &s);
    // The local pass has listed its files, so the new segment is not in it.
    let d = stall(&r, &s, &sink);
    let wall = r.clock.wall();
    until("the segment was never found damaged", || {
        r.clock.advance(Duration::from_millis(10));
        findings(&r) == [(d.file_ref(), Found::DamagedOnHot)]
    });
    assert!(r.clock.wall().0 - wall.0 < DAY.as_nanos() as i64);
    shut(s);
}

/// Q-10500: a finding about the copy in the bucket says nothing of the local file.
#[test]
fn a_bucket_finding_hides_no_local_damage() {
    let r = Rig::new();
    let s = open_with(&r, compaction_on);
    ingest(&r, &s, 6, 2);
    until_published(&r, &s, 0);
    shut(s);
    let s = open(&r);
    let c = catalogue(&s);
    let compacted = |e: &&kvik_files::catalogue::FileEntry| e.description.kind == kind::COMPACTED;
    let whole = c.live().find(compacted).unwrap().description.clone();
    let seg = segments(&c)[0].description.clone();
    let of_bucket: Vec<u64> = [&seg, &whole]
        .iter()
        .map(|d| append(&s, finding(d, Found::LostInBucket)))
        .collect();
    let bytes = r.fs.read(&compacted_path(&whole)).unwrap();
    damage(&r, &segment_path(&seg));
    damage(&r, &compacted_path(&whole));
    let scrub = w(&s).scrub.clone().unwrap();
    scrub.suspect(kind::LOG_SEGMENT, seg.file_id);
    until("the segment's damage was never recorded", || {
        r.clock.advance(Duration::from_millis(10));
        findings(&r).contains(&(seg.file_ref(), Found::DamagedOnHot))
    });
    let hot = append(&s, finding(&whole, Found::DamagedOnHot));
    let of = |epoch: u64| {
        let id = crate::CorruptionId::File {
            kind: kind::COMPACTED,
            file_id: whole.file_id,
            epoch: Some(epoch),
        };
        let all = corruptions(&s);
        all.iter().find(|c| c.id == id).map(|c| c.repaired)
    };
    assert_eq!((of(hot), of(of_bucket[1])), (Some(false), Some(false)));
    r.fs.poke(&compacted_path(&whole), 0, &bytes);
    let file = crate::CompactedFile {
        generation: whole.generation,
        file_id: whole.file_id,
    };
    let e = block_on(s.record_file_lost(crate::RecordLost {
        file,
        accept_unreadable: false,
        abandon_sources: false,
    }));
    assert!(
        matches!(
            e,
            Err(crate::RecordLostError::Refused(
                crate::LostRefusal::ReadsClean { cleared: true }
            ))
        ),
        "{e:?}"
    );
    assert_eq!((of(hot), of(of_bucket[1])), (None, Some(false)));
    let c = catalogue(&s);
    assert_eq!(c.hot_finding(whole.file_ref()), None);
    let left = Some((of_bucket[1], Found::LostInBucket));
    assert_eq!(c.bucket_finding(whole.file_ref()), left);
    shut(s);
}

#[test]
fn an_object_is_never_judged_lost_on_no_lookup() {
    let r = Rig::new();
    let c = r.config(SRC).repair(RepairConfig::default().lost_tries(0));
    let e = block_on(Store::open(c)).err();
    let key = "repair.lost_tries";
    assert!(
        matches!(&e, Some(crate::OpenError::Config { key: k, .. }) if *k == key),
        "{e:?}"
    );
}

mod copy_answers;
mod holder_copy;
mod local_files;
mod long_step;
mod segment_rebuild;
mod steps;
mod turns;
