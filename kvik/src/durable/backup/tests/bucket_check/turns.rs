//! The thread's turns: a repair from a copy, the uploads, the files asked for and the check, each by its own times.

use kvik_backup::envelope::Envelope;

use super::*;
use crate::durable::backup::run::FAIL_SPAWN;

mod copy_wait;

const HOUR_REAL: Duration = Duration::from_secs(3_600);

/// A backed-up store with a compacted file that has a verified copy, its uploads idle; `tune` the thread's times. Its
/// chunk job is off, which else would merge or repair the file beside the thread.
struct Backed {
    r: Rig,
    s: Store,
    sink: Arc<Watch>,
    d: FileDescription,
    good: Vec<u8>,
}

fn backed(tune: impl FnOnce(&mut Tuning)) -> Backed {
    let r = Rig::new();
    let s = open_with(&r, compaction_on);
    let sink = Arc::new(Watch::default());
    ingest(&r, &s, 6, 2);
    until_published(&r, &s, 0);
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    shut(s);
    let s = open(&r);
    tune(&mut lock(&w(&s).backup.tuning));
    attach(&s, sink.clone()).unwrap();
    wait_idle(&s);
    let c = catalogue(&s);
    let copied = |e: &&kvik_files::catalogue::FileEntry| {
        e.description.kind == kind::COMPACTED && e.deep.is_some()
    };
    let d = c.live().find(copied).unwrap().description.clone();
    let good = r.fs.read(&compacted_path(&d)).unwrap();
    Backed {
        r,
        s,
        sink,
        d,
        good,
    }
}

/// `n` more sealed segments of new facts from `t` on.
fn later(r: &Rig, s: &Store, t: i64, n: i64) {
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    for i in 0..n {
        emit(s, a, t + i, i as f64);
        r.seal(s, SRC);
    }
}

impl Backed {
    fn key(&self) -> String {
        keys(&self.s).file(&self.d, 0)
    }

    fn damage(&self) {
        damage(&self.r, &compacted_path(&self.d));
        let file = (self.d.generation, self.d.file_id);
        w(&self.s)
            .latch
            .mark_damaged(file, "a read met it".to_string());
    }

    fn whole(&self) -> bool {
        self.r.fs.read(&compacted_path(&self.d)).unwrap() == self.good
    }

    fn repaired(&self) {
        until("never repaired", || self.whole());
        until("the finding was never cleared", || {
            catalogue(&self.s).hot_finding(self.d.file_ref()).is_none()
        });
    }

    fn failing(&self) -> bool {
        let shared = w(&self.s).backup.shared().unwrap();
        let s = lock(&shared);
        s.progress.failing_since.is_some()
    }

    /// Sealed facts whose uploads are refused for now, and one of those tried.
    fn stall_uploads(&self) {
        self.sink.refuse(Op::Put, "/log/");
        later(&self.r, &self.s, 1_000, 1);
        until("uploads never failed", || self.failing());
    }

    fn puts(&self) -> usize {
        let calls = lock(&self.sink.calls);
        calls.iter().filter(|(o, _)| *o == Op::Put).count()
    }

    fn status(&self) -> Option<String> {
        let w = w(&self.s);
        w.copy_shared().status(self.d.file_ref(), w.mono())
    }
}

/// Uploads that wait an hour of real time after a refusal.
fn slow_retry(t: &mut Tuning) {
    t.retry_first = HOUR_REAL;
    t.retry_max = HOUR_REAL;
}

#[test]
fn a_repair_runs_while_the_uploads_are_stalled() {
    let b = backed(|_| {});
    b.stall_uploads();
    b.damage();
    b.repaired();
    assert!(b.failing());
    lock(&b.sink.refused).clear();
    wait_idle(&b.s);
    shut(b.s);
}

#[test]
fn a_repair_wake_does_not_retry_a_backed_off_upload() {
    let b = backed(slow_retry);
    b.stall_uploads();
    let puts = b.puts();
    b.damage();
    b.repaired();
    for _ in 0..50 {
        w(&b.s)
            .manifest
            .as_ref()
            .unwrap()
            .slot
            .as_ref()
            .unwrap()
            .moved
            .ring();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(b.puts(), puts);
    shut(b.s);
}

/// The thread waits an hour without a wake, so only the mark can start it.
#[test]
fn a_mark_during_an_upload_back_off_starts_a_repair_at_once() {
    let b = backed(|t| {
        slow_retry(t);
        t.idle_poll = HOUR_REAL;
    });
    b.stall_uploads();
    b.damage();
    b.repaired();
    shut(b.s);
}

#[test]
fn a_repair_is_not_starved_by_a_first_upload() {
    let b = backed(|_| {});
    let c = catalogue(&b.s);
    let known: BTreeSet<FileRef> = segments(&c)
        .iter()
        .map(|e| e.description.file_ref())
        .collect();
    b.sink.hold(Op::Put, "/log/");
    later(&b.r, &b.s, 1_000, 12);
    b.sink.wait_held();
    b.damage();
    let before = lock(&b.sink.calls).len();
    b.sink.free();
    b.repaired();
    wait_idle(&b.s);
    let calls = lock(&b.sink.calls)[before..].to_vec();
    let get = calls.iter().position(|c| *c == (Op::Get, b.key())).unwrap();
    let later = calls[get..].iter().filter(|(o, _)| *o == Op::Put).count();
    let earlier = calls[..get].iter().filter(|(o, _)| *o == Op::Put).count();
    assert!(
        earlier <= 2 && later >= 6,
        "{earlier} before, {later} after"
    );
    let c = catalogue(&b.s);
    let new = segments(&c)
        .iter()
        .filter(|e| !known.contains(&e.description.file_ref()))
        .count();
    assert!(new >= 6, "{new} segments to upload");
    shut(b.s);
}

/// The last segment, damaged before any upload, under whose key its object lies; every upload is refused for now.
#[test]
fn an_unrecorded_object_is_asked_for_beside_a_first_upload() {
    for period in [Some(30 * DAY), None] {
        let r = Rig::new();
        let s = open_with(&r, |mut c| {
            c.scrub.period = period;
            c
        });
        slow_retry(&mut lock(&w(&s).backup.tuning));
        ingest(&r, &s, 6, 2);
        let d = segments(&catalogue(&s)).last().unwrap().description.clone();
        let sink = Arc::new(Watch::default());
        let key = keys(&s).file(&d, 0);
        let plain = r.fs.read(&segment_path(&d)).unwrap();
        let sealed = ChunkedXChaCha::new([7; 32], w(&s).store_id)
            .seal(&key, &plain)
            .unwrap();
        sink.mem.set(&key, &sealed);
        damage(&r, &segment_path(&d));
        append(&s, finding(&d, Found::DamagedOnHot));
        sink.refuse(Op::Put, "/log/");
        attach(&s, sink.clone()).unwrap();
        until("no copy recorded", || copies(&r, d.file_ref()) == 1);
        assert_eq!(answer(&s, d.file_ref()), CopyAnswer::MayCome);
        until("the uploads were never refused", || {
            let shared = w(&s).backup.shared().unwrap();
            lock(&shared).progress.failing_since.is_some()
        });
        assert_eq!(checked(&s).last_pass_completed, None);
        shut(s);
    }
}

#[test]
fn no_repair_runs_while_the_manifest_is_held() {
    let b = backed(|_| {});
    let m = w(&b.s).manifest.as_ref().unwrap();
    let (rebuilds, slot) = (m.rebuilds.clone(), m.slot.clone().unwrap());
    // Each driver given back tells the hold anew.
    let driver = slot.wait().unwrap();
    lock(&rebuilds).holds = true;
    let turns = |n: u64| {
        let steps = || lock(&w(&b.s).backup.shared().unwrap()).steps;
        let was = steps();
        until("the thread stopped turning", || steps() >= was + n);
    };
    // A step under way when the hold came ends first.
    turns(2);
    let calls = lock(&b.sink.calls).len();
    b.damage();
    turns(5);
    assert_eq!(lock(&b.sink.calls).len(), calls, "nothing was asked for");
    assert!(!b.whole());
    lock(&rebuilds).holds = false;
    drop(driver);
    b.repaired();
    shut(b.s);
}

#[test]
fn a_panic_in_a_repair_leaves_the_uploads_running() {
    let b = backed(|_| {});
    b.sink.panics.store(true, Ordering::SeqCst);
    b.stall_uploads();
    b.damage();
    until("the panic was never told", || {
        b.status()
            .is_some_and(|s| s.contains("the repair stopped: no such download"))
    });
    lock(&b.sink.refused).clear();
    wait_idle(&b.s);
    assert!(w(&b.s).copy_shared().has_source(), "other files go on");
    assert_eq!(backup_reason(&b.s), None);
    // With no file in hand nothing says whose fault it was.
    w(&b.s).repairer().panicked("again");
    assert!(!w(&b.s).copy_shared().has_source());
    shut(b.s);
}

fn ends_in_time(what: &'static str, f: impl FnOnce() + Send + 'static) {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        f();
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(30)).expect(what);
}

#[test]
fn shutdown_during_a_fetch_returns() {
    let b = backed(|_| {});
    b.sink.hold(Op::Get, "");
    b.damage();
    b.sink.wait_held();
    let (writer, s) = (w(&b.s).clone(), b.s);
    ends_in_time("shutdown waited on the held download", move || shut(s));
    assert!(!writer.copy_shared().has_source());
}

#[test]
fn the_last_store_handle_dropped_during_a_repair_does_not_hang() {
    let b = backed(|_| {});
    b.sink.hold(Op::Get, "");
    b.damage();
    b.sink.wait_held();
    let shared = w(&b.s).copy_shared().clone();
    let s = b.s;
    ends_in_time("the drop waited on the held download", move || drop(s));
    assert!(!shared.has_source());
}

/// A bucket that looks, at each call, whether a source is set, and at its end whether the attach still counts.
struct Peeks {
    mem: MemSink,
    w: std::sync::Weak<Writer>,
    /// Calls that found a source.
    seen: Arc<AtomicU64>,
    /// Set if the bucket is let go of while the release still counts on it.
    held: Arc<AtomicBool>,
}

impl Peeks {
    fn look(&self) {
        let w = self.w.upgrade().unwrap();
        if w.copy_shared().has_source() {
            self.seen.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl Drop for Peeks {
    fn drop(&mut self) {
        if let Some(w) = self.w.upgrade() {
            let on = w.backup.gauge.attached.load(Ordering::SeqCst);
            self.held.store(on, Ordering::SeqCst);
        }
    }
}

impl BackupSink for Peeks {
    fn put<'a>(&'a self, key: &'a str, bytes: Arc<[u8]>, sha: [u8; 32]) -> SinkFuture<'a, Stored> {
        self.look();
        self.mem.put(key, bytes, sha)
    }
    fn stat<'a>(&'a self, key: &'a str) -> SinkFuture<'a, Option<Stored>> {
        self.look();
        self.mem.stat(key)
    }
    fn get<'a>(&'a self, key: &'a str, r: Option<Range<u64>>) -> SinkFuture<'a, Vec<u8>> {
        self.look();
        self.mem.get(key, r)
    }
    fn list<'a>(&'a self, prefix: &'a str, after: Option<&'a str>) -> SinkFuture<'a, ListPage> {
        self.look();
        self.mem.list(prefix, after)
    }
}

fn peeks(s: &Store) -> (Peeks, Arc<AtomicU64>, Arc<AtomicBool>) {
    let p = Peeks {
        mem: MemSink::new(),
        w: Arc::downgrade(w(s)),
        seen: Arc::default(),
        held: Arc::default(),
    };
    let (seen, held) = (p.seen.clone(), p.held.clone());
    (p, seen, held)
}

#[test]
fn a_refused_bucket_never_becomes_a_source() {
    let r = Rig::new();
    let s = open(&r);
    let (sink, seen, _) = peeks(&s);
    sink.mem.set(&Keys::new([9; 16]).store(), b"x");
    assert!(matches!(
        attach(&s, sink),
        Err(BackupError::Refused(BackupRefusal::OtherStore))
    ));
    assert_eq!(seen.load(Ordering::SeqCst), 0, "during the probe");
    assert!(!w(&s).copy_shared().has_source());
    shut(s);
}

/// The source goes before the release rule reads the store as never attached: a file is then no longer awaited.
#[test]
fn a_failed_spawn_leaves_no_source() {
    let r = Rig::new();
    let s = open(&r);
    let (sink, seen, held) = peeks(&s);
    FAIL_SPAWN.set(true);
    assert!(matches!(
        attach(&s, sink),
        Err(BackupError::Io { op: "spawn", .. })
    ));
    assert_eq!(seen.load(Ordering::SeqCst), 0, "during the probe");
    assert!(
        held.load(Ordering::SeqCst),
        "the source outlived the attach"
    );
    assert!(!w(&s).copy_shared().has_source());
    assert!(!w(&s).backup.gauge.attached.load(Ordering::SeqCst));
    // A mark rings nothing any more, and a later attach sets the source again.
    attach(&s, MemSink::new()).unwrap();
    assert!(w(&s).copy_shared().has_source());
    shut(s);
}

#[test]
fn a_superseded_store_has_no_source() {
    let b = backed(|_| {});
    let key = keys(&b.s).claim(1);
    b.sink.mem.set(&key, &superseded::sealed_claim(&b.s, 1));
    later(&b.r, &b.s, 1_000, 1);
    until("the thread never ended", || {
        lock(&w(&b.s).backup.shared().unwrap()).ended
    });
    assert!(!w(&b.s).copy_shared().has_source());
    let gets = b.sink.count(Op::Get, &b.key());
    b.damage();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(b.sink.count(Op::Get, &b.key()), gets);
    drop(b.s);
}
