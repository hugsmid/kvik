//! The writer on its threads (`kvik-writer`, `kvik-maint`): concurrent callers, back-pressure, a failed sync, and a
//! smoke test on the real file system. Timing is tested on the synchronous core (`tests/writer.rs`); nothing here
//! depends on how long anything takes.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use kvik_log::batch::SegmentIdentity;
use kvik_log::content::{BatchContent, Item};
use kvik_log::entries::{Entry, MarkState};
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::{FaultOp, Fs, MemFs, StdFs};
use kvik_log::mark::read_mark;
use kvik_log::name::SegmentName;
use kvik_log::scan::{ScanLimit, SealState, scan};
use kvik_log::store::{NewStore, StoreDir, StoreError};
use kvik_log::writer::{
    Ack, CommitError, Fault, FaultOp as StopOp, Log, LogWriter, StartRule, SubmitError,
    SystemClock, Wait, WriterConfig,
};

const STORE_ID: [u8; 16] = [3; 16];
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

fn cfg() -> WriterConfig {
    WriterConfig {
        segment_size: 16 << 10,
        max_batch_bytes: 4 << 10,
        disk_critical: 0,
        disk_low_bytes: 0,
        relaxed_limits: true,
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

fn start(fs: Arc<dyn Fs>, dir: &Path, cfg: WriterConfig) -> Log {
    let store = StoreDir::open(fs, dir, Some(&new_store())).unwrap();
    let w = LogWriter::open(store, cfg, Some([5; 16]), Duration::ZERO, T0).unwrap();
    Log::start(w, Arc::new(SystemClock::default())).unwrap()
}

/// Acknowledgements hold dense positions from 1, each call's as long as the call.
fn check_dense(mut acks: Vec<(Ack, usize)>) -> u64 {
    acks.sort_by_key(|(a, _)| a.first);
    let mut next = 1;
    for (a, n) in acks {
        assert_eq!(a.first.sequence, next);
        assert_eq!(a.last.sequence, next + n as u64 - 1);
        next += n as u64;
    }
    next - 1
}

#[test]
fn concurrent_callers_get_dense_positions_and_every_batch_is_on_disk() {
    let fs = MemFs::new();
    let dir = PathBuf::from("store");
    let log = Arc::new(start(Arc::new(fs.clone()), &dir, cfg()));
    let acks = Arc::new(Mutex::new(Vec::new()));
    let threads: Vec<_> = (0..4u32)
        .map(|t| {
            let log = log.clone();
            let acks = acks.clone();
            std::thread::spawn(move || {
                let mut pending = Vec::new();
                for i in 0..150i64 {
                    let mut items: Vec<Item> = (0..1 + i % 3).map(|k| fact(t, i * 4 + k)).collect();
                    if i % 37 == 0 {
                        items.push(Item::from(Entry::Alias {
                            id: t,
                            name: format!("t{t}-{i}"),
                        }));
                    }
                    let n = items.len();
                    pending.push((log.submit(items).unwrap(), n));
                }
                for (p, n) in pending {
                    acks.lock().unwrap().push((p.wait().unwrap(), n));
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let last = check_dense(acks.lock().unwrap().clone());
    let log = Arc::into_inner(log).unwrap();
    assert_eq!(log.stats().durable.sequence, last);
    log.shutdown().unwrap();
    // Every segment reads back completely; sealed ones carry their seal.
    let mut entries = 0;
    let mut sealed = 0;
    for p in fs.paths() {
        let Some(name) = p.file_name().and_then(|n| SegmentName::parse(n.to_str()?)) else {
            continue;
        };
        let bytes = fs.read_durable(&p).unwrap();
        let id = SegmentIdentity {
            store_id: STORE_ID,
            file_id: name.file_id,
            generation: name.generation,
        };
        let r = scan(&bytes, &id, ScanLimit::End).unwrap();
        if name.sealed {
            assert_eq!(r.seal.as_ref().unwrap().state, SealState::Sealed);
            sealed += 1;
        }
        entries += r.batches.iter().map(|b| b.entry_count()).sum::<u64>();
    }
    assert_eq!(entries, last);
    assert!(sealed > 0, "segments rolled and were sealed");
    let mark = read_mark(&fs.read_durable(&dir.join("log/MARK")).unwrap(), &STORE_ID)
        .unwrap()
        .unwrap()
        .1;
    assert_eq!(mark.last_sequence, last, "clean shutdown syncs the mark");
}

#[test]
fn a_full_queue_is_back_pressure_and_try_submit_names_it() {
    let fs = MemFs::new();
    let held = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let gate = Arc::new(Mutex::new(Some((entered_tx, release_rx))));
    let log = start(
        Arc::new(fs.clone()),
        Path::new("store"),
        WriterConfig {
            ingest_queue: 4,
            ..cfg()
        },
    );
    let a0 = log.submit(vec![fact(1, 0)]).unwrap().wait().unwrap();
    // Hold the writer inside its next batch sync.
    let h = held.clone();
    fs.set_sync_hook(Some(Arc::new(move |p: &Path| {
        let writer = std::thread::current().name() == Some("kvik-writer");
        if writer && p.to_string_lossy().ends_with(".open") && !h.swap(true, Ordering::SeqCst) {
            let (entered, release) = gate.lock().unwrap().take().unwrap();
            entered.send(()).unwrap();
            release.recv().unwrap();
        }
    })));
    let first = log.submit(vec![fact(1, 1)]).unwrap();
    entered_rx.recv().unwrap();
    let queued: Vec<_> = (0..4)
        .map(|i| log.try_submit(vec![fact(2, i)]).unwrap())
        .collect();
    assert_eq!(
        log.try_submit(vec![fact(2, 9)]).unwrap_err(),
        SubmitError::Busy(Wait::QueueFull)
    );
    assert_eq!(log.queue_depth(), 4);
    release_tx.send(()).unwrap();
    let mut acks = vec![(a0, 1), (first.wait().unwrap(), 1)];
    acks.extend(queued.into_iter().map(|p| (p.wait().unwrap(), 1)));
    assert_eq!(check_dense(acks), 6);
    fs.set_sync_hook(None);
    log.shutdown().unwrap();
}

struct Unpark(std::thread::Thread);
impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Whether `next`'s file sync succeeded and a directory sync of its directory succeeded after it.
fn created_ahead(ops: &[kvik_log::fs::MemOp], next: &Path) -> bool {
    let Some(synced) = ops
        .iter()
        .position(|o| o.op == FaultOp::Sync && o.ok && o.path == next)
    else {
        return false;
    };
    ops[synced..]
        .iter()
        .any(|o| o.op == FaultOp::SyncDir && o.ok && Some(o.path.as_path()) == next.parent())
}

#[test]
fn a_failed_sync_fails_the_calls_it_covered_and_the_store_turns_read_only() {
    let fs = MemFs::new();
    let log = start(Arc::new(fs.clone()), Path::new("store"), cfg());
    // The acknowledgement is a future that any executor can await.
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut p = pin!(log.submit(vec![fact(1, 0)]).unwrap());
    let ack = loop {
        if let Poll::Ready(r) = p.as_mut().poll(&mut Context::from_waker(&waker)) {
            break r.unwrap();
        }
        std::thread::park_timeout(Duration::from_millis(100));
    };
    assert_eq!(ack.first.sequence, 1);
    // The next segment is created ahead on `kvik-maint`: its file sync, then the directory sync. Wait for both,
    // so the next `.open` sync is the batch's and nothing of the creation can follow the failure.
    let next = PathBuf::from("store/log/00000000-0000000000000002.open");
    while !created_ahead(&fs.ops(), &next) {
        std::thread::sleep(Duration::from_millis(1));
    }
    fs.fail_nth(FaultOp::Sync, ".open", 0, std::io::ErrorKind::Other);
    let r = log.submit(vec![fact(1, 1)]).unwrap().wait();
    assert_eq!(r, Err(CommitError::OutcomeUnknown));
    match log.submit(vec![fact(1, 2)]) {
        Err(SubmitError::ReadOnly) => {}
        Ok(p) => assert_eq!(p.wait(), Err(CommitError::ReadOnly)),
        Err(e) => panic!("{e}"),
    }
    assert!(log.fault().is_some());
    assert!(log.shutdown().is_err());
    // No file operation after the failed sync, on either thread.
    let ops = fs.ops();
    let failed = ops.iter().position(|o| !o.ok).unwrap();
    assert_eq!(failed, ops.len() - 1, "{:?}", &ops[failed..]);
}

#[test]
fn a_failed_sync_resolves_every_queued_call_while_the_writer_still_runs() {
    let fs = MemFs::new();
    let held = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let gate = Arc::new(Mutex::new(Some((entered_tx, release_rx))));
    let log = start(Arc::new(fs.clone()), Path::new("store"), cfg());
    log.submit(vec![fact(1, 0)]).unwrap().wait().unwrap();
    let h = held.clone();
    fs.set_sync_hook(Some(Arc::new(move |p: &Path| {
        let writer = std::thread::current().name() == Some("kvik-writer");
        if writer && p.to_string_lossy().ends_with(".open") && !h.swap(true, Ordering::SeqCst) {
            let (entered, release) = gate.lock().unwrap().take().unwrap();
            entered.send(()).unwrap();
            release.recv().unwrap();
        }
    })));
    let first = log.submit(vec![fact(1, 1)]).unwrap();
    entered_rx.recv().unwrap();
    let queued: Vec<_> = (2..6)
        .map(|i| log.try_submit(vec![fact(2, i)]).unwrap())
        .collect();
    fs.fail_syncs(true);
    release_tx.send(()).unwrap();
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let first = first.wait();
        let rest: Vec<_> = queued.into_iter().map(|p| p.wait()).collect();
        done_tx.send((first, rest)).unwrap();
    });
    let (first, rest) = done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("every queued call resolved without a shutdown");
    assert_eq!(first, Err(CommitError::OutcomeUnknown));
    assert!(
        rest.iter().all(|r| *r == Err(CommitError::ReadOnly)),
        "{rest:?}"
    );
    assert!(log.fault().is_some());
    assert!(
        !log.watch().stopped(),
        "the writer resolved them before it stopped"
    );
    fs.set_sync_hook(None);
    assert!(log.shutdown().is_err());
}

#[test]
fn a_panic_on_the_writer_thread_fails_pending_calls_and_turns_the_store_read_only() {
    let fs = MemFs::new();
    let log = start(Arc::new(fs.clone()), Path::new("store"), cfg());
    log.submit(vec![fact(1, 0)]).unwrap().wait().unwrap();
    fs.set_sync_hook(Some(Arc::new(|p: &Path| {
        if std::thread::current().name() == Some("kvik-writer")
            && p.to_string_lossy().ends_with(".open")
        {
            panic!("injected panic");
        }
    })));
    let r = log.submit(vec![fact(1, 1)]).unwrap().wait();
    assert_eq!(r, Err(CommitError::OutcomeUnknown));
    assert!(matches!(
        log.submit(vec![fact(1, 2)]),
        Err(SubmitError::ReadOnly)
    ));
    assert!(log.fault().is_some());
    let joined = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| log.shutdown()));
    assert!(
        joined.is_err(),
        "the panic is passed on once both threads are joined"
    );
}

fn big(i: i64) -> Vec<Item> {
    (0..30)
        .map(|k| {
            Item::Fact(FactRow {
                series_id: 1,
                t: T0 + i * 100 + k,
                quality: Quality::Good,
                flags: FactFlags::default(),
                value: Value::Text(format!("{k:0200}")),
                changed_at: None,
            })
        })
        .collect()
}

/// Waits for `cond`, at most 10 s.
fn wait_for(cond: impl Fn() -> bool) -> bool {
    let start = std::time::Instant::now();
    while !cond() {
        if start.elapsed() > Duration::from_secs(10) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

#[test]
fn a_maintenance_fault_during_a_commit_stops_the_writer_before_its_next_operation() {
    // One call per batch, two batches per segment: the third call rolls into segment 2, and segment 3 is then
    // created while the fourth call's batch is being synced. That creation's sync fails.
    let fs = MemFs::new();
    fs.fail_nth(
        FaultOp::Sync,
        "0000000000000003",
        0,
        std::io::ErrorKind::Other,
    );
    let store =
        StoreDir::open(Arc::new(fs.clone()), Path::new("store"), Some(&new_store())).unwrap();
    let cfg = WriterConfig {
        min_sync_interval: Duration::ZERO,
        max_batch_bytes: 7_000,
        ..cfg()
    };
    let w = LogWriter::open(store, cfg, Some([5; 16]), Duration::ZERO, T0).unwrap();
    let writer_syncs = Arc::new(Mutex::new(0usize));
    let in_sync = Arc::new(AtomicBool::new(false));
    let (halt, n2, s2) = (w.halt(), writer_syncs.clone(), in_sync.clone());
    fs.set_sync_hook(Some(Arc::new(move |p: &Path| {
        let name = p.to_string_lossy();
        match std::thread::current().name() {
            Some("kvik-writer") if name.ends_with(".open") => {
                let mut n = n2.lock().unwrap();
                *n += 1;
                if *n == 4 {
                    // The fourth batch's sync is in flight until the maintenance fault has halted the store.
                    s2.store(true, Ordering::SeqCst);
                    assert!(wait_for(|| halt.is_set()));
                }
            }
            Some("kvik-maint") if name.contains("0000000000000003") => {
                assert!(wait_for(|| s2.load(Ordering::SeqCst)));
            }
            _ => {}
        }
    })));
    let log = Log::start(w, Arc::new(SystemClock::default())).unwrap();
    for i in 0..3 {
        log.submit(big(i)).unwrap().wait().unwrap();
    }
    let r = log.submit(big(3)).unwrap().wait();
    assert_eq!(r, Err(CommitError::OutcomeUnknown));
    assert!(log.shutdown().is_err());
    // After the failed sync only the writer's sync already in flight completes; the mark is not written.
    let ops = fs.ops();
    let failed = ops.iter().position(|o| !o.ok).unwrap();
    let after: Vec<_> = ops[failed + 1..].iter().collect();
    assert!(after.len() <= 1, "{after:?}");
    assert!(
        after
            .iter()
            .all(|o| o.op == FaultOp::Sync && !o.path.ends_with("MARK"))
    );
}

#[test]
fn a_panic_on_the_maintenance_thread_turns_the_store_read_only_and_shutdown_finishes() {
    let fs = MemFs::new();
    let log = start(
        Arc::new(fs.clone()),
        Path::new("store"),
        WriterConfig {
            min_sync_interval: Duration::ZERO,
            max_batch_bytes: 7_000,
            ..cfg()
        },
    );
    log.submit(big(0)).unwrap().wait().unwrap();
    // The panic strikes while segment 1 is being sealed.
    fs.set_sync_hook(Some(Arc::new(|p: &Path| {
        if std::thread::current().name() == Some("kvik-maint")
            && p.to_string_lossy().ends_with("0000000000000001.open")
        {
            panic!("injected panic");
        }
    })));
    for i in 1..3 {
        log.submit(big(i)).unwrap().wait().unwrap();
    }
    assert!(wait_for(|| log.fault().is_some()));
    match log.submit(big(3)) {
        Err(SubmitError::ReadOnly) => {}
        Ok(p) => assert_eq!(p.wait(), Err(CommitError::ReadOnly)),
        Err(e) => panic!("{e}"),
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| log.shutdown()));
        tx.send(r.is_err()).unwrap();
    });
    let passed_on = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("shutdown finishes");
    assert!(
        passed_on,
        "the panic is passed on once both threads are joined"
    );
}

#[test]
fn smoke_on_the_real_file_system() {
    let dir = std::env::temp_dir().join(format!("kvik-log-smoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let fs: Arc<dyn Fs> = Arc::new(StdFs);
    let log = start(fs.clone(), &dir, cfg());
    assert!(matches!(
        StoreDir::open(fs.clone(), &dir, None),
        Err(StoreError::Locked)
    ));
    let mut pending = Vec::new();
    for i in 0..400i64 {
        let mut items = vec![fact(1, i), fact(2, i)];
        if i % 100 == 0 {
            items.push(Item::from(Entry::Alias {
                id: 1,
                name: format!("n{i}"),
            }));
        }
        let n = items.len();
        pending.push((log.submit(items).unwrap(), n));
    }
    let acks: Vec<_> = pending
        .into_iter()
        .map(|(p, n)| (p.wait().unwrap(), n))
        .collect();
    let last = check_dense(acks);
    log.shutdown().unwrap();

    let mut seen = Vec::new();
    let mut sealed = 0;
    for e in std::fs::read_dir(dir.join("log")).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().into_string().unwrap();
        let Some(n) = SegmentName::parse(&name) else {
            continue;
        };
        let bytes = std::fs::read(e.path()).unwrap();
        let id = SegmentIdentity {
            store_id: STORE_ID,
            file_id: n.file_id,
            generation: n.generation,
        };
        let r = scan(&bytes, &id, ScanLimit::End).unwrap();
        if n.sealed {
            let seal = r.seal.as_ref().unwrap();
            assert!(seal.file_crc_matches(&bytes));
            sealed += 1;
        }
        for b in &r.batches {
            seen.push(BatchContent::decode(b).unwrap());
        }
    }
    seen.sort_by_key(|c| c.first_sequence);
    let mut next = 1;
    for c in &seen {
        assert_eq!(c.first_sequence, next);
        next = c.last_sequence() + 1;
    }
    assert_eq!(next - 1, last);
    assert!(sealed > 0, "segments rolled and were sealed");
    let mark = read_mark(&std::fs::read(dir.join("log/MARK")).unwrap(), &STORE_ID)
        .unwrap()
        .unwrap()
        .1;
    assert_eq!(mark.last_sequence, last);
    // The store is closed and its lock free again. On the same boot it opens up to the mark; after a reboot a
    // recovery entry follows the last batch.
    let store = StoreDir::open(fs.clone(), &dir, None).unwrap();
    let w = LogWriter::open(store, cfg(), Some([5; 16]), Duration::ZERO, T0).unwrap();
    assert_eq!(w.start_report().rule, StartRule::SameBoot);
    assert_eq!(w.stats().durable.sequence, last);
    drop(w);
    let store = StoreDir::open(fs, &dir, None).unwrap();
    let w = LogWriter::open(store, cfg(), Some([6; 16]), Duration::ZERO, T0).unwrap();
    assert_eq!(
        w.start_report().rule,
        StartRule::Reboot(MarkState::Readable)
    );
    assert_eq!(w.start_report().entry.as_ref().unwrap().sequence, last + 1);
    assert_eq!(w.stats().durable.sequence, last + 1);
    drop(w);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_mark_sync_on_request_and_progress_for_watchers() {
    let fs: Arc<dyn Fs> = Arc::new(MemFs::new());
    // A long mark-sync interval: only a request syncs the mark before shutdown.
    let mut c = cfg();
    c.mark_sync = kvik_log::writer::MarkSync::Interval(Duration::from_secs(3600));
    let log = start(fs, Path::new("store"), c);
    let first = log.submit(vec![fact(1, 0)]).unwrap().wait().unwrap();
    assert_eq!(
        log.stats().mark_synced,
        first.last,
        "the segment's first batch syncs the mark (Q-630)"
    );
    let seen = log.wait_progress(0, Duration::ZERO);
    let ack = log.submit(vec![fact(1, 1)]).unwrap().wait().unwrap();
    // The watcher sees a turn after the acknowledgement, and the stats show it durable.
    assert!(log.wait_progress(seen, Duration::from_secs(5)) > seen);
    assert_eq!(log.stats().durable, ack.last);
    assert!(
        log.stats().mark_synced < ack.last,
        "the timer is an hour away"
    );
    assert_eq!(log.sync_mark().unwrap(), ack.last);
    assert_eq!(log.stats().mark_synced, ack.last);
    log.shutdown().unwrap();
}

#[test]
fn a_progress_waker_is_woken_at_each_published_turn_and_at_the_stop_until_taken_off() {
    struct Count(std::sync::atomic::AtomicU64);
    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let fs: Arc<dyn Fs> = Arc::new(MemFs::new());
    let log = start(fs, Path::new("store"), cfg());
    let watch = log.watch();
    let on = Arc::new(Count(Default::default()));
    let off = Arc::new(Count(Default::default()));
    watch.on_progress(Waker::from(on.clone()));
    let gone = watch.on_progress(Waker::from(off.clone()));
    watch.off_progress(gone);
    let woken = || on.0.load(Ordering::SeqCst);
    let seen = log.wait_progress(0, Duration::ZERO);
    let before = woken();
    log.submit(vec![fact(1, 0)]).unwrap().wait().unwrap();
    assert!(log.wait_progress(seen, Duration::from_secs(5)) > seen);
    assert!(woken() > before);
    let before = woken();
    log.shutdown().unwrap();
    assert!(watch.stopped());
    assert!(woken() > before);
    assert_eq!(off.0.load(Ordering::SeqCst), 0);
}

/// A task of `steps` steps, each a device call of a piece, counting what it ran.
struct Counter {
    left: u32,
    ran: Arc<Mutex<u32>>,
}

impl kvik_log::writer::share::Background for Counter {
    fn next(&mut self) -> kvik_log::writer::share::Next {
        if self.left == 0 {
            kvik_log::writer::share::Next::Idle
        } else {
            kvik_log::writer::share::Next::Device(kvik_log::writer::share::PIECE)
        }
    }
    fn step(&mut self) {
        self.left -= 1;
        *self.ran.lock().unwrap() += 1;
    }
}

#[test]
fn a_background_task_runs_between_creations_and_seals_and_every_call_still_lands() {
    use kvik_log::writer::share::{ShareConfig, Task};
    let fs = MemFs::new();
    let dir = PathBuf::from("store");
    let store = StoreDir::open(Arc::new(fs.clone()), &dir, Some(&new_store())).unwrap();
    let w = LogWriter::open(store, cfg(), Some([5; 16]), Duration::ZERO, T0).unwrap();
    let ran = Arc::new(Mutex::new(0));
    let task = Task {
        task: Box::new(Counter {
            left: 200,
            ran: ran.clone(),
        }),
        share: ShareConfig {
            cpu_share: 1.0,
            io_rate: 1 << 30,
        },
    };
    let log = Log::start_with_task(w, Arc::new(SystemClock::default()), None, Some(task)).unwrap();
    let mut acks = Vec::new();
    for i in 0..300i64 {
        acks.push((log.submit(vec![fact(1, i)]).unwrap().wait().unwrap(), 1));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while *ran.lock().unwrap() < 200 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let waits = log.maint_waits();
    assert_eq!(*ran.lock().unwrap(), 200);
    assert_eq!(waits.steps, 200);
    assert!(!waits.seal.is_empty() && !waits.creation.is_empty());
    assert_eq!(check_dense(acks), 300);
    log.shutdown().unwrap();
}

#[test]
fn a_task_whose_cpu_share_is_not_a_number_is_refused_at_start() {
    use kvik_log::writer::share::{ShareConfig, Task};
    let fs = MemFs::new();
    let dir = PathBuf::from("store");
    let store = StoreDir::open(Arc::new(fs.clone()), &dir, Some(&new_store())).unwrap();
    let w = LogWriter::open(store, cfg(), Some([5; 16]), Duration::ZERO, T0).unwrap();
    let task = Task {
        task: Box::new(Counter {
            left: 1,
            ran: Arc::new(Mutex::new(0)),
        }),
        share: ShareConfig {
            cpu_share: f64::NAN,
            io_rate: 1 << 20,
        },
    };
    let e =
        Log::start_with_task(w, Arc::new(SystemClock::default()), None, Some(task)).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn stop_writes_publishes_its_fault_refuses_every_later_call_and_no_file_operation_follows() {
    let fs = MemFs::new();
    let log = start(Arc::new(fs.clone()), Path::new("store"), cfg());
    log.submit(vec![fact(1, 0)]).unwrap().wait().unwrap();
    let next = PathBuf::from("store/log/00000000-0000000000000002.open");
    assert!(wait_for(|| created_ahead(&fs.ops(), &next)));
    let before = fs.ops().len();
    let f = Fault {
        op: StopOp::Stopped,
        path: PathBuf::from("store"),
        kind: std::io::ErrorKind::Other,
        message: "stopped".into(),
    };
    log.stopper().stop_writes(f.clone());
    assert!(wait_for(|| log.fault().is_some()));
    assert_eq!(log.fault(), Some(f.clone()));
    assert!(log.watch().fault().is_some());
    match log.submit(vec![fact(1, 1)]) {
        Err(SubmitError::ReadOnly) => {}
        Ok(p) => assert_eq!(p.wait(), Err(CommitError::ReadOnly)),
        Err(e) => panic!("{e}"),
    }
    let later = Fault {
        message: "later".into(),
        ..f.clone()
    };
    log.stopper().stop_writes(later);
    assert_eq!(log.fault(), Some(f));
    assert_eq!(fs.ops().len(), before, "{:?}", &fs.ops()[before..]);
}
