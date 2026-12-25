//! Admission of heavy reads by query slots (the query design's §3.4 and A1.5; invariants I2 to I5).

#![forbid(unsafe_code)]

mod common;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use common::durable::{World, gauge, num};
use common::{at, block_on};
use kvik::env::{DirEntry, Fs, FsFile, OpenMode};
use kvik::{
    Admission, Aggregate, Facts, QueryError, Reader, ReaderConfig, Resolution, SeriesId, Store,
    View, Window,
};
use kvik_log::directory::Family;
use kvik_log::directory::status::StatusFile;
use kvik_log::fs::{FileIdentity, Space};

/// A file system that counts data reads outside `leases/` and can refuse to open slot files.
#[derive(Debug)]
struct Watching {
    inner: Arc<dyn Fs>,
    reads: Arc<AtomicU64>,
    refuse_slots: AtomicBool,
}

#[derive(Debug)]
struct WatchedFile {
    inner: Box<dyn FsFile>,
    reads: Option<Arc<AtomicU64>>,
}

impl Fs for Watching {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        let name = path.to_string_lossy();
        if self.refuse_slots.load(Ordering::SeqCst) && name.contains("slot-") {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        let counted = !name.contains("leases") && !name.contains("derived");
        Ok(Box::new(WatchedFile {
            inner: self.inner.open(path, mode)?,
            reads: counted.then(|| self.reads.clone()),
        }))
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.inner.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> io::Result<Space> {
        self.inner.space(path)
    }
}

impl FsFile for WatchedFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if let Some(r) = &self.reads {
            r.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.inner.write_at(buf, offset)
    }
    fn sync_data(&self) -> io::Result<()> {
        self.inner.sync_data()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.inner.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.inner.try_lock_exclusive()
    }
    fn identity(&self) -> io::Result<Option<FileIdentity>> {
        self.inner.identity()
    }
}

fn watched(w: &World) -> (Arc<Watching>, ReaderConfig) {
    let fs = Arc::new(Watching {
        inner: w.fs.clone(),
        reads: Arc::new(AtomicU64::new(0)),
        refuse_slots: AtomicBool::new(false),
    });
    let mut env = w.env();
    env.fs = fs.clone();
    (fs, ReaderConfig::new(&w.dir).env(env))
}

/// A store of `slots` slots holding one series of 100 facts.
fn store(name: &str, slots: u32) -> (World, Store, SeriesId) {
    let w = World::new(name);
    let s = block_on(Store::open(w.config().query_slots(slots))).unwrap();
    let g = block_on(s.define_series(gauge("a/b/c"))).unwrap();
    let readings: Vec<_> = (0..100).map(|i| num(g, i, i as f64)).collect();
    block_on(s.emit(&readings)).unwrap();
    (w, s, g)
}

fn slot_files(w: &World) -> Vec<String> {
    let mut v: Vec<String> =
        w.fs.read_dir(&Path::new(&w.dir).join("leases"))
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .filter(|n| n.starts_with("slot-"))
            .collect();
    v.sort();
    v
}

fn stream(r: &Reader, g: SeriesId) -> Facts {
    r.facts(g, at(0)..at(100), View::History).unwrap()
}

fn busy(r: Result<impl std::fmt::Debug, QueryError>) -> u32 {
    match r {
        Err(QueryError::Busy { running, .. }) => running,
        other => panic!("not Busy: {other:?}"),
    }
}

/// Waits for the writer's status file to state its slot count.
fn status_count(w: &World, s: &Store) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        s.tick().unwrap();
        let st = kvik_log::directory::read_latest(&*w.fs, Path::new(&w.dir), Family::Status, |b| {
            let id = kvik_log::store::read_descriptor(&*w.fs, Path::new(&w.dir))
                .unwrap()
                .store_id;
            StatusFile::decode(b, &id)
        })
        .unwrap();
        if let Some((_, st)) = st {
            return st.slot_count;
        }
        assert!(Instant::now() < deadline, "no status file");
        w.clock.advance(Duration::from_secs(61));
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_writer_makes_its_slot_files_and_states_their_count_in_the_status_file() {
    let (w, s, _) = store("slots-made", 3);
    assert_eq!(
        slot_files(&w),
        ["slot-0.slot", "slot-1.slot", "slot-2.slot"]
    );
    assert_eq!(status_count(&w, &s), 3);
}

#[test]
fn a_lowered_slot_count_unlinks_the_slot_files_at_or_above_it_at_the_next_open() {
    let (w, s, _) = store("slots-lowered", 4);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = block_on(Store::open(w.config().query_slots(2))).unwrap();
    assert_eq!(slot_files(&w), ["slot-0.slot", "slot-1.slot"]);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let _s = block_on(Store::open(w.config().query_slots(3))).unwrap();
    assert_eq!(
        slot_files(&w),
        ["slot-0.slot", "slot-1.slot", "slot-2.slot"]
    );
}

#[test]
fn a_busy_heavy_read_waits_then_is_refused_having_read_nothing_and_holding_no_slot() {
    let (w, _s, g) = store("slots-busy", 1);
    let (fs, cfg) = watched(&w);
    let r = Reader::open(cfg.admission_wait(Duration::from_millis(60))).unwrap();
    let held = stream(&r, g);
    assert_eq!(r.last_query_stats().unwrap().admission, Admission::Shared);
    let reads = fs.reads.load(Ordering::SeqCst);
    let started = Instant::now();
    assert_eq!(busy(r.facts(g, at(0)..at(100), View::History)), 1);
    assert!(started.elapsed() >= Duration::from_millis(60));
    assert_eq!(
        busy(r.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg)),
        1
    );
    assert_eq!(
        busy(r.buckets(g, at(0)..at(100), Resolution::Auto { max_points: 1_000 })),
        1
    );
    assert_eq!(busy(r.at(g, at(50), View::AsOfTime(at(50)))), 1);
    assert_eq!(
        fs.reads.load(Ordering::SeqCst),
        reads,
        "a refused read read a block"
    );
    drop(held);
    assert_eq!(stream(&r, g).count(), 100);
}

#[test]
fn a_streams_slot_is_held_until_its_last_row_and_given_up_at_its_end() {
    let (w, _s, g) = store("slots-stream", 1);
    let r = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .admission_wait(Duration::ZERO),
    )
    .unwrap();
    let mut s = stream(&r, g);
    for _ in 0..99 {
        s.next().unwrap().unwrap();
        busy(r.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg));
    }
    s.next().unwrap().unwrap();
    assert!(s.next().is_none());
    r.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg)
        .unwrap();
}

#[test]
fn light_reads_and_commits_go_on_while_every_slot_is_held() {
    let (w, s, g) = store("slots-light", 2);
    let r = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .admission_wait(Duration::ZERO),
    )
    .unwrap();
    let held = [stream(&r, g), stream(&r, g)];
    busy(r.facts(g, at(0)..at(100), View::History));
    for i in 100..110 {
        block_on(s.emit(&[num(g, i, i as f64)])).unwrap();
    }
    r.refresh().unwrap();
    r.live(g).unwrap();
    r.series("a/b/c").unwrap();
    r.at(g, at(105), View::Current).unwrap();
    r.snapshot().unwrap();
    drop(held);
}

#[test]
fn a_stream_left_unread_for_ten_seconds_gives_its_slot_up_and_ends_with_an_error_item() {
    let (w, _s, g) = store("slots-idle", 1);
    let r = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .admission_wait(Duration::ZERO),
    )
    .unwrap();
    let mut paused = stream(&r, g);
    paused.next().unwrap().unwrap();
    w.clock.advance(Duration::from_millis(9_999));
    busy(r.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg));
    w.clock.advance(Duration::from_millis(1));
    r.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg)
        .unwrap();
    assert!(matches!(paused.next(), Some(Err(QueryError::Idle))));
    assert!(paused.next().is_none());
}

#[test]
fn a_stream_read_more_often_than_every_ten_seconds_keeps_its_slot() {
    let (w, _s, g) = store("slots-kept", 1);
    let r = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .admission_wait(Duration::ZERO),
    )
    .unwrap();
    let mut s = stream(&r, g);
    for _ in 0..20 {
        w.clock.advance(Duration::from_secs(9));
        s.next().unwrap().unwrap();
        busy(r.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg));
    }
}

#[test]
fn a_reader_that_cannot_open_the_slot_files_admits_by_its_own_semaphore_beside_one_that_can() {
    let (w, _s, g) = store("slots-local", 1);
    let shared = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .admission_wait(Duration::ZERO),
    )
    .unwrap();
    let (fs, cfg) = watched(&w);
    fs.refuse_slots.store(true, Ordering::SeqCst);
    let local = Reader::open(cfg.query_slots(2).admission_wait(Duration::ZERO)).unwrap();
    let a = stream(&shared, g);
    assert_eq!(
        shared.last_query_stats().unwrap().admission,
        Admission::Shared
    );
    busy(shared.facts(g, at(0)..at(100), View::History));
    let b = stream(&local, g);
    assert_eq!(
        local.last_query_stats().unwrap().admission,
        Admission::Local
    );
    let c = stream(&local, g);
    assert_eq!(busy(local.facts(g, at(0)..at(100), View::History)), 2);
    drop((a, b, c));
}

#[test]
fn a_hand_made_slot_file_above_the_status_count_is_not_used_and_the_next_open_unlinks_it() {
    let (w, s, g) = store("slots-stray", 1);
    assert_eq!(status_count(&w, &s), 1);
    let stray = Path::new(&w.dir).join("leases").join("slot-7.slot");
    w.fs.open(&stray, OpenMode::CreateNew).unwrap();
    let r = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .admission_wait(Duration::ZERO),
    )
    .unwrap();
    let held = stream(&r, g);
    busy(r.facts(g, at(0)..at(100), View::History));
    drop(held);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let _s = block_on(Store::open(w.config().query_slots(1))).unwrap();
    assert_eq!(slot_files(&w), ["slot-0.slot"]);
}

#[test]
fn every_slot_file_is_used_when_the_status_file_cannot_be_read() {
    let (w, s, g) = store("slots-no-status", 1);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let derived = Path::new(&w.dir).join("derived");
    for e in w.fs.read_dir(&derived).unwrap_or_default() {
        if e.name.contains("status") {
            w.fs.remove_file(&derived.join(&e.name)).unwrap();
        }
    }
    w.fs.open(
        &Path::new(&w.dir).join("leases").join("slot-1.slot"),
        OpenMode::CreateNew,
    )
    .unwrap();
    let r = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .admission_wait(Duration::ZERO),
    )
    .unwrap();
    let a = stream(&r, g);
    let b = stream(&r, g);
    assert_eq!(busy(r.facts(g, at(0)..at(100), View::History)), 2);
    drop((a, b));
}

#[test]
fn a_store_whose_creation_was_interrupted_has_no_slot_file() {
    for n in 0..5_000 {
        let w = World::new(&format!("slots-torn-{n}"));
        w.fs.crash_after(n);
        if let Ok(s) = block_on(Store::open(w.config())) {
            assert!(!slot_files(&w).is_empty());
            drop(s);
            return;
        }
        let store_valid = kvik_log::store::read_descriptor(&*w.fs, Path::new(&w.dir)).is_ok();
        let slots =
            w.fs.read_dir(&Path::new(&w.dir).join("leases"))
                .map(|v| v.iter().any(|e| e.name.starts_with("slot-")))
                .unwrap_or(false);
        assert!(
            store_valid || !slots,
            "crash after {n}: slot files before STORE"
        );
    }
    panic!("the store never opened");
}

#[test]
fn readers_with_the_model_backend_have_no_admission() {
    let clock = kvik::env::ManualClock::new(common::start());
    let s = block_on(Store::open(common::config("slots-model", &clock))).unwrap();
    let g = block_on(s.define_series(gauge("a/b/c"))).unwrap();
    let r = s.reader();
    let _a: Vec<_> = (0..8)
        .map(|_| r.facts(g, at(0)..at(100), View::History).unwrap())
        .collect();
    assert_eq!(r.last_query_stats(), None);
}

/// Q-11689: a statement's snapshot reads under the statement's slot, so it runs at one slot without `Busy`.
#[test]
fn a_statement_runs_several_heavy_snapshot_calls_at_one_slot_without_busy() {
    let (w, _s, g) = store("slots-statement", 1);
    let (_, cfg) = watched(&w);
    let r = Reader::open(cfg.admission_wait(Duration::ZERO)).unwrap();
    let st = r.statement().unwrap();
    assert_eq!(st.admission().unwrap().admission, Admission::Shared);
    assert_eq!(r.last_query_stats().unwrap().admission, Admission::Shared);
    let snap = st.snapshot();
    assert_eq!(
        snap.facts(g, at(0)..at(100), View::History)
            .unwrap()
            .count(),
        100
    );
    snap.window(g, Window::absolute(at(0)..at(100)), Aggregate::Count)
        .unwrap();
    snap.buckets(g, at(0)..at(100), Resolution::Auto { max_points: 1_000 })
        .unwrap();
    snap.at(g, at(50), View::AsOfTime(at(50))).unwrap();
    assert_eq!(busy(r.facts(g, at(0)..at(100), View::History)), 1);
    assert_eq!(busy(r.statement()), 1);
}

/// Q-11689: the slot is held until the statement and every clone of its snapshot drop.
#[test]
fn a_clone_of_a_statements_snapshot_holds_the_slot_after_the_statement_drops_until_the_clone_drops()
{
    let (w, _s, g) = store("slots-statement-clone", 1);
    let (_, cfg) = watched(&w);
    let r = Reader::open(cfg.clone().admission_wait(Duration::ZERO)).unwrap();
    let waiting = Reader::open(cfg.admission_wait(Duration::from_secs(30))).unwrap();
    let st = r.statement().unwrap();
    let clone = st.snapshot().clone();
    drop(st);
    clone
        .window(g, Window::absolute(at(0)..at(100)), Aggregate::Count)
        .unwrap();
    assert_eq!(busy(r.statement()), 1);
    let dropped = Arc::new(AtomicBool::new(false));
    let seen = dropped.clone();
    let second = std::thread::spawn(move || {
        let st = waiting.statement().unwrap();
        (seen.load(Ordering::SeqCst), st.admission().is_some())
    });
    std::thread::sleep(Duration::from_millis(200));
    dropped.store(true, Ordering::SeqCst);
    drop(clone);
    let (after_drop, admitted) = second.join().unwrap();
    assert!(admitted);
    assert!(
        after_drop,
        "the second statement was admitted while the clone lived"
    );
}

/// Q-11689: a `Facts` stream from a statement's snapshot keeps the slot until it drops.
#[test]
fn a_stream_from_a_statements_snapshot_keeps_the_slot_after_the_statement_drops() {
    let (w, _s, g) = store("slots-statement-stream", 1);
    let (_, cfg) = watched(&w);
    let r = Reader::open(cfg.admission_wait(Duration::ZERO)).unwrap();
    let st = r.statement().unwrap();
    let s = st
        .snapshot()
        .facts(g, at(0)..at(100), View::History)
        .unwrap();
    drop(st);
    assert_eq!(busy(r.statement()), 1);
    assert_eq!(s.count(), 100);
    r.statement().unwrap();
}

#[test]
fn a_statement_is_send_and_static() {
    fn check<T: Send + 'static>() {}
    check::<kvik::Statement>();
}

#[test]
fn a_statement_on_the_model_backend_is_a_snapshot_with_no_admission() {
    let clock = kvik::env::ManualClock::new(common::start());
    let s = block_on(Store::open(common::config("statement-model", &clock))).unwrap();
    let g = block_on(s.define_series(gauge("a/b/c"))).unwrap();
    let r = s.reader();
    let held: Vec<_> = (0..4).map(|_| r.statement().unwrap()).collect();
    assert!(held.iter().all(|st| st.admission().is_none()));
    assert!(r.facts(g, at(0)..at(100), View::History).is_ok());
    assert_eq!(r.last_query_stats(), None);
}

const CHILD_DIR: &str = "KVIK_ADMISSION_CHILD_DIR";

/// I2 across processes on the real file system (Q-8342): a slot held by another process refuses a heavy read here;
/// killed, it is free at once.
#[test]
fn a_slot_held_by_another_process_is_free_as_soon_as_that_process_is_killed() {
    let dir: PathBuf = std::env::temp_dir().join(format!("kvik-admission-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut log = kvik::LogConfig::default();
    log.segment_size = 16 << 20;
    let s = block_on(Store::open(
        kvik::StoreConfig::new(&dir, "Etc/UTC")
            .create_if_missing(true)
            .log(log)
            .query_slots(1),
    ))
    .unwrap();
    let g = block_on(s.define_series(gauge("a/b/c"))).unwrap();
    block_on(s.emit(&[kvik::Reading::new(g, s.now(), kvik::Value::F64(1.0))])).unwrap();
    let name = "holds_a_slot";
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--ignored", "--nocapture", name])
        .env(CHILD_DIR, &dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut out = io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert_ne!(
            io::BufRead::read_line(&mut out, &mut line).unwrap(),
            0,
            "the child ended"
        );
        if line.contains("slot held") {
            break;
        }
    }
    let r =
        Reader::open(ReaderConfig::new(&dir).admission_wait(Duration::from_millis(100))).unwrap();
    let range = at(0)..kvik::Timestamp(s.now().0 + 1);
    assert_eq!(busy(r.facts(g, range.clone(), View::History)), 1);
    child.kill().unwrap();
    child.wait().unwrap();
    let r = Reader::open(ReaderConfig::new(&dir).admission_wait(Duration::ZERO)).unwrap();
    assert_eq!(r.facts(g, range, View::History).unwrap().count(), 1);
    assert_eq!(r.last_query_stats().unwrap().admission, Admission::Shared);
    drop(r);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "run as a child process by a_slot_held_by_another_process_is_free_as_soon_as_that_process_is_killed"]
fn holds_a_slot() {
    let Some(dir) = std::env::var_os(CHILD_DIR) else {
        return;
    };
    let r = Reader::open(ReaderConfig::new(PathBuf::from(dir))).unwrap();
    let g = r.series("a/b/c").unwrap().id;
    let _held = r.facts(g, at(0)..at(1_000_000_000), View::History).unwrap();
    assert_eq!(r.last_query_stats().unwrap().admission, Admission::Shared);
    println!("slot held");
    std::thread::sleep(Duration::from_secs(120));
}

#[test]
fn a_read_that_waited_for_a_slot_takes_its_cut_once_admitted_so_the_wait_never_ages_it() {
    let (w, _s, g) = store("slots-cut-after", 1);
    let r = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .cut_max_age(Duration::from_secs(60))
            .admission_wait(Duration::from_secs(5)),
    )
    .unwrap();
    let mut paused = stream(&r, g);
    paused.next().unwrap().unwrap();
    let waiter = {
        let r = r.clone();
        std::thread::spawn(move || r.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg))
    };
    std::thread::sleep(Duration::from_millis(200));
    w.clock.advance(Duration::from_secs(61));
    waiter.join().unwrap().unwrap();
    assert!(r.last_query_stats().unwrap().waited >= Duration::from_secs(61));
    assert!(matches!(paused.next(), Some(Err(QueryError::Idle))));
}

#[test]
fn local_streams_dropped_while_another_thread_sweeps_never_hang_admission() {
    let (w, _s, g) = store("slots-local-drop", 1);
    let (fs, cfg) = watched(&w);
    fs.refuse_slots.store(true, Ordering::SeqCst);
    let r = Reader::open(cfg.query_slots(64).admission_wait(Duration::from_secs(1))).unwrap();
    const EACH: u64 = 10_000;
    let done = Arc::new(AtomicU64::new(0));
    let _threads: Vec<_> = (0..4)
        .map(|_| {
            let (r, done) = (r.clone(), done.clone());
            std::thread::spawn(move || {
                let mut open = std::collections::VecDeque::new();
                for _ in 0..EACH {
                    open.push_back(stream(&r, g));
                    if open.len() > 12 {
                        drop(open.pop_front());
                    }
                    done.fetch_add(1, Ordering::SeqCst);
                }
            })
        })
        .collect();
    let (mut last, mut stuck) = (0, 0);
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let d = done.load(Ordering::SeqCst);
        if d == 4 * EACH {
            break;
        }
        if d == last {
            stuck += 1;
            assert!(stuck < 12, "admission hung after {d} streams");
        } else {
            stuck = 0;
        }
        last = d;
    }
}

#[test]
fn simultaneous_heavy_reads_with_slots_free_and_no_wait_are_never_refused() {
    let (w, _s, g) = store("slots-burst", 16);
    let r = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .admission_wait(Duration::ZERO),
    )
    .unwrap();
    for round in 0..100 {
        let gate = Arc::new(std::sync::Barrier::new(8));
        let hs: Vec<_> = (0..8)
            .map(|_| {
                let (r, gate) = (r.clone(), gate.clone());
                std::thread::spawn(move || {
                    gate.wait();
                    r.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg)
                })
            })
            .collect();
        for h in hs {
            assert!(h.join().unwrap().is_ok(), "round {round}");
        }
    }
}

/// Q-10852: a caller whose wait behind the front timed out still makes its own try before `Busy`.
#[test]
fn a_caller_waiting_behind_the_front_past_its_wait_is_refused_only_after_its_own_try() {
    let (w, _s, g) = store("slots-behind", 1);
    let r = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .admission_wait(Duration::from_millis(10)),
    )
    .unwrap();
    let held = stream(&r, g);
    for round in 0..20 {
        let gate = Arc::new(std::sync::Barrier::new(2));
        let hs: Vec<_> = (0..2)
            .map(|_| {
                let (r, gate) = (r.clone(), gate.clone());
                std::thread::spawn(move || {
                    gate.wait();
                    r.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg)
                })
            })
            .collect();
        for h in hs {
            assert_eq!(busy(h.join().unwrap()), 1, "round {round}");
        }
    }
    drop(held);
}

#[test]
fn an_idle_stream_gives_its_slot_to_another_reader_when_its_own_reader_has_no_waiter() {
    let (w, _s, g) = store("slots-helper", 1);
    let a = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .admission_wait(Duration::ZERO),
    )
    .unwrap();
    let b = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .admission_wait(Duration::from_secs(5)),
    )
    .unwrap();
    let mut paused = stream(&a, g);
    paused.next().unwrap().unwrap();
    w.clock.advance(Duration::from_secs(11));
    b.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg)
        .unwrap();
    assert!(matches!(paused.next(), Some(Err(QueryError::Idle))));
}

#[test]
fn waiters_of_one_reader_are_admitted_in_arrival_order() {
    let (w, _s, g) = store("slots-fifo", 1);
    let r = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .admission_wait(Duration::from_secs(20)),
    )
    .unwrap();
    for round in 0..5 {
        let held = stream(&r, g);
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut threads = Vec::new();
        for k in 0..6u32 {
            let (r, order) = (r.clone(), order.clone());
            threads.push(std::thread::spawn(move || {
                let mut s = stream(&r, g);
                order.lock().unwrap().push(k);
                s.next();
                std::thread::sleep(Duration::from_millis(30));
            }));
            std::thread::sleep(Duration::from_millis(47));
        }
        drop(held);
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(*order.lock().unwrap(), [0, 1, 2, 3, 4, 5], "round {round}");
    }
}

#[test]
fn a_stream_read_again_after_its_stamp_counts_as_read_at_the_next_look() {
    let (w, _s, g) = store("slots-restamp", 1);
    let r = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .admission_wait(Duration::ZERO),
    )
    .unwrap();
    let mut s = stream(&r, g);
    s.next().unwrap().unwrap();
    w.clock.advance(Duration::from_secs(9));
    s.next().unwrap().unwrap();
    w.clock.advance(Duration::from_secs(2));
    busy(r.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg));
    w.clock.advance(Duration::from_secs(9));
    busy(r.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg));
    w.clock.advance(Duration::from_secs(1));
    r.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg)
        .unwrap();
    assert!(matches!(s.next(), Some(Err(QueryError::Idle))));
}

/// Q-10220, Q-11531: a snapshot's heavy calls and `read(&Query::Facts)` are admitted as the reader's typed heavy
/// calls are; its light calls are not.
#[test]
fn a_snapshots_heavy_calls_and_read_of_facts_take_a_slot_as_the_typed_calls_do() {
    let (w, _s, g) = store("slots-snapshot", 1);
    let (fs, cfg) = watched(&w);
    let r = Reader::open(cfg.admission_wait(Duration::ZERO)).unwrap();
    let snap = r.snapshot().unwrap();
    let held = stream(&r, g);
    let reads = fs.reads.load(Ordering::SeqCst);
    let facts = kvik::Query::Facts {
        sel: kvik::Selection::all(),
        range: (at(0)..at(100)).into(),
        view: View::History,
    };
    assert_eq!(busy(snap.facts(g, at(0)..at(100), View::History)), 1);
    assert_eq!(busy(snap.facts_of(&[g], at(0)..at(100), View::History)), 1);
    assert_eq!(
        busy(snap.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg)),
        1
    );
    assert_eq!(
        busy(snap.buckets(g, at(0)..at(100), Resolution::Auto { max_points: 1_000 })),
        1
    );
    assert_eq!(busy(snap.at(g, at(50), View::AsOfTime(at(50)))), 1);
    assert_eq!(busy(snap.read(&facts)), 1);
    assert_eq!(
        fs.reads.load(Ordering::SeqCst),
        reads,
        "a refused read read a block"
    );
    assert_eq!(busy(r.read(&facts)), 1);
    snap.live(g).unwrap();
    snap.at(g, at(50), View::Current).unwrap();
    r.read(&kvik::Query::Latest(kvik::Selection::all()))
        .unwrap();
    drop(held);
    let mut s = snap.facts(g, at(0)..at(100), View::History).unwrap();
    s.next().unwrap().unwrap();
    busy(r.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg));
    assert_eq!(s.count(), 99);
    snap.window(g, Window::absolute(at(0)..at(100)), Aggregate::Avg)
        .unwrap();
    assert!(matches!(r.read(&facts), Ok(kvik::ReadAnswer::Facts(_))));
}

#[test]
fn a_query_with_an_empty_budget_waits_and_commits_go_on_while_every_slot_is_held() {
    let (w, s, g) = store("budget-writer", 1);
    let r = Reader::open(
        ReaderConfig::new(&w.dir)
            .env(w.env())
            .query_budgets(1, 50)
            .admission_wait(Duration::ZERO),
    )
    .unwrap();
    // The query keeps its last row, and so its slot, until the commits and the refusal are done.
    let mut q = stream(&r, g);
    let opened = Instant::now();
    let (done, wait) = std::sync::mpsc::channel();
    let q = std::thread::spawn(move || {
        let n = q.by_ref().take(99).count();
        let waited = opened.elapsed();
        (
            n,
            waited,
            wait.recv_timeout(Duration::from_secs(60)),
            q.count(),
        )
    });
    for i in 100..110 {
        block_on(s.emit(&[num(g, i, i as f64)])).unwrap();
    }
    busy(r.facts(g, at(0)..at(100), View::History));
    let _ = done.send(());
    let (n, waited, told, last) = q.join().unwrap();
    assert_eq!((n, last), (99, 1));
    assert!(told.is_ok(), "the commits waited for the query");
    assert!(
        waited >= Duration::from_millis(900),
        "the query did not wait"
    );
}
