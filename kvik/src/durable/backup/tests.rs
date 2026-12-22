//! backup-81d B1: `attach_backup` on the durable backend over the in-memory bucket.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use kvik_backup::fake::{MemSink, ScriptedDriver, block_on};
use kvik_backup::keys::Keys;
use kvik_backup::upload::{BackupDriver, Progress, Step, UploadError};
use kvik_files::catalogue::Tier;
use kvik_files::desc::{FileRef, kind};
use kvik_files::residence::{RELEASED_DEEP, RELEASED_NO_COPY, Residence};
use kvik_log::fs::{Fs, OpenMode};
use kvik_sink_api::{BackupSink, ListPage, SinkError, SinkFuture, Stored};
use sha2::Digest;

use super::*;
use crate::durable::restore::open_tests::{Rig, emit, gauge, shut};
use crate::{CompactionConfig, Store, StoreConfig};

const KEY: Encryption = Encryption::Key([7; 32]);
const SRC: &str = "source";

fn fast() -> Tuning {
    Tuning {
        retry_first: Duration::from_millis(1),
        retry_max: Duration::from_millis(5),
        idle_poll: Duration::from_millis(5),
        fail_retry: Duration::from_millis(5),
        ..Tuning::default()
    }
}

fn sha(b: &[u8]) -> [u8; 32] {
    sha2::Sha256::digest(b).into()
}

fn open_with(r: &Rig, f: impl FnOnce(StoreConfig) -> StoreConfig) -> Store {
    let s = block_on(Store::open(f(r.config(SRC)))).unwrap();
    *lock(&w(&s).backup.tuning) = fast();
    s
}

fn open(r: &Rig) -> Store {
    open_with(r, |c| c)
}

fn w(s: &Store) -> &Arc<Writer> {
    s.writer().unwrap()
}

fn attach<S: BackupSink + 'static>(s: &Store, sink: S) -> Result<(), BackupError> {
    block_on(s.attach_backup(sink, KEY))
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("{what}");
}

fn catalogue(s: &Store) -> Catalogue {
    let slot = w(s).manifest.as_ref().unwrap().slot.clone().unwrap();
    slot.wait().unwrap().appender().catalogue().clone()
}

fn segments(c: &Catalogue) -> Vec<&kvik_files::catalogue::FileEntry> {
    c.live()
        .filter(|e| e.description.kind == kind::LOG_SEGMENT)
        .collect()
}

/// Every live sealed segment and compacted file is verified in deep and the thread found nothing left to do.
fn all_copied(s: &Store) -> bool {
    let idle = w(s).backup.shared().is_some_and(|sh| lock(&sh).idle);
    idle && catalogue(s)
        .live()
        .filter(|e| matches!(e.description.kind, kind::LOG_SEGMENT | kind::COMPACTED))
        .all(|e| e.verified.contains(&Tier::Deep))
}

fn wait_idle(s: &Store) {
    until("uploads never reached idle", || all_copied(s));
}

/// Two series, `n` facts each, sealed after every `per` facts and at the end.
fn ingest(r: &Rig, s: &Store, n: i64, per: i64) {
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    let b = block_on(s.define_series(gauge("site/b/power"))).unwrap();
    for i in 0..n {
        emit(s, a, i, i as f64);
        emit(s, b, i, -(i as f64));
        if (i + 1) % per == 0 {
            r.seal(s, SRC);
        }
    }
    r.seal(s, SRC);
}

fn backup_reason(s: &Store) -> Option<Reason> {
    let reasons = match s.health() {
        crate::Health::Degraded { reasons } | crate::Health::ReadOnly { reasons, .. } => reasons,
        _ => return None,
    };
    reasons
        .into_iter()
        .find(|r| matches!(r, Reason::BackupStalled { .. } | Reason::BackupRefused(_)))
}

/// A sink whose `put`s wait while held, but for keys that hold `spare`.
#[derive(Default)]
struct HoldSink {
    inner: MemSink,
    spare: Option<&'static str>,
    held: AtomicBool,
    pending: AtomicU64,
    wakers: Mutex<Vec<Waker>>,
}

impl HoldSink {
    fn hold(&self, on: bool) {
        self.held.store(on, Ordering::SeqCst);
        if !on {
            lock(&self.wakers).drain(..).for_each(Waker::wake);
        }
    }
}

struct Gate<'a>(&'a HoldSink, bool);

impl Future for Gate<'_> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if !self.0.held.load(Ordering::SeqCst) {
            return Poll::Ready(());
        }
        if !self.1 {
            self.1 = true;
            self.0.pending.fetch_add(1, Ordering::SeqCst);
        }
        lock(&self.0.wakers).push(cx.waker().clone());
        Poll::Pending
    }
}

impl BackupSink for HoldSink {
    fn put<'a>(&'a self, key: &'a str, bytes: Arc<[u8]>, sha: [u8; 32]) -> SinkFuture<'a, Stored> {
        Box::pin(async move {
            if !self.spare.is_some_and(|s| key.contains(s)) {
                Gate(self, false).await;
            }
            self.inner.put(key, bytes, sha).await
        })
    }
    fn stat<'a>(&'a self, key: &'a str) -> SinkFuture<'a, Option<Stored>> {
        self.inner.stat(key)
    }
    fn get<'a>(
        &'a self,
        key: &'a str,
        range: Option<std::ops::Range<u64>>,
    ) -> SinkFuture<'a, Vec<u8>> {
        self.inner.get(key, range)
    }
    fn list<'a>(
        &'a self,
        prefix: &'a str,
        start_after: Option<&'a str>,
    ) -> SinkFuture<'a, ListPage> {
        self.inner.list(prefix, start_after)
    }
}

fn put_one(sink: &HoldSink, stop: &AtomicBool) -> Option<bool> {
    let b: Arc<[u8]> = Arc::from(&b"x"[..]);
    let h = sha(&b);
    block_on_until(sink.put("w", b, h), stop).map(|r| r.is_ok())
}

#[test]
fn e22_a_sink_future_completes_under_the_thread_park_executor() {
    let sink = MemSink::new();
    let stop = AtomicBool::new(false);
    let bytes: Arc<[u8]> = Arc::from(&b"abc"[..]);
    let h = sha(&bytes);
    let stored = block_on_until(sink.put("k", bytes, h), &stop)
        .unwrap()
        .unwrap();
    assert_eq!(stored.size, 3);
    let hold = Arc::new(HoldSink::default());
    hold.hold(true);
    let h = hold.clone();
    let t = std::thread::spawn(move || put_one(&h, &AtomicBool::new(false)));
    until("the put never waited", || {
        hold.pending.load(Ordering::SeqCst) > 0
    });
    hold.hold(false);
    assert_eq!(t.join().unwrap(), Some(true));
}

#[test]
fn the_executor_drops_a_pending_future_once_stopped() {
    let hold = Arc::new(HoldSink::default());
    hold.hold(true);
    let stop = Arc::new(AtomicBool::new(false));
    let (h, st) = (hold.clone(), stop.clone());
    let t = std::thread::spawn(move || put_one(&h, &st));
    until("the put never waited", || {
        hold.pending.load(Ordering::SeqCst) > 0
    });
    stop.store(true, Ordering::SeqCst);
    t.thread().unpark();
    assert_eq!(t.join().unwrap(), None);
    assert!(hold.inner.objects().is_empty());
}

#[test]
fn attach_refuses_in_order_a_drill_a_read_only_store_and_a_second_attach() {
    let f = || crate::Fault::SyncFailed { path: "x".into() };
    assert!(matches!(
        precheck(true, Some(f()), &State::Attaching(None)),
        Err(BackupError::Drill)
    ));
    assert!(matches!(
        precheck(false, Some(f()), &State::Attaching(None)),
        Err(BackupError::ReadOnly(_))
    ));
    assert!(matches!(
        precheck(false, None, &State::Attaching(None)),
        Err(BackupError::AlreadyAttached)
    ));
    assert!(precheck(false, None, &State::Detached).is_ok());
    assert!(
        precheck(
            false,
            None,
            &State::Refused(Refusal {
                why: BackupRefusal::WrongKey,
                since: Timestamp(0)
            })
        )
        .is_ok()
    );
}

#[test]
fn stalled_counts_from_the_first_failure_and_at_once_for_a_stuck_one() {
    let hour = Duration::from_secs(3_600);
    let mut s = Shared::default();
    assert_eq!(stalled(&s, hour * 5, hour), None);
    s.progress.failing_since = Some(hour);
    s.progress.last_error = Some("down".into());
    assert_eq!(stalled(&s, hour * 2 - Duration::from_nanos(1), hour), None);
    assert_eq!(stalled(&s, hour * 2, hour), Some((hour, "down".into())));
    s.progress.failing_since = None;
    let nine = Duration::from_secs(9);
    s.stuck = Some((nine, "bad".into()));
    assert_eq!(stalled(&s, nine, hour), Some((nine, "bad".into())));
    let five = Duration::from_secs(5);
    s.progress.failing_since = Some(five);
    assert_eq!(stalled(&s, nine, hour), Some((five, "bad".into())));
}

#[test]
fn only_a_failure_no_retry_mends_stalls_at_once() {
    let file = FileRef {
        kind: kind::LOG_SEGMENT,
        file_id: 1,
    };
    assert!(unmendable(&UploadError::LocalHash { file }));
    assert!(unmendable(&UploadError::TooLarge { file, size: 1 }));
    assert!(unmendable(&UploadError::MarkerVersion {
        sequence: 1,
        version: 9
    }));
    assert!(unmendable(&UploadError::Envelope(
        EnvelopeError::TooLarge { size: 1 }
    )));
    assert!(unmendable(&UploadError::Verify(VerifyError::Reported {
        key: "k".into(),
        expected: Stored::new(1, [0; 32]),
        reported: None,
    })));
    assert!(unmendable(&UploadError::Verify(VerifyError::Sink(
        SinkError::Exists { key: "k".into() }
    ))));
    assert!(!unmendable(&UploadError::Io(std::io::Error::other("x"))));
    assert!(!unmendable(&UploadError::Verify(VerifyError::Sink(
        SinkError::Transient { reason: "x".into() }
    ))));
}

#[test]
fn the_model_backend_does_not_support_backup() {
    let r = Rig::new();
    let s = block_on(Store::open(r.config(SRC).backend(crate::Backend::Model))).unwrap();
    assert!(matches!(
        attach(&s, MemSink::new()),
        Err(BackupError::NotSupportedYet { .. })
    ));
    assert_eq!(s.stats().backup, BackupStats::default());
}

#[test]
fn attach_uploads_every_sealed_segment_and_a_second_attach_is_refused() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 6, 2);
    assert_eq!(s.stats().backup, BackupStats::default());
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    assert!(matches!(
        attach(&s, MemSink::new()),
        Err(BackupError::AlreadyAttached)
    ));
    wait_idle(&s);
    let c = catalogue(&s);
    let keys = Keys::new(w(&s).store_id);
    let objects = sink.objects();
    let segs = segments(&c);
    assert!(segs.len() >= 3);
    for e in segs {
        assert!(
            objects.contains_key(&keys.file(&e.description, e.restatement)),
            "{e:?}"
        );
    }
    assert!(s.stats().backup.attached);
    assert_eq!(backup_reason(&s), None);
    shut(s);
}

/// 3.1: a seal appends a record, which wakes an idle thread long before its idle wait ends.
#[test]
fn a_seal_wakes_the_idle_upload_thread() {
    let r = Rig::new();
    let s = open(&r);
    lock(&w(&s).backup.tuning).idle_poll = Duration::from_secs(3_600);
    attach(&s, Arc::new(MemSink::new())).unwrap();
    until("never idle", || {
        w(&s).backup.shared().is_some_and(|sh| lock(&sh).idle)
    });
    std::thread::sleep(Duration::from_millis(20));
    ingest(&r, &s, 2, 2);
    wait_idle(&s);
    assert!(!segments(&catalogue(&s)).is_empty());
    shut(s);
}

#[test]
fn a_store_that_turns_read_only_records_no_copy() {
    let r = Rig::new();
    let s = open(&r);
    let sink = Arc::new(HoldSink::default());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    sink.hold(true);
    ingest(&r, &s, 2, 2);
    until("no put waited", || sink.pending.load(Ordering::SeqCst) > 0);
    *lock(&w(&s).own_fault) = Some(kvik_log::writer::Fault {
        op: kvik_log::writer::FaultOp::Sync,
        path: "x".into(),
        kind: std::io::ErrorKind::Other,
        message: "x".into(),
    });
    sink.hold(false);
    let shared = w(&s).backup.shared().unwrap();
    until("the append was not refused", || {
        lock(&shared)
            .progress
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("read-only"))
    });
    assert!(
        segments(&catalogue(&s))
            .iter()
            .any(|e| !e.verified.contains(&Tier::Deep))
    );
}

/// I-5.
#[test]
fn stats_backup_is_the_drivers_progress_at_the_last_step() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 4, 2);
    attach(&s, Arc::new(MemSink::new())).unwrap();
    wait_idle(&s);
    let p = lock(&w(&s).backup.shared().unwrap()).progress.clone();
    let b = s.stats().backup;
    assert!(b.attached && p.uploaded_files > 0, "{p:?}");
    assert_eq!(
        b.backed_up_through,
        p.backed_up_through.map(|(generation, sequence)| Position {
            generation,
            sequence
        })
    );
    assert!(b.backed_up_through.is_some());
    assert_eq!(
        (b.queued_files, b.queued_bytes, b.queued_records),
        (p.queued_files, p.queued_bytes, p.queued_records)
    );
    assert_eq!(
        (b.uploaded_files, b.uploaded_bytes, b.retries),
        (p.uploaded_files, p.uploaded_bytes, p.retries)
    );
    shut(s);
}

#[test]
fn a_refused_bucket_is_reported_until_an_attach_passes() {
    let r = Rig::new();
    let s = open(&r);
    let sink = Arc::new(MemSink::new());
    let other = Keys::new([9; 16]).store();
    sink.set(&other, b"x");
    assert!(matches!(
        attach(&s, sink.clone()),
        Err(BackupError::Refused(BackupRefusal::OtherStore))
    ));
    assert_eq!(
        backup_reason(&s),
        Some(Reason::BackupRefused(BackupRefusal::OtherStore))
    );
    crate::durable::reasons::tests::agree(w(&s));
    assert!(!s.stats().backup.attached);
    assert!(!w(&s).backup.gauge.attached.load(Ordering::SeqCst));
    sink.remove(&other);
    attach(&s, sink).unwrap();
    assert_eq!(backup_reason(&s), None);
    shut(s);
}

#[test]
fn a_bucket_without_the_store_a_copy_was_recorded_in_is_refused_as_backup_missing() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 2, 2);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    let id = w(&s).store_id;
    shut(s);
    sink.remove(&Keys::new(id).store());
    let s = open(&r);
    assert!(matches!(
        attach(&s, sink),
        Err(BackupError::Refused(BackupRefusal::BackupMissing))
    ));
    shut(s);
}

#[test]
fn a_second_attach_while_the_first_probe_waits_is_refused_and_a_dropped_one_attaches_nothing() {
    let r = Rig::new();
    let s = open(&r);
    let sink = Arc::new(HoldSink::default());
    sink.hold(true);
    {
        let mut f = std::pin::pin!(s.attach_backup(sink.clone(), KEY));
        let mut cx = Context::from_waker(Waker::noop());
        while sink.pending.load(Ordering::SeqCst) == 0 {
            assert!(f.as_mut().poll(&mut cx).is_pending());
        }
        assert!(matches!(
            attach(&s, MemSink::new()),
            Err(BackupError::AlreadyAttached)
        ));
    }
    sink.hold(false);
    assert!(!s.stats().backup.attached);
    assert!(!w(&s).backup.gauge.attached.load(Ordering::SeqCst));
    attach(&s, sink).unwrap();
    shut(s);
}

#[test]
fn attach_refuses_a_store_that_lists_no_sealed_segment() {
    let r = Rig::new();
    let s = open_with(&r, |mut c| {
        c.chunk_job = false;
        c
    });
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    emit(&s, a, 1, 1.0);
    let sink = Arc::new(MemSink::new());
    assert!(matches!(
        attach(&s, sink.clone()),
        Err(BackupError::NotSupportedYet { .. })
    ));
    assert!(sink.objects().is_empty());
    assert!(!s.stats().backup.attached);
    shut(s);
}

#[test]
fn attach_refuses_a_closed_store_without_touching_the_bucket() {
    let r = Rig::new();
    let s = open(&r);
    block_on(s.shutdown()).unwrap();
    let sink = Arc::new(MemSink::new());
    assert!(matches!(
        attach(&s, sink.clone()),
        Err(BackupError::Io { .. })
    ));
    assert!(sink.objects().is_empty());
}

#[test]
fn attach_on_a_closed_store_that_had_attached_answers_not_connected() {
    let r = Rig::new();
    let s = open(&r);
    attach(&s, Arc::new(MemSink::new())).unwrap();
    wait_idle(&s);
    block_on(s.shutdown()).unwrap();
    assert!(matches!(
        attach(&s, Arc::new(MemSink::new())),
        Err(BackupError::Io {
            kind: std::io::ErrorKind::NotConnected,
            ..
        })
    ));
}

#[test]
fn shutdown_stops_the_upload_thread_before_the_store_is_dropped() {
    let r = Rig::new();
    let s = open(&r);
    attach(&s, Arc::new(MemSink::new())).unwrap();
    wait_idle(&s);
    assert!(w(&s).backup.running());
    block_on(s.shutdown()).unwrap();
    assert!(!w(&s).backup.running());
}

#[test]
fn an_earlier_refusal_stays_reported_while_a_new_attach_probes() {
    let r = Rig::new();
    let s = open(&r);
    let sink = Arc::new(HoldSink::default());
    let other = Keys::new([9; 16]).store();
    sink.inner.set(&other, b"x");
    assert!(matches!(
        attach(&s, sink.clone()),
        Err(BackupError::Refused(BackupRefusal::OtherStore))
    ));
    sink.inner.remove(&other);
    sink.hold(true);
    {
        let mut f = std::pin::pin!(s.attach_backup(sink.clone(), KEY));
        let mut cx = Context::from_waker(Waker::noop());
        while sink.pending.load(Ordering::SeqCst) == 0 {
            assert!(f.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(
            backup_reason(&s),
            Some(Reason::BackupRefused(BackupRefusal::OtherStore))
        );
    }
    sink.hold(false);
    shut(s);
}

#[test]
fn a_read_only_store_refuses_attach() {
    let r = Rig::new();
    let s = open(&r);
    *lock(&w(&s).own_fault) = Some(kvik_log::writer::Fault {
        op: kvik_log::writer::FaultOp::Sync,
        path: "x".into(),
        kind: std::io::ErrorKind::Other,
        message: "x".into(),
    });
    assert!(matches!(
        attach(&s, MemSink::new()),
        Err(BackupError::ReadOnly(_))
    ));
}

fn segment_path(d: &kvik_files::desc::FileDescription) -> std::path::PathBuf {
    let name = SegmentName {
        generation: d.generation,
        file_id: d.file_id,
        sealed: true,
    };
    Path::new(SRC).join(LOG_DIR).join(name.to_string())
}

/// Appends a no-copy residence record for the first listed segment; removes its file when `unlink`.
fn release_first(r: &Rig, s: &Store, unlink: bool) {
    let c = catalogue(s);
    let e = segments(&c)[0].clone();
    let slot = w(s).manifest.as_ref().unwrap().slot.clone().unwrap();
    let body = Residence {
        segments: vec![e.description.clone()],
        residence: RELEASED_NO_COPY,
    }
    .to_body();
    slot.wait().unwrap().append(body, 0).unwrap();
    if unlink {
        r.fs.remove_file(&segment_path(&e.description)).unwrap();
    }
}

#[test]
fn attach_refuses_a_store_that_released_log_no_backup_holds() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 4, 2);
    release_first(&r, &s, true);
    assert!(matches!(
        attach(&s, Arc::new(MemSink::new())),
        Err(BackupError::Refused(BackupRefusal::ReleasedLog))
    ));
    assert!(!w(&s).backup.gauge.attached.load(Ordering::SeqCst));
    assert_eq!(
        backup_reason(&s),
        Some(Reason::BackupRefused(BackupRefusal::ReleasedLog))
    );
    shut(s);
}

/// 3.3: a segment a no-copy record names but that was never unlinked is uploaded, then unlinked under the rule.
#[test]
fn a_released_segment_still_present_is_uploaded_then_unlinked_under_the_rule() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 4, 2);
    let path = segment_path(&segments(&catalogue(&s))[0].description);
    release_first(&r, &s, false);
    shut(s);
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    let s = open_with(&r, |c| {
        let mut c = compaction_on(c);
        c.log.release_after = Some(Duration::from_secs(60));
        c
    });
    crate::durable::LOG_ON_ENV_CLOCK.set(false);
    attach(&s, Arc::new(MemSink::new())).unwrap();
    wait_idle(&s);
    until("the uploaded segment was never unlinked", || {
        r.clock.advance(Duration::from_secs(600));
        s.tick().unwrap();
        crate::settle_retry::settle_retrying(|| s.settle());
        matches!(r.fs.open(&path, OpenMode::Read), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    });
    shut(s);
}

#[test]
fn a_released_and_unlinked_segment_with_a_deep_copy_does_not_refuse_attach() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 4, 2);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    shut(s);
    let s = open(&r);
    release_first(&r, &s, true);
    attach(&s, sink).unwrap();
    shut(s);
}

/// 3.1 Health: raised past `stall_after` on the store's clock, cleared by the next step that succeeds.
#[test]
fn a_backup_stalls_after_stall_after_on_the_test_clock_and_clears_on_success() {
    let r = Rig::new();
    let s = open(&r);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    sink.kill_at(Some(sink.ops()));
    ingest(&r, &s, 2, 2);
    until("uploads never failed", || {
        lock(&w(&s).backup.shared().unwrap())
            .progress
            .failing_since
            .is_some()
    });
    assert_eq!(backup_reason(&s), None);
    let began = r.clock.wall();
    r.clock.advance(Duration::from_secs(3_600));
    match backup_reason(&s) {
        Some(Reason::BackupStalled {
            since,
            queued_files,
            error,
        }) => {
            assert!(since <= began, "{since:?} {began:?}");
            assert_eq!(queued_files, s.stats().backup.queued_files);
            assert!(!error.is_empty());
        }
        other => panic!("{other:?}"),
    }
    sink.kill_at(None);
    until("the stall never cleared", || backup_reason(&s).is_none());
    wait_idle(&s);
    shut(s);
}

#[test]
fn a_local_file_that_fails_its_hash_stalls_at_once() {
    let r = Rig::new();
    let s = open(&r);
    ingest(&r, &s, 2, 2);
    let c = catalogue(&s);
    let path = segment_path(&segments(&c)[0].description);
    let f = r.fs.open(&path, OpenMode::ReadWrite).unwrap();
    let mut b = [0u8; 1];
    let at = f.len().unwrap() - 1;
    f.read_at(&mut b, at).unwrap();
    f.write_at(&[b[0] ^ 1], at).unwrap();
    attach(&s, Arc::new(MemSink::new())).unwrap();
    until("never stalled", || {
        matches!(backup_reason(&s), Some(Reason::BackupStalled { .. }))
    });
    shut(s);
}

fn compaction_on(c: StoreConfig) -> StoreConfig {
    c.compaction(CompactionConfig::default().enabled(true))
}

fn until_published(r: &Rig, s: &Store, runs: u64) {
    until("no compaction published", || {
        r.clock.advance(Duration::from_secs(30));
        s.tick().unwrap();
        s.stats().maintenance.runs > runs
    });
}

/// I-1 and a shutdown during a held `put`.
#[test]
fn with_the_sink_held_ingest_and_a_compaction_publish_complete_and_shutdown_returns() {
    let r = Rig::new();
    let s = open_with(&r, compaction_on);
    let sink = Arc::new(HoldSink::default());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    sink.hold(true);
    let runs = s.stats().maintenance.runs;
    ingest(&r, &s, 4, 2);
    until("no put waited", || sink.pending.load(Ordering::SeqCst) > 0);
    until_published(&r, &s, runs);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        shut(s);
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(30))
        .expect("shutdown waited on the held put");
}

/// Compacted files go up from `data/` with the segments (3.6).
#[test]
fn a_store_with_compaction_on_uploads_its_compacted_files_to_idle() {
    let r = Rig::new();
    let s = open_with(&r, compaction_on);
    attach(&s, Arc::new(MemSink::new())).unwrap();
    ingest(&r, &s, 6, 2);
    until_published(&r, &s, 0);
    wait_idle(&s);
    let c = catalogue(&s);
    assert!(
        c.live()
            .any(|e| e.description.kind == kind::COMPACTED && e.verified.contains(&Tier::Deep))
    );
    shut(s);
}

/// A driver that panics at its first step.
struct Panics;

impl BackupDriver for Panics {
    fn probe<'a>(
        &'a mut self,
        _random: &'a mut (dyn FnMut() -> u64 + Send),
    ) -> kvik_backup::DriverFuture<'a, Result<(), Refused>> {
        Box::pin(async { Ok(()) })
    }
    fn step<'a>(&'a mut self, _now: Duration) -> kvik_backup::DriverFuture<'a, Step> {
        panic!("boom")
    }
    fn progress(&self) -> Progress {
        Progress::default()
    }
}

fn run_of() -> (Run, Arc<Mutex<Shared>>) {
    let (run, shared, _, _) = run_with();
    (run, shared)
}

fn run_with() -> (Run, Arc<Mutex<Shared>>, Arc<AtomicBool>, Arc<Bell>) {
    let shared = Arc::new(Mutex::new(Shared::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let bell = Arc::new(Bell::default());
    let run = Run {
        superseder: super::super::Superseder::default(),
        shared: shared.clone(),
        stop: stop.clone(),
        bell: bell.clone(),
        clock: Arc::new(crate::env::ManualClock::new(crate::time::Timestamp(0))),
        tuning: fast(),
    };
    (run, shared, stop, bell)
}

/// Runs `steps` on a thread until `done` holds of the published state, then stops it.
fn run_until(steps: Vec<Step>, done: impl Fn(&Shared) -> bool) -> (Arc<Mutex<Shared>>, Arc<Bell>) {
    let (run, shared, stop, bell) = run_with();
    let mut d = ScriptedDriver::default();
    d.steps.extend(steps);
    let t = std::thread::spawn(move || run.go(Box::new(d)));
    until("the scripted steps never ran", || done(&lock(&shared)));
    stop.store(true, Ordering::SeqCst);
    bell.ring();
    t.join().unwrap();
    (shared, bell)
}

#[test]
fn an_at_once_stall_clears_on_the_next_step_that_succeeds() {
    let file = FileRef {
        kind: kind::LOG_SEGMENT,
        file_id: 1,
    };
    let (shared, _) = run_until(
        vec![Step::Failed(UploadError::LocalHash { file }), Step::Idle],
        |s| s.idle,
    );
    assert_eq!(lock(&shared).stuck, None);
}

#[test]
fn a_stall_keeps_its_first_failure() {
    let file = FileRef {
        kind: kind::LOG_SEGMENT,
        file_id: 1,
    };
    let later = UploadError::MarkerVersion {
        sequence: 1,
        version: 9,
    };
    let (shared, _) = run_until(
        vec![
            Step::Failed(UploadError::LocalHash { file }),
            Step::Failed(later),
        ],
        |s| s.steps >= 2,
    );
    let s = lock(&shared);
    assert!(
        s.stuck
            .as_ref()
            .is_some_and(|(_, e)| e.contains("recorded hash")),
        "{:?}",
        s.stuck
    );
}

#[test]
fn a_wake_does_not_shorten_a_back_off() {
    let (run, shared, stop, bell) = run_with();
    let mut d = ScriptedDriver::default();
    d.steps.push_back(Step::Retry {
        after: Duration::from_millis(300),
        error: SinkError::Transient { reason: "x".into() },
    });
    let t = std::thread::spawn(move || run.go(Box::new(d)));
    until("never stepped", || lock(&shared).steps >= 1);
    let began = Instant::now();
    while lock(&shared).steps < 2 {
        bell.ring();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        began.elapsed() >= Duration::from_millis(250),
        "{:?}",
        began.elapsed()
    );
    stop.store(true, Ordering::SeqCst);
    bell.ring();
    t.join().unwrap();
}

#[test]
fn a_segment_listed_during_a_retry_wait_is_counted_before_the_next_try() {
    let r = Rig::new();
    let s = open(&r);
    lock(&w(&s).backup.tuning).retry_first = Duration::from_secs(3_600);
    lock(&w(&s).backup.tuning).retry_max = Duration::from_secs(3_600);
    let sink = Arc::new(MemSink::new());
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    sink.kill_at(Some(sink.ops()));
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    emit(&s, a, 0, 0.0);
    r.seal(&s, SRC);
    let shared = w(&s).backup.shared().unwrap();
    until("uploads never failed", || {
        lock(&shared).progress.failing_since.is_some()
    });
    let (steps, failing) = {
        let g = lock(&shared);
        (g.steps, g.progress.failing_since)
    };
    let before = s.stats().backup.queued_files;
    emit(&s, a, 1, 1.0);
    r.seal(&s, SRC);
    until("the queue never grew", || {
        s.stats().backup.queued_files > before
    });
    let g = lock(&shared);
    assert_eq!((g.steps, g.progress.failing_since), (steps, failing));
    assert!(!g.idle);
    drop(g);
    shut(s);
}

#[test]
fn a_stop_ends_a_back_off_at_once() {
    let (run, shared, stop, bell) = run_with();
    let mut d = ScriptedDriver::default();
    d.steps.push_back(Step::Retry {
        after: Duration::from_secs(3_600),
        error: SinkError::Transient { reason: "x".into() },
    });
    let t = std::thread::spawn(move || run.go(Box::new(d)));
    until("never stepped", || lock(&shared).steps >= 1);
    let began = Instant::now();
    stop.store(true, Ordering::SeqCst);
    bell.ring();
    t.join().unwrap();
    assert!(began.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_panic_on_the_thread_is_caught_and_stalls_at_once() {
    let (run, shared) = run_of();
    std::thread::spawn(move || run.go(Box::new(Panics)))
        .join()
        .unwrap();
    let s = lock(&shared);
    let (_, text) = stalled(&s, Duration::ZERO, Duration::from_secs(3_600)).unwrap();
    assert_eq!(text, "boom");
}

#[test]
fn the_thread_publishes_each_step_and_stops_for_good_when_superseded() {
    let (run, shared) = run_of();
    let mut d = ScriptedDriver::default();
    d.progress.uploaded_files = 3;
    d.steps.push_back(Step::Progress);
    d.steps
        .push_back(Step::Failed(UploadError::Superseded { by: 2 }));
    d.steps.push_back(Step::Progress);
    std::thread::spawn(move || run.go(Box::new(d)))
        .join()
        .unwrap();
    let s = lock(&shared);
    assert_eq!(s.steps, 2);
    assert_eq!(s.progress.uploaded_files, 3);
    assert!(s.stuck.is_none());
}

mod alerts;
mod drill;
mod gauge;
mod quarantine;
mod runs;
mod stall;
mod superseded;
mod wiring;

#[test]
fn an_attached_backup_with_no_upload_session_yet_reads_as_holding_release() {
    let g = Gauge::new(Duration::from_secs(60));
    g.attached.store(true, Ordering::SeqCst);
    assert!(g.read(Duration::ZERO).stalled, "Q-11541, Q-12430");
    g.attached.store(false, Ordering::SeqCst);
    assert!(!g.read(Duration::ZERO).stalled);
}
