//! The cost of one acknowledged call on the writer's threads with no one else waiting (Q-3240): the
//! file operations and the wakes, both as exact counts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use kvik_log::content::Item;
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::{DirEntry, Fs, FsFile, MemFs, OpenMode};
use kvik_log::store::{NewStore, StoreDir};
use kvik_log::writer::{Clock, Log, LogWriter, Wakes, WriterConfig};

const T0: i64 = 1_767_225_600_000_000_000;

/// Counts every file-system operation by name; the next batch write on `kvik-writer` can be held.
#[derive(Debug, Default)]
struct Counting {
    inner: MemFs,
    ops: Arc<Mutex<BTreeMap<&'static str, u64>>>,
    gate: Arc<Gate>,
}

#[derive(Debug, Default)]
struct Gate {
    state: Mutex<(bool, bool)>,
    cv: Condvar,
    /// Every sync fails while set.
    fail_sync: std::sync::atomic::AtomicBool,
}

impl Gate {
    /// Holds the writer at its next write until [`Gate::release`].
    fn arm(&self) {
        *self.state.lock().unwrap() = (true, false);
    }
    fn held(&self) {
        let s = self.state.lock().unwrap();
        drop(self.cv.wait_while(s, |s| !s.1).unwrap());
    }
    fn release(&self) {
        *self.state.lock().unwrap() = (false, false);
        self.cv.notify_all();
    }
    fn pass(&self) {
        if std::thread::current().name() != Some("kvik-writer") {
            return;
        }
        let mut s = self.state.lock().unwrap();
        if s.0 {
            s.1 = true;
            self.cv.notify_all();
            drop(self.cv.wait_while(s, |s| s.0).unwrap());
        }
    }
}

impl Counting {
    fn count(ops: &Mutex<BTreeMap<&'static str, u64>>, op: &'static str) {
        *ops.lock().unwrap().entry(op).or_insert(0) += 1;
    }
    fn take(&self) -> BTreeMap<&'static str, u64> {
        std::mem::take(&mut *self.ops.lock().unwrap())
    }
}

#[derive(Debug)]
struct CountingFile {
    inner: Box<dyn FsFile>,
    ops: Arc<Mutex<BTreeMap<&'static str, u64>>>,
    gate: Arc<Gate>,
}

impl Drop for CountingFile {
    fn drop(&mut self) {
        Counting::count(&self.ops, "close");
    }
}

impl FsFile for CountingFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        Counting::count(&self.ops, "read_at");
        self.inner.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
        Counting::count(&self.ops, "write_at");
        self.gate.pass();
        self.inner.write_at(buf, offset)
    }
    fn sync_data(&self) -> std::io::Result<()> {
        Counting::count(&self.ops, "sync_data");
        if self
            .gate
            .fail_sync
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(std::io::Error::other("injected"));
        }
        self.inner.sync_data()
    }
    fn sync_all(&self) -> std::io::Result<()> {
        Counting::count(&self.ops, "sync_all");
        self.inner.sync_all()
    }
    fn set_len(&self, len: u64) -> std::io::Result<()> {
        Counting::count(&self.ops, "set_len");
        self.inner.set_len(len)
    }
    fn len(&self) -> std::io::Result<u64> {
        Counting::count(&self.ops, "len");
        self.inner.len()
    }
    fn try_lock_exclusive(&self) -> std::io::Result<bool> {
        Counting::count(&self.ops, "try_lock_exclusive");
        self.inner.try_lock_exclusive()
    }
    fn identity(&self) -> std::io::Result<Option<kvik_log::fs::FileIdentity>> {
        Counting::count(&self.ops, "identity");
        self.inner.identity()
    }
}

impl Fs for Counting {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        Counting::count(&self.ops, "open");
        Ok(Box::new(CountingFile {
            inner: self.inner.open(path, mode)?,
            ops: self.ops.clone(),
            gate: self.gate.clone(),
        }))
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        Counting::count(&self.ops, "create_dir_all");
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        Counting::count(&self.ops, "read_dir");
        self.inner.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        Counting::count(&self.ops, "rename");
        self.inner.rename(from, to)
    }
    fn rename_new(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        Counting::count(&self.ops, "rename");
        self.inner.rename_new(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        Counting::count(&self.ops, "remove_file");
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        Counting::count(&self.ops, "sync_dir");
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> std::io::Result<kvik_log::fs::Space> {
        Counting::count(&self.ops, "free_space");
        self.inner.space(path)
    }
}

/// Moved by hand, 50 ms before each call and never a second in all: a sync is due at each call, and no timer of the
/// writer (the mark timer, the free-space check) falls due in a counted one.
#[derive(Debug, Default)]
struct Manual(Mutex<Duration>);

impl Manual {
    fn step(&self) {
        *self.0.lock().unwrap() += Duration::from_millis(50);
    }
}

impl Clock for Manual {
    fn monotonic(&self) -> Duration {
        *self.0.lock().unwrap()
    }
    fn wall(&self) -> i64 {
        T0 + self.monotonic().as_nanos() as i64
    }
}

#[derive(Debug, Default)]
struct Woken {
    count: Mutex<u64>,
    cv: Condvar,
}

impl Woken {
    /// Blocks until woken at least once, at most 20 s.
    fn wait(&self) {
        let c = self.count.lock().unwrap();
        let (c, _) = self
            .cv
            .wait_timeout_while(c, Duration::from_secs(20), |c| *c == 0)
            .unwrap();
        assert!(*c > 0, "never acknowledged");
    }
}

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        *self.count.lock().unwrap() += 1;
        self.cv.notify_all();
    }
}

fn fact(i: i64) -> Item {
    Item::Fact(FactRow {
        series_id: 1,
        t: T0 + i,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: Value::F64(i as u64),
        changed_at: None,
    })
}

fn start(fs: Arc<Counting>, clock: Arc<Manual>) -> Log {
    start_with(fs, clock, 65_536)
}

fn start_with(fs: Arc<Counting>, clock: Arc<Manual>, ingest_queue: usize) -> Log {
    let new = NewStore {
        store_id: [9; 16],
        created_at: T0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "kvik test".into(),
    };
    let store = StoreDir::open(fs, &PathBuf::from("s"), Some(&new)).unwrap();
    let cfg = WriterConfig {
        segment_size: 1 << 20,
        disk_critical: 0,
        disk_low_bytes: 0,
        relaxed_limits: true,
        ingest_queue,
        ..WriterConfig::default()
    };
    let w = LogWriter::open(store, cfg, Some([5; 16]), Duration::ZERO, T0).unwrap();
    Log::start(w, clock).unwrap()
}

/// Waits until the writer has published a turn with nothing queued and no file operation for `quiet`.
fn settle(log: &Log, fs: &Counting, quiet: Duration) {
    let start = Instant::now();
    loop {
        let before = (log.stats().durable, fs.ops.lock().unwrap().clone());
        std::thread::sleep(quiet);
        if log.queue_depth() == 0 && before == (log.stats().durable, fs.ops.lock().unwrap().clone())
        {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the log never went quiet"
        );
    }
}

fn diff(after: Wakes, before: Wakes) -> Wakes {
    Wakes {
        writer: after.writer - before.writer,
        room: after.room - before.room,
        maint: after.maint - before.maint,
        progress: after.progress - before.progress,
        ack: after.ack - before.ack,
        changed: after.changed - before.changed,
    }
}

/// One call awaited through its waker, the writer held in its batch write until the waker is registered.
fn one_call(
    log: &Log,
    fs: &Counting,
    clock: &Manual,
    i: i64,
) -> (BTreeMap<&'static str, u64>, Wakes) {
    settle(log, fs, Duration::from_millis(100));
    clock.step();
    fs.take();
    let before = log.watch().wakes();
    fs.gate.arm();
    let mut pending = pin!(log.submit(vec![fact(i)]).unwrap());
    fs.gate.held();
    let woken = Arc::new(Woken::default());
    let waker = Waker::from(woken.clone());
    assert!(
        pending
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    fs.gate.release();
    woken.wait();
    let Poll::Ready(r) = pending.as_mut().poll(&mut Context::from_waker(&waker)) else {
        panic!("woken but not ready");
    };
    r.unwrap();
    settle(log, fs, Duration::from_millis(100));
    (fs.take(), diff(log.watch().wakes(), before))
}

#[test]
fn w1_a_single_reading_call_writes_the_batch_and_the_mark_slot_and_syncs_once() {
    let fs = Arc::new(Counting::default());
    let clock = Arc::new(Manual::default());
    let log = start(fs.clone(), clock.clone());
    for i in 0..3 {
        clock.step();
        log.submit(vec![fact(i)]).unwrap().wait().unwrap();
    }
    for i in 3..8 {
        let (ops, _) = one_call(&log, &fs, &clock, i);
        assert_eq!(
            ops,
            BTreeMap::from([("sync_data", 1), ("write_at", 2)]),
            "call {i}"
        );
    }
    log.shutdown().unwrap();
}

#[test]
fn w2_a_single_reading_call_wakes_only_the_writer_and_its_own_caller() {
    let fs = Arc::new(Counting::default());
    let clock = Arc::new(Manual::default());
    let log = start(fs.clone(), clock.clone());
    for i in 0..3 {
        clock.step();
        log.submit(vec![fact(i)]).unwrap().wait().unwrap();
    }
    for i in 3..8 {
        let (_, wakes) = one_call(&log, &fs, &clock, i);
        assert_eq!(
            wakes,
            Wakes {
                writer: 1,
                ack: 1,
                ..Wakes::default()
            },
            "call {i}"
        );
    }
    log.shutdown().unwrap();
}

#[test]
fn w2_a_blocked_caller_is_woken_once_and_a_progress_waiter_once() {
    let fs = Arc::new(Counting::default());
    let clock = Arc::new(Manual::default());
    let log = Arc::new(start(fs.clone(), clock.clone()));
    clock.step();
    log.submit(vec![fact(0)]).unwrap().wait().unwrap();
    settle(&log, &fs, Duration::from_millis(100));
    let watch = log.watch();
    let seen = watch.wait_progress(0, Duration::ZERO);
    let waiter = std::thread::spawn(move || watch.wait_progress(seen, Duration::from_secs(20)));
    std::thread::sleep(Duration::from_millis(100));
    let before = log.watch().wakes();
    clock.step();
    fs.gate.arm();
    let pending = log.submit(vec![fact(1)]).unwrap();
    fs.gate.held();
    let caller = std::thread::spawn(move || pending.wait());
    std::thread::sleep(Duration::from_millis(100));
    fs.gate.release();
    caller.join().unwrap().unwrap();
    assert!(waiter.join().unwrap() > seen);
    settle(&log, &fs, Duration::from_millis(100));
    assert_eq!(
        diff(log.watch().wakes(), before),
        Wakes {
            writer: 1,
            ack: 1,
            progress: 1,
            ..Wakes::default()
        }
    );
    Arc::into_inner(log).unwrap().shutdown().unwrap();
}

#[test]
fn a_call_queued_during_the_writers_turn_does_not_wake_it_and_a_caller_waiting_for_room_is_woken() {
    let fs = Arc::new(Counting::default());
    let clock = Arc::new(Manual::default());
    let log = Arc::new(start_with(fs.clone(), clock.clone(), 1));
    clock.step();
    log.submit(vec![fact(0)]).unwrap().wait().unwrap();
    settle(&log, &fs, Duration::from_millis(100));
    clock.step();
    fs.gate.arm();
    let first = log.submit(vec![fact(1)]).unwrap();
    fs.gate.held();
    let before = log.watch().wakes();
    let second = log.submit(vec![fact(2)]).unwrap();
    assert_eq!(
        diff(log.watch().wakes(), before).writer,
        0,
        "the writer, in its turn, finds the second call without a wake"
    );
    let full = log.clone();
    let third = std::thread::spawn(move || full.submit(vec![fact(3)]).unwrap().wait());
    std::thread::sleep(Duration::from_millis(100));
    fs.gate.release();
    first.wait().unwrap();
    second.wait().unwrap();
    third.join().unwrap().unwrap();
    assert!(
        diff(log.watch().wakes(), before).room >= 1,
        "the caller waiting for room was woken"
    );
    Arc::into_inner(log).unwrap().shutdown().unwrap();
}

#[test]
fn a_change_waker_is_woken_at_a_fault_and_at_the_stop_and_at_no_call() {
    let fs = Arc::new(Counting::default());
    let clock = Arc::new(Manual::default());
    let log = start(fs.clone(), clock.clone());
    let woken = Arc::new(Woken::default());
    let watch = log.watch();
    watch.on_change(Waker::from(woken.clone()));
    let before = watch.wakes();
    for i in 0..50 {
        clock.step();
        log.submit(vec![fact(i)]).unwrap().wait().unwrap();
    }
    settle(&log, &fs, Duration::from_millis(100));
    assert_eq!(
        diff(watch.wakes(), before).changed,
        0,
        "change wakes for 50 calls"
    );
    assert_eq!(*woken.count.lock().unwrap(), 0);
    fs.gate
        .fail_sync
        .store(true, std::sync::atomic::Ordering::SeqCst);
    clock.step();
    assert!(log.submit(vec![fact(50)]).unwrap().wait().is_err());
    woken.wait();
    for i in 51..55 {
        clock.step();
        let _ = log.submit(vec![fact(i)]).map(|p| p.wait());
    }
    settle(&log, &fs, Duration::from_millis(100));
    assert_eq!(
        diff(watch.wakes(), before).changed,
        1,
        "change wakes for one fault"
    );
    let _ = log.shutdown();
    assert_eq!(
        diff(watch.wakes(), before).changed,
        2,
        "change wakes for the fault and the stop"
    );
    assert_eq!(*woken.count.lock().unwrap(), 2);
}

#[test]
fn a_change_waker_taken_off_is_not_woken() {
    let fs = Arc::new(Counting::default());
    let clock = Arc::new(Manual::default());
    let log = start(fs.clone(), clock.clone());
    let woken = Arc::new(Woken::default());
    let watch = log.watch();
    let id = watch.on_change(Waker::from(woken.clone()));
    watch.off_change(id);
    log.shutdown().unwrap();
    assert_eq!(*woken.count.lock().unwrap(), 0);
}
