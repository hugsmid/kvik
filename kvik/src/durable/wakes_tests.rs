//! One acknowledged single-reading emit on the durable backend, with no consumer, live session or reader (Q-3240):
//! its file operations by thread and its wakes, as exact counts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use kvik_log::fs::{DirEntry, FileIdentity, Fs, FsFile, MemFs, OpenMode};
use kvik_log::writer::Wakes;

use crate::config::{LogConfig, MarkSync, StoreConfig};
use crate::durable::completion::Emitted;
use crate::durable::{LOG_ON_ENV_CLOCK, Writer, deliver};
use crate::env::{Env, ManualClock};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Intent, Reading, SeriesId, Value};

pub(super) type Ops = Arc<Mutex<BTreeMap<(String, &'static str), u64>>>;

fn count(ops: &Ops, op: &'static str) {
    let name = std::thread::current()
        .name()
        .unwrap_or("caller")
        .to_string();
    *ops.lock().unwrap().entry((name, op)).or_insert(0) += 1;
}

/// Holds `kvik-writer` at its next write once armed, until released.
#[derive(Debug, Default)]
struct Gate {
    state: Mutex<(bool, bool)>,
    cv: Condvar,
}

impl Gate {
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

#[derive(Debug, Default)]
pub(super) struct Counting {
    inner: MemFs,
    pub(super) ops: Ops,
    gate: Arc<Gate>,
}

#[derive(Debug)]
struct File {
    inner: Box<dyn FsFile>,
    ops: Ops,
    gate: Arc<Gate>,
}

impl Drop for File {
    fn drop(&mut self) {
        count(&self.ops, "close");
    }
}

impl FsFile for File {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        count(&self.ops, "read_at");
        self.inner.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
        count(&self.ops, "write_at");
        self.gate.pass();
        self.inner.write_at(buf, offset)
    }
    fn sync_data(&self) -> std::io::Result<()> {
        count(&self.ops, "sync_data");
        self.inner.sync_data()
    }
    fn sync_all(&self) -> std::io::Result<()> {
        count(&self.ops, "sync_all");
        self.inner.sync_all()
    }
    fn set_len(&self, len: u64) -> std::io::Result<()> {
        count(&self.ops, "set_len");
        self.inner.set_len(len)
    }
    fn len(&self) -> std::io::Result<u64> {
        count(&self.ops, "len");
        self.inner.len()
    }
    fn try_lock_exclusive(&self) -> std::io::Result<bool> {
        count(&self.ops, "try_lock_exclusive");
        self.inner.try_lock_exclusive()
    }
    fn identity(&self) -> std::io::Result<Option<FileIdentity>> {
        count(&self.ops, "identity");
        self.inner.identity()
    }
}

impl Fs for Counting {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        count(&self.ops, "open");
        Ok(Box::new(File {
            inner: self.inner.open(path, mode)?,
            ops: self.ops.clone(),
            gate: self.gate.clone(),
        }))
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        count(&self.ops, "create_dir_all");
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        count(&self.ops, "read_dir");
        self.inner.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        count(&self.ops, "rename");
        self.inner.rename(from, to)
    }
    fn rename_new(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        count(&self.ops, "rename");
        self.inner.rename_new(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        count(&self.ops, "remove_file");
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        count(&self.ops, "sync_dir");
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> std::io::Result<kvik_log::fs::Space> {
        count(&self.ops, "free_space");
        self.inner.space(path)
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

pub(super) struct Rig {
    pub(super) fs: Arc<Counting>,
    /// Moved 50 ms before each call and never a second in all: a sync is due at each call, and no timer of the
    /// writer (the mark timer, the free-space check) falls due in a counted one. The log's timers run on it, not on
    /// real time, however long a call takes.
    pub(super) clock: ManualClock,
    pub(super) w: Arc<Writer>,
    pub(super) id: SeriesId,
    next: i64,
}

impl Rig {
    pub(super) fn open(name: &str, caller: bool) -> Self {
        let fs = Arc::new(Counting::default());
        let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
        let mut env = Env::test(clock.clone());
        env.fs = fs.clone();
        env.background_timers = false;
        let config = StoreConfig::new(PathBuf::from(format!("wakes/{name}")), "Etc/UTC")
            .create_if_missing(true)
            .log(LogConfig {
                segment_size: 16 << 20,
                commit_on_caller: caller,
                // The monotonic clock runs in real time: with the caller committing, the first commit after a timed
                // mark sync wakes the writer for the mark's deadline (Q-3207 C-3), so that sync falls in the warm-up.
                mark_sync: if caller {
                    MarkSync::Interval(Duration::from_secs(3600))
                } else {
                    LogConfig::default().mark_sync
                },
                ..LogConfig::default()
            })
            .env(env);
        // No idle read-back of the deliverer falls in a counted call (Q-1490); that read is the deliverer's.
        deliver::IDLE_READ_AT_OPEN.set(Some(Duration::from_secs(3600)));
        LOG_ON_ENV_CLOCK.set(true);
        let w = Writer::open(&config).unwrap();
        LOG_ON_ENV_CLOCK.set(false);
        deliver::IDLE_READ_AT_OPEN.set(None);
        let spec = SeriesSpec::new(
            "a/b/c",
            Kind::Gauge {
                value: ValueType::F64,
            },
            "W",
        );
        let id = w.define(&spec).unwrap();
        let mut rig = Rig {
            fs,
            clock,
            w,
            id,
            next: 0,
        };
        for _ in 0..3 {
            rig.call(false);
        }
        rig
    }

    fn reading(&mut self) -> Reading {
        self.next += 1;
        let now = self.w.env.clock.wall();
        Reading::new(
            self.id,
            crate::time::Timestamp(now.0 - 1_000_000_000 + self.next),
            Value::F64(self.next as f64),
        )
    }

    fn wakes(&self) -> Wakes {
        self.w.log().as_ref().unwrap().watch().wakes()
    }

    fn ops(&self) -> BTreeMap<(String, &'static str), u64> {
        self.fs.ops.lock().unwrap().clone()
    }

    /// Waits until nothing is queued and no file operation or wake has happened for 100 ms.
    pub(super) fn settle(&self) {
        let start = Instant::now();
        loop {
            let before = (self.ops(), self.wakes());
            std::thread::sleep(Duration::from_millis(100));
            let depth = self.w.log().as_ref().unwrap().queue_depth();
            if depth == 0 && before == (self.ops(), self.wakes()) {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "never quiet");
        }
    }

    /// One call, awaited through a waker registered while the writer is held in its batch write when `held`.
    pub(super) fn call(&mut self, held: bool) -> (BTreeMap<(String, &'static str), u64>, Wakes) {
        self.call_after(held, Duration::ZERO)
    }

    /// [`Rig::call`] with `pause` of real time inside the counted window, before the emit.
    fn call_after(
        &mut self,
        held: bool,
        pause: Duration,
    ) -> (BTreeMap<(String, &'static str), u64>, Wakes) {
        self.settle();
        self.clock.advance(Duration::from_millis(50));
        let before = self.wakes();
        self.fs.ops.lock().unwrap().clear();
        std::thread::sleep(pause);
        if held {
            self.fs.gate.arm();
        }
        let r = self.reading();
        let Emitted::Queued(mut q) = self.w.emit(&[r], Intent::Normal, true).unwrap() else {
            panic!("a new reading is queued");
        };
        if held {
            self.fs.gate.held();
        }
        let woken = Arc::new(Woken::default());
        let waker = Waker::from(woken.clone());
        let mut cx = Context::from_waker(&waker);
        let first = q.poll(&mut cx);
        if held {
            assert!(first.is_pending());
            self.fs.gate.release();
        }
        let start = Instant::now();
        let r = loop {
            if let Poll::Ready(r) = q.poll(&mut cx) {
                break r;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "never acknowledged"
            );
            woken.wait();
        };
        q.finish(r).unwrap();
        self.settle();
        let wakes = self.wakes();
        let after = Wakes {
            writer: wakes.writer - before.writer,
            room: wakes.room - before.room,
            maint: wakes.maint - before.maint,
            progress: wakes.progress - before.progress,
            ack: wakes.ack - before.ack,
            changed: wakes.changed - before.changed,
        };
        (std::mem::take(&mut *self.fs.ops.lock().unwrap()), after)
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.w.shutdown();
    }
}

fn key(thread: &str, op: &'static str) -> (String, &'static str) {
    (thread.to_string(), op)
}

#[test]
fn w1_a_single_reading_emit_writes_the_batch_and_the_mark_slot_and_syncs_once_on_the_writer() {
    let mut rig = Rig::open("w1", false);
    for i in 0..5 {
        let (ops, _) = rig.call(true);
        assert_eq!(
            ops,
            BTreeMap::from([
                (key("kvik-writer", "sync_data"), 1),
                (key("kvik-writer", "write_at"), 2),
            ]),
            "call {i}"
        );
    }
}

/// The mark timer and the free-space check are once a second (`log.mark_sync`, `DISK_CHECK_INTERVAL`); on real time
/// they fall due inside a counted call that spans a second.
#[test]
fn w1_and_w2_hold_when_a_counted_call_spans_more_than_a_second_of_real_time() {
    let mut rig = Rig::open("w1-slow", false);
    let (ops, wakes) = rig.call_after(true, Duration::from_millis(1100));
    assert_eq!(
        ops,
        BTreeMap::from([
            (key("kvik-writer", "sync_data"), 1),
            (key("kvik-writer", "write_at"), 2),
        ])
    );
    assert_eq!(
        wakes,
        Wakes {
            writer: 1,
            ack: 1,
            ..Wakes::default()
        }
    );
}

/// With no consumer `kvik-deliver` waits on its own condition, not on the writer's progress (Q-3270): no progress
/// waiter is left to wake, and a commit raises no change.
#[test]
fn w2_a_single_reading_emit_wakes_the_writer_and_its_caller_only() {
    let mut rig = Rig::open("w2", false);
    for i in 0..5 {
        let (_, wakes) = rig.call(true);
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
}

/// The caller's own thread, as the counts name it.
fn me() -> String {
    std::thread::current()
        .name()
        .unwrap_or("caller")
        .to_string()
}

#[test]
fn w1_with_commit_on_caller_the_single_reading_emit_writes_and_syncs_on_its_caller() {
    let mut rig = Rig::open("w1c", true);
    for i in 0..5 {
        let (mut ops, _) = rig.call(false);
        // The free-space check, due once a second of the clock, which runs in real time, falls in whichever turn
        // runs next; with no writer timer in these calls that is a caller's.
        let checks = ops.remove(&(me(), "free_space")).unwrap_or(0);
        assert!(checks <= 1, "call {i}: {checks} free-space checks");
        assert_eq!(
            ops,
            BTreeMap::from([((me(), "sync_data"), 1), ((me(), "write_at"), 2)]),
            "call {i}"
        );
    }
}

/// Q-3207 C-3: the caller completes its own call. The one acknowledgement wake is its completion's resolver, run
/// on the caller's own thread inside the drive.
#[test]
fn w2_with_commit_on_caller_a_single_reading_emit_wakes_not_the_writer_and_only_its_own_resolver() {
    let mut rig = Rig::open("w2c", true);
    for i in 0..5 {
        let (_, wakes) = rig.call(false);
        assert_eq!(
            wakes,
            Wakes {
                ack: 1,
                ..Wakes::default()
            },
            "call {i}"
        );
    }
}
