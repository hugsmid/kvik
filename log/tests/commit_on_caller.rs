//! Commits on the calling thread (`log.commit_on_caller`, Q-3207): the same file operations as the
//! writer thread alone (C-1), statistics before acknowledgements (C-2), the writer's wakes (C-3), a panic in a
//! caller's turn (C-4), shutdown, read-only, crash points and pacing in both modes.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use kvik_log::content::Item;
use kvik_log::entries::Entry;
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::{DirEntry, FileIdentity, Fs, FsFile, MemFs, OpenMode};
use kvik_log::store::{NewStore, StoreDir};
use kvik_log::writer::{
    Ack, Clock, CommitError, Log, LogWriter, MarkSync, Pending, SYNC_BURST, SubmitError,
    WriterConfig,
};
use proptest::prelude::*;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Wake, Waker};

const STORE_ID: [u8; 16] = [7; 16];
const T0: i64 = 1_767_225_600_000_000_000;

fn new_store() -> NewStore {
    NewStore {
        store_id: STORE_ID,
        created_at: T0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "kvik test".into(),
    }
}

fn cfg(caller: bool) -> WriterConfig {
    WriterConfig {
        segment_size: 1 << 20,
        max_batch_bytes: 4 << 10,
        disk_critical: 0,
        disk_low_bytes: 0,
        relaxed_limits: true,
        commit_on_caller: caller,
        ..WriterConfig::default()
    }
}

fn fact(series: u32, i: i64) -> Item {
    Item::Fact(FactRow {
        series_id: series,
        t: T0 + i,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: Value::F64(i as u64),
        changed_at: None,
    })
}

/// A clock moved only by the test.
#[derive(Debug, Default)]
struct Manual(Mutex<Duration>);

impl Manual {
    fn advance(&self, d: Duration) {
        *self.0.lock().unwrap() += d;
    }
}

impl Clock for Manual {
    fn monotonic(&self) -> Duration {
        *self.0.lock().unwrap()
    }
    fn wall(&self) -> i64 {
        T0 + self.0.lock().unwrap().as_nanos() as i64
    }
}

/// One file operation as the log issued it: what, where, and a hash of the bytes written.
type Op = (&'static str, PathBuf, u64, u64);

/// Records every operation not issued on `kvik-maint`, whose work runs beside the turns in either mode.
#[derive(Debug, Default, Clone)]
struct Recording {
    inner: MemFs,
    ops: Arc<Mutex<Vec<Op>>>,
}

fn record(ops: &Mutex<Vec<Op>>, op: &'static str, path: &Path, a: u64, b: u64) {
    if std::thread::current().name() != Some("kvik-maint") {
        ops.lock().unwrap().push((op, path.to_path_buf(), a, b));
    }
}

#[derive(Debug)]
struct File {
    inner: Box<dyn FsFile>,
    path: PathBuf,
    ops: Arc<Mutex<Vec<Op>>>,
}

impl FsFile for File {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        record(&self.ops, "read_at", &self.path, offset, buf.len() as u64);
        self.inner.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
        let mut h = DefaultHasher::new();
        buf.hash(&mut h);
        record(&self.ops, "write_at", &self.path, offset, h.finish());
        self.inner.write_at(buf, offset)
    }
    fn sync_data(&self) -> std::io::Result<()> {
        record(&self.ops, "sync_data", &self.path, 0, 0);
        self.inner.sync_data()
    }
    fn sync_all(&self) -> std::io::Result<()> {
        record(&self.ops, "sync_all", &self.path, 0, 0);
        self.inner.sync_all()
    }
    fn set_len(&self, len: u64) -> std::io::Result<()> {
        record(&self.ops, "set_len", &self.path, len, 0);
        self.inner.set_len(len)
    }
    fn len(&self) -> std::io::Result<u64> {
        record(&self.ops, "len", &self.path, 0, 0);
        self.inner.len()
    }
    fn try_lock_exclusive(&self) -> std::io::Result<bool> {
        record(&self.ops, "try_lock_exclusive", &self.path, 0, 0);
        self.inner.try_lock_exclusive()
    }
    fn identity(&self) -> std::io::Result<Option<FileIdentity>> {
        record(&self.ops, "identity", &self.path, 0, 0);
        self.inner.identity()
    }
}

impl Fs for Recording {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        record(&self.ops, "open", path, 0, 0);
        Ok(Box::new(File {
            inner: self.inner.open(path, mode)?,
            path: path.to_path_buf(),
            ops: self.ops.clone(),
        }))
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        record(&self.ops, "create_dir_all", path, 0, 0);
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        record(&self.ops, "read_dir", path, 0, 0);
        self.inner.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        record(&self.ops, "rename", to, 0, 0);
        self.inner.rename(from, to)
    }
    fn rename_new(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        record(&self.ops, "rename", to, 0, 0);
        self.inner.rename_new(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        record(&self.ops, "remove_file", path, 0, 0);
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        record(&self.ops, "sync_dir", path, 0, 0);
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> std::io::Result<kvik_log::fs::Space> {
        record(&self.ops, "free_space", path, 0, 0);
        self.inner.space(path)
    }
}

fn start_on(fs: Arc<dyn Fs>, cfg: WriterConfig, clock: Arc<dyn Clock>) -> Log {
    let store = StoreDir::open(fs, Path::new("store"), Some(&new_store())).unwrap();
    let w = LogWriter::open(store, cfg, Some([5; 16]), Duration::ZERO, T0).unwrap();
    Log::start(w, clock).unwrap()
}

/// Queues a call as `Writer::emit` does: driven in caller mode, then driven; plainly queued otherwise.
fn emit(log: &Log, items: Vec<Item>, caller: bool) -> Result<Pending, SubmitError> {
    if !caller {
        return log.offer(items);
    }
    let p = log.offer_driven(items)?;
    log.drive(&p.handle());
    Ok(p)
}

/// One generated call: its facts, whether it also carries an entry that is not a fact, and the clock's move before
/// it.
#[derive(Clone, Debug)]
struct Call {
    facts: u8,
    alias: bool,
    gap_ms: u64,
}

fn calls() -> impl Strategy<Value = Vec<Call>> {
    let gap = prop_oneof![
        Just(10u64),
        Just(11),
        Just(37),
        Just(400),
        Just(999),
        Just(1000),
        Just(1500),
    ];
    proptest::collection::vec(
        (1u8..=4, proptest::bool::weighted(0.2), gap).prop_map(|(facts, alias, gap_ms)| Call {
            facts,
            alias,
            gap_ms,
        }),
        1..24,
    )
}

/// Runs `calls` one at a time, each awaited, and returns the operations of the turns, from the start to the end of
/// the shutdown, and the acknowledgements.
fn run(calls: &[Call], caller: bool, mark: MarkSync) -> (Vec<Op>, Vec<Ack>) {
    let fs = Recording::default();
    let clock = Arc::new(Manual::default());
    let log = start_on(
        Arc::new(fs.clone()),
        WriterConfig {
            mark_sync: mark,
            ..cfg(caller)
        },
        clock.clone(),
    );
    // The writer's first turn asks for the next segment, stamped with the clock: before it moves, in either mode.
    log.watch().wait_progress(0, Duration::from_secs(10));
    let mut acks = Vec::new();
    let mut alias = 0;
    for (i, c) in calls.iter().enumerate() {
        clock.advance(Duration::from_millis(c.gap_ms));
        let mut items: Vec<Item> = (0..c.facts)
            .map(|k| fact(1 + u32::from(k % 2), i as i64 * 8 + i64::from(k)))
            .collect();
        if c.alias {
            alias += 1;
            items.push(Item::from(Entry::Alias {
                id: 100 + alias,
                name: format!("s{alias}"),
            }));
        }
        acks.push(emit(&log, items, caller).unwrap().wait().unwrap());
        // The turns due at this instant run before the clock moves, in either mode.
        log.settle_turns();
    }
    log.shutdown().unwrap();
    let ops = fs.ops.lock().unwrap().clone();
    (ops, acks)
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: std::env::var("PROPTEST_CASES").ok().and_then(|c| c.parse().ok()).unwrap_or(64),
        ..ProptestConfig::default()
    })]

    /// C-1: for the same calls, a caller's turns issue the same operations, in the same order, with the same bytes,
    /// as the writer thread alone, and the same acknowledgements.
    #[test]
    fn caller_turns_issue_the_writer_threads_operations_in_its_order(
        calls in calls(),
        every in proptest::bool::weighted(0.3),
    ) {
        let mark = if every {
            MarkSync::EveryCommit
        } else {
            MarkSync::Interval(Duration::from_secs(1))
        };
        let (thread_ops, thread_acks) = run(&calls, false, mark);
        let (caller_ops, caller_acks) = run(&calls, true, mark);
        prop_assert_eq!(thread_acks, caller_acks);
        let first = thread_ops.iter().zip(&caller_ops).position(|(a, b)| a != b);
        prop_assert!(
            first.is_none() && thread_ops.len() == caller_ops.len(),
            "first difference at {:?} of {} and {}: thread {:?}, caller {:?}",
            first,
            thread_ops.len(),
            caller_ops.len(),
            first.map(|i| &thread_ops[i.saturating_sub(3)..(i + 4).min(thread_ops.len())]),
            first.map(|i| &caller_ops[i.saturating_sub(3)..(i + 4).min(caller_ops.len())]),
        );
    }
}

#[test]
fn caller_turns_match_the_writer_thread_across_a_mark_timer_and_a_non_fact_entry() {
    let calls = [
        Call {
            facts: 2,
            alias: false,
            gap_ms: 10,
        },
        Call {
            facts: 1,
            alias: true,
            gap_ms: 1500,
        },
        Call {
            facts: 4,
            alias: false,
            gap_ms: 999,
        },
        Call {
            facts: 1,
            alias: false,
            gap_ms: 1,
        },
    ];
    let mark = MarkSync::Interval(Duration::from_secs(1));
    assert_eq!(run(&calls, false, mark), run(&calls, true, mark));
}

/// Waits until `kvik-maint` has created the second segment ahead, its directory synced, whose hand-over wakes the
/// writer once.
fn ahead(fs: &MemFs) {
    let next = PathBuf::from("store/log/00000000-0000000000000002.open");
    assert!(wait_for(|| {
        let ops = fs.ops();
        let file = ops.iter().rposition(|o| o.path == next);
        let dir = ops.iter().rposition(|o| {
            o.op == kvik_log::fs::FaultOp::SyncDir && o.path == Path::new("store/log")
        });
        fs.read_durable(&next).map(|b| b.len()) == Some(1 << 20)
            && matches!((file, dir), (Some(f), Some(d)) if d > f)
    }));
}

fn wait_for(cond: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while !cond() {
        if start.elapsed() > Duration::from_secs(10) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

#[test]
fn a_single_driven_call_is_committed_on_its_caller_and_wakes_no_one() {
    let fs = MemFs::new();
    let clock = Arc::new(Manual::default());
    let log = start_on(Arc::new(fs.clone()), cfg(true), clock.clone());
    emit(&log, vec![fact(1, 100)], true)
        .unwrap()
        .wait()
        .unwrap();
    ahead(&fs);
    // The first commit after a mark sync sets the mark's deadline, earlier than the writer's, and wakes it once.
    clock.advance(Duration::from_millis(10));
    emit(&log, vec![fact(1, 101)], true)
        .unwrap()
        .wait()
        .unwrap();
    let me = std::thread::current().id();
    let on_caller = Arc::new(AtomicBool::new(false));
    let o = on_caller.clone();
    fs.set_sync_hook(Some(Arc::new(move |p: &Path| {
        if p.to_string_lossy().ends_with(".open") && std::thread::current().id() == me {
            o.store(true, Ordering::SeqCst);
        }
    })));
    for i in 0..5 {
        clock.advance(Duration::from_millis(50));
        std::thread::sleep(Duration::from_millis(20));
        log.settle_turns();
        let before = log.watch().wakes();
        let p = log.offer_driven(vec![fact(1, i)]).unwrap();
        log.drive(&p.handle());
        assert_eq!(log.queue_depth(), 0, "call {i} committed in the drive");
        p.wait().unwrap();
        let after = log.watch().wakes();
        assert_eq!(
            after.writer, before.writer,
            "call {i}: the writer is not woken"
        );
        assert_eq!(after.ack, before.ack, "call {i}: its caller is not woken");
    }
    assert!(on_caller.load(Ordering::SeqCst));
    log.shutdown().unwrap();
}

#[test]
fn a_driven_call_is_left_to_the_writer_thread_without_commit_on_caller() {
    let fs = MemFs::new();
    let log = start_on(
        Arc::new(fs.clone()),
        cfg(false),
        Arc::new(kvik_log::writer::SystemClock::default()),
    );
    let me = std::thread::current().id();
    let on_caller = Arc::new(AtomicBool::new(false));
    let o = on_caller.clone();
    fs.set_sync_hook(Some(Arc::new(move |_: &Path| {
        if std::thread::current().id() == me {
            o.store(true, Ordering::SeqCst);
        }
    })));
    for i in 0..5 {
        let p = log.offer_driven(vec![fact(1, i)]).unwrap();
        log.drive(&p.handle());
        p.wait().unwrap();
    }
    assert!(!on_caller.load(Ordering::SeqCst));
    log.shutdown().unwrap();
}

/// Calls queued at one instant until the sync-rate budget holds one: the drive returns with it queued.
fn hold_one(log: &Log, from: i64) -> (Pending, Vec<Pending>, i64) {
    let mut done = Vec::new();
    for i in from..from + 16 {
        let p = log.offer_driven(vec![fact(1, i)]).unwrap();
        log.drive(&p.handle());
        // A writer turn under way (a timer's) may hold the turn as the drive tries; it commits or holds the call alike.
        log.settle_turns();
        if log.queue_depth() > 0 {
            return (p, done, i + 1);
        }
        done.push(p);
    }
    panic!("the budget never held a call");
}

/// Moves the clock a millisecond at a time until `p` resolves; the writer thread commits what a caller left held.
fn advance_until(clock: &Manual, p: Pending) -> Result<Ack, CommitError> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(p.wait()).unwrap());
    let start = Instant::now();
    loop {
        if let Ok(r) = rx.recv_timeout(Duration::from_millis(2)) {
            return r;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "never committed");
        clock.advance(Duration::from_millis(1));
    }
}

#[test]
fn a_caller_turn_that_sets_an_earlier_deadline_wakes_the_writer_which_commits_by_it() {
    let fs = MemFs::new();
    let clock = Arc::new(Manual::default());
    let log = start_on(Arc::new(fs.clone()), cfg(true), clock.clone());
    clock.advance(Duration::from_millis(50));
    emit(&log, vec![fact(1, 0)], true).unwrap().wait().unwrap();
    ahead(&fs);
    // The first commit after the segment's forced mark sync sets the mark's deadline and wakes the writer once.
    clock.advance(Duration::from_millis(50));
    emit(&log, vec![fact(1, 100)], true)
        .unwrap()
        .wait()
        .unwrap();
    std::thread::sleep(Duration::from_millis(50));
    log.settle_turns();
    let before = log.watch().wakes();
    let (held, done, _) = hold_one(&log, 1);
    let woken = log.watch().wakes().writer - before.writer;
    assert_eq!(woken, 1, "one wake, for the held call's deadline");
    for p in done {
        p.wait().unwrap();
    }
    advance_until(&clock, held).unwrap();
    assert_eq!(log.queue_depth(), 0);
    log.shutdown().unwrap();
}

/// Reads the durable position when woken: inside the turn that completes the call it waits for.
struct Seen {
    watch: kvik_log::writer::Watch,
    durable: Mutex<Vec<u64>>,
}

impl Wake for Seen {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        let d = self.watch.durable().sequence;
        self.durable.lock().unwrap().push(d);
    }
}

#[test]
fn statistics_name_a_call_before_its_waker_is_woken_in_both_modes() {
    for caller in [false, true] {
        let clock = Arc::new(Manual::default());
        let log = start_on(Arc::new(MemFs::new()), cfg(caller), clock.clone());
        let mut through_waker = 0;
        for i in 0..12 {
            // Bursts of calls at one instant, so that some are held and completed by a later turn.
            if i % 6 == 0 {
                clock.advance(Duration::from_secs(1));
            }
            let seen = Arc::new(Seen {
                watch: log.watch(),
                durable: Mutex::new(Vec::new()),
            });
            let waker = Waker::from(seen.clone());
            let mut p = pin!(log.offer_driven(vec![fact(1, i)]).unwrap());
            let h = p.handle();
            let mut cx = Context::from_waker(&waker);
            let first = p.as_mut().poll(&mut cx);
            log.drive(&h);
            let r = match first {
                Poll::Ready(r) => r,
                Poll::Pending => loop {
                    if let Poll::Ready(r) = p.as_mut().poll(&mut cx) {
                        break r;
                    }
                    clock.advance(Duration::from_millis(1));
                    std::thread::sleep(Duration::from_millis(1));
                },
            };
            let last = r.unwrap().last.sequence;
            if let Some(d) = seen.durable.lock().unwrap().first() {
                assert!(
                    *d >= last,
                    "caller mode {caller}, call {i}: woken at {d} before {last} was published"
                );
                through_waker += 1;
            }
        }
        assert!(
            through_waker > 0,
            "caller mode {caller}: some call completed through its waker"
        );
        log.shutdown().unwrap();
    }
}

#[test]
fn concurrent_driven_callers_get_dense_positions_and_none_is_stranded() {
    for caller in [false, true] {
        let fs = MemFs::new();
        // No mark timer and no timed seal: only a later call ends the wait of a stranded one.
        let cfg = WriterConfig {
            mark_sync: MarkSync::EveryCommit,
            seal_interval: Duration::from_secs(24 * 3_600),
            ..cfg(caller)
        };
        let log = Arc::new(start_on(
            Arc::new(fs.clone()),
            cfg,
            Arc::new(kvik_log::writer::SystemClock::default()),
        ));
        let (tx, rx) = mpsc::channel();
        // The callers meet after every `BURST` calls, so no later call ends that wait either.
        const BURST: i64 = 5;
        let meet = Arc::new(Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let log = log.clone();
                let tx = tx.clone();
                let meet = meet.clone();
                std::thread::spawn(move || {
                    for i in 0..50 {
                        if i % BURST == 0 {
                            meet.wait();
                        }
                        let n = 1 + (i % 3) as usize;
                        let items = (0..n).map(|k| fact(t + 1, i * 4 + k as i64)).collect();
                        let ack = emit(&log, items, caller).unwrap().wait().unwrap();
                        tx.send((ack, n)).unwrap();
                    }
                })
            })
            .collect();
        drop(tx);
        let mut acks: Vec<(Ack, usize)> = Vec::new();
        while let Ok(a) = rx.recv_timeout(Duration::from_secs(10)) {
            acks.push(a);
        }
        assert_eq!(
            acks.len(),
            400,
            "caller mode {caller}: every call acknowledged"
        );
        for t in threads {
            t.join().unwrap();
        }
        acks.sort_by_key(|(a, _)| a.first);
        let mut next = 1;
        for (a, n) in acks {
            assert_eq!(a.first.sequence, next);
            assert_eq!(a.last.sequence, next + n as u64 - 1);
            next += n as u64;
        }
        assert_eq!(log.stats().durable.sequence, next - 1);
        Arc::try_unwrap(log).unwrap().shutdown().unwrap();
    }
}

#[test]
fn a_panic_in_a_callers_turn_has_the_effect_of_a_writer_panic() {
    let fs = MemFs::new();
    let clock = Arc::new(Manual::default());
    // The writer sleeps to an hour-long mark timer: what the panic does is done before the drive returns.
    let cfg = WriterConfig {
        mark_sync: MarkSync::Interval(Duration::from_secs(3600)),
        ..cfg(true)
    };
    let log = start_on(Arc::new(fs.clone()), cfg, clock.clone());
    clock.advance(Duration::from_millis(50));
    emit(&log, vec![fact(1, 0)], true).unwrap().wait().unwrap();
    ahead(&fs);
    log.settle_turns();
    let me = std::thread::current().id();
    fs.set_sync_hook(Some(Arc::new(move |p: &Path| {
        if std::thread::current().id() == me && p.to_string_lossy().ends_with(".open") {
            panic!("injected panic");
        }
    })));
    clock.advance(Duration::from_millis(50));
    let mut p = pin!(log.offer_driven(vec![fact(1, 1)]).unwrap());
    log.drive(&p.handle());
    assert!(log.fault().is_some(), "read-only as the drive returns");
    let now = p.as_mut().poll(&mut Context::from_waker(Waker::noop()));
    assert_eq!(
        now,
        Poll::Ready(Err(CommitError::OutcomeUnknown)),
        "resolved as the drive returns"
    );
    assert!(matches!(
        log.offer_driven(vec![fact(1, 2)]),
        Err(SubmitError::ReadOnly)
    ));
    assert!(matches!(
        log.submit(vec![fact(1, 3)]),
        Err(SubmitError::ReadOnly)
    ));
    assert!(log.fault().is_some());
    assert!(
        wait_for(|| log.watch().stopped()),
        "the writer thread finds the turn poisoned and stops"
    );
    let joined = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| log.shutdown()));
    assert!(joined.is_err(), "the panic is passed on at the shutdown");
}

#[test]
fn shutdown_commits_queued_calls_and_refuses_later_ones_in_both_modes() {
    for caller in [false, true] {
        let clock = Arc::new(Manual::default());
        let log = start_on(Arc::new(MemFs::new()), cfg(caller), clock.clone());
        clock.advance(Duration::from_millis(50));
        let first = emit(&log, vec![fact(1, 0)], caller).unwrap();
        // Held by the budget in caller mode, or queued for the writer: either way committed by the shutdown.
        let queued: Vec<_> = (1..12)
            .map(|i| emit(&log, vec![fact(1, i)], caller).unwrap())
            .collect();
        let watch = log.watch();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut acks = vec![first.wait()];
            acks.extend(queued.into_iter().map(Pending::wait));
            tx.send(acks).unwrap();
        });
        let stopper = std::thread::spawn(move || log.shutdown());
        // The budget's deadline passes for the writer's last turns.
        while !watch.stopped() {
            clock.advance(Duration::from_millis(5));
            std::thread::sleep(Duration::from_millis(1));
        }
        stopper.join().unwrap().unwrap();
        let acks = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        for (i, a) in acks.iter().enumerate() {
            assert_eq!(
                a.as_ref().map(|a| a.first.sequence),
                Ok(i as u64 + 1),
                "caller mode {caller}"
            );
        }
    }
}

#[test]
fn a_failed_sync_on_a_callers_turn_fails_its_batch_and_turns_the_store_read_only_in_both_modes() {
    for caller in [false, true] {
        let fs = MemFs::new();
        let clock = Arc::new(Manual::default());
        let log = start_on(Arc::new(fs.clone()), cfg(caller), clock.clone());
        clock.advance(Duration::from_millis(50));
        emit(&log, vec![fact(1, 0)], caller)
            .unwrap()
            .wait()
            .unwrap();
        ahead(&fs);
        fs.fail_nth(
            kvik_log::fs::FaultOp::Sync,
            ".open",
            0,
            std::io::ErrorKind::Other,
        );
        clock.advance(Duration::from_millis(50));
        let r = emit(&log, vec![fact(1, 1)], caller).unwrap().wait();
        assert_eq!(r, Err(CommitError::OutcomeUnknown), "caller mode {caller}");
        match emit(&log, vec![fact(1, 2)], caller) {
            Err(SubmitError::ReadOnly) => {}
            Ok(p) => assert_eq!(p.wait(), Err(CommitError::ReadOnly)),
            Err(e) => panic!("{e}"),
        }
        assert!(log.fault().is_some());
        assert!(log.shutdown().is_err());
        let ops = fs.ops();
        let failed = ops.iter().position(|o| !o.ok).unwrap();
        assert_eq!(
            failed,
            ops.len() - 1,
            "caller mode {caller}: no operation after the failed sync: {:?}",
            &ops[failed..]
        );
    }
}

#[test]
fn every_acknowledged_call_survives_a_crash_at_each_operation_in_both_modes() {
    const LAST: usize = 89;
    for caller in [false, true] {
        for n in 0..=LAST {
            let fs = MemFs::new();
            let clock = Arc::new(Manual::default());
            let log = start_on(Arc::new(fs.clone()), cfg(caller), clock.clone());
            fs.crash_after(n);
            let mut acked = 0;
            for i in 0..12 {
                clock.advance(Duration::from_millis(if i % 4 == 3 { 1100 } else { 20 }));
                let Ok(p) = emit(&log, vec![fact(1, i), fact(2, i)], caller) else {
                    break;
                };
                match p.wait() {
                    Ok(a) => acked = a.last.sequence,
                    Err(_) => break,
                }
            }
            let _ = log.shutdown();
            assert!(
                n < LAST || !fs.crashed(),
                "caller mode {caller}: the counts end before the last operation"
            );
            fs.restart();
            let store = StoreDir::open(Arc::new(fs.clone()), Path::new("store"), None).unwrap();
            let w = LogWriter::open(store, cfg(caller), Some([5; 16]), Duration::ZERO, T0).unwrap();
            assert!(
                w.stats().durable.sequence >= acked,
                "caller mode {caller}, crash after {n}: {acked} acknowledged, {:?} recovered",
                w.stats().durable
            );
        }
    }
}

#[test]
fn a_caller_keeps_the_burst_then_leaves_the_next_call_held_until_the_interval_passes() {
    let fs = MemFs::new();
    let clock = Arc::new(Manual::default());
    let log = start_on(Arc::new(fs.clone()), cfg(true), clock.clone());
    emit(&log, vec![fact(2, 0)], true).unwrap().wait().unwrap();
    ahead(&fs);
    for round in 0..3 {
        clock.advance(Duration::from_secs(1));
        std::thread::sleep(Duration::from_millis(50));
        log.settle_turns();
        let syncs = log.stats().syncs;
        let (held, done, _) = hold_one(&log, round * 100);
        assert_eq!(
            done.len() as u64,
            SYNC_BURST,
            "round {round}: the burst, each synced on its caller"
        );
        assert_eq!(log.stats().syncs - syncs, SYNC_BURST);
        for p in done {
            p.wait().unwrap();
        }
        advance_until(&clock, held).unwrap();
        assert_eq!(log.stats().syncs - syncs, SYNC_BURST + 1);
    }
    log.shutdown().unwrap();
}

/// Blocks the `holder` thread inside the completion that wakes it, so that a call can be queued while it holds the
/// turn after its step's last look at the queue.
struct HoldInWaker {
    armed: AtomicBool,
    inside: Mutex<mpsc::Sender<()>>,
    go: Mutex<mpsc::Receiver<()>>,
}

impl Wake for HoldInWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        if std::thread::current().name() == Some("holder")
            && self.armed.swap(false, Ordering::SeqCst)
        {
            self.inside.lock().unwrap().send(()).unwrap();
            self.go.lock().unwrap().recv().unwrap();
        }
    }
}

/// A log whose writer thread sleeps to a deadline far off on the manual clock, with the budget for a burst.
fn asleep(mark: MarkSync) -> (Arc<Log>, Arc<Manual>) {
    let fs = MemFs::new();
    let clock = Arc::new(Manual::default());
    let cfg = WriterConfig {
        mark_sync: mark,
        ..cfg(true)
    };
    let log = Arc::new(start_on(Arc::new(fs.clone()), cfg, clock.clone()));
    clock.advance(Duration::from_millis(50));
    emit(&log, vec![fact(1, 0)], true).unwrap().wait().unwrap();
    ahead(&fs);
    // The first commit after the segment's forced mark sync sets the mark's deadline and wakes the writer.
    clock.advance(Duration::from_millis(50));
    emit(&log, vec![fact(1, 1)], true).unwrap().wait().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    log.settle_turns();
    clock.advance(Duration::from_secs(1));
    (log, clock)
}

/// A waker that holds the `holder` thread the first time it runs there, and the channels that see and release it.
fn hold_in_waker() -> (Waker, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (inside_tx, inside) = mpsc::channel();
    let (go, go_rx) = mpsc::channel();
    let hold = Arc::new(HoldInWaker {
        armed: AtomicBool::new(true),
        inside: Mutex::new(inside_tx),
        go: Mutex::new(go_rx),
    });
    (Waker::from(hold), inside, go)
}

/// Queues and drives a call whose completion runs `waker`.
fn drive_with(log: &Log, item: Item, waker: &Waker) -> Pending {
    let mut p = log.offer_driven(vec![item]).unwrap();
    let _ = pin!(&mut p).poll(&mut Context::from_waker(waker));
    log.drive(&p.handle());
    p
}

/// Waits for `p` with no clock move: only a turn after the hand-over commits it.
fn acked_at_once(p: Pending) -> Result<Result<Ack, CommitError>, mpsc::RecvTimeoutError> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(p.wait()).unwrap());
    rx.recv_timeout(Duration::from_millis(100))
}

#[test]
fn a_call_queued_while_another_caller_holds_the_turn_is_committed_by_that_caller_without_a_timer() {
    for mark in [
        MarkSync::Interval(Duration::from_secs(3600)),
        MarkSync::EveryCommit,
    ] {
        let (log, _clock) = asleep(mark);
        let before = log.watch().wakes().writer;
        let (waker, inside, go) = hold_in_waker();
        let l = log.clone();
        let holder = std::thread::Builder::new()
            .name("holder".into())
            .spawn(move || drive_with(&l, fact(2, 10), &waker).wait().unwrap())
            .unwrap();
        inside
            .recv_timeout(Duration::from_secs(5))
            .expect("the holder is inside its completions");
        let c = log.offer_driven(vec![fact(3, 20)]).unwrap();
        log.drive(&c.handle());
        go.send(()).unwrap();
        let r = acked_at_once(c);
        assert!(
            matches!(r, Ok(Ok(_))),
            "{mark:?}: the call queued during the held turn is acknowledged at once, got {r:?}"
        );
        holder.join().unwrap();
        assert_eq!(
            log.watch().wakes().writer,
            before,
            "{mark:?}: the holder commits it, not the writer thread"
        );
        Arc::try_unwrap(log).unwrap().shutdown().unwrap();
    }
}

#[test]
fn a_call_queued_during_a_callers_last_turn_is_handed_to_the_writer_at_once() {
    for mark in [
        MarkSync::Interval(Duration::from_secs(3600)),
        MarkSync::EveryCommit,
    ] {
        let (log, _clock) = asleep(mark);
        let (first, inside_first, go_first) = hold_in_waker();
        let l = log.clone();
        let holder = std::thread::Builder::new()
            .name("holder".into())
            .spawn(move || drive_with(&l, fact(2, 10), &first).wait().unwrap())
            .unwrap();
        inside_first
            .recv_timeout(Duration::from_secs(5))
            .expect("the holder is inside its own call's completion");
        // Committed by the holder's one turn after its own call, whose completion holds it again.
        let (second, inside_second, go_second) = hold_in_waker();
        let c = drive_with(&log, fact(3, 20), &second);
        go_first.send(()).unwrap();
        inside_second
            .recv_timeout(Duration::from_secs(5))
            .expect("the holder is inside its extra turn's completion");
        let d = log.offer_driven(vec![fact(4, 30)]).unwrap();
        log.drive(&d.handle());
        go_second.send(()).unwrap();
        let r = acked_at_once(d);
        assert!(
            matches!(r, Ok(Ok(_))),
            "{mark:?}: the call left by a holder done with its turns is acknowledged at once, got {r:?}"
        );
        c.wait().unwrap();
        holder.join().unwrap();
        Arc::try_unwrap(log).unwrap().shutdown().unwrap();
    }
}
