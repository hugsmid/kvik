//! A reader's kept descriptors and the short cut of a reader in the writer's process (invariant W-3, Q-3280 to
//! Q-3282): its file operations as exact counts, its open descriptors over many rotations, and a differential against
//! a reader that opens every file again at each refresh, over writer steps, seals, crashes, power losses and refreshes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_log::content::Item;
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::{DirEntry, FileIdentity, Fs, FsFile, MemFs, OpenMode};
use kvik_log::name::SegmentName;
use kvik_log::reader::{LogReader, ReadEvent, ReaderConfig, ReaderError, Update};
use kvik_log::store::{NewStore, StoreDir};
use kvik_log::writer::{
    Call, CallSource as _, Clock, IngestQueue, Log, LogWriter, MarkSync, WriterConfig,
    create_segment, seal_segment_described,
};
use proptest::prelude::*;

const STORE_ID: [u8; 16] = [6; 16];
const T0: i64 = 1_767_225_600_000_000_000;
const MS: Duration = Duration::from_millis(1);

type Ops = BTreeMap<(&'static str, &'static str), u64>;

fn dir() -> PathBuf {
    PathBuf::from("store")
}

fn kind(path: &Path) -> &'static str {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name == "MARK" {
        "mark"
    } else if name == "MANIFEST" {
        "manifest"
    } else if SegmentName::parse(name).is_some() {
        "segment"
    } else if path.components().any(|c| c.as_os_str() == "leases") {
        "lease"
    } else {
        "other"
    }
}

/// The reader's view of a shared [`MemFs`]: every operation counted by file kind, and the descriptors open by kind.
#[derive(Debug, Default)]
struct Counting {
    inner: MemFs,
    ops: Arc<Mutex<Ops>>,
    open: Arc<Mutex<BTreeMap<&'static str, i64>>>,
}

impl Counting {
    fn on(inner: &MemFs) -> Arc<Self> {
        Arc::new(Self {
            inner: inner.clone(),
            ..Self::default()
        })
    }
    fn count(&self, k: &'static str, op: &'static str) {
        *self.ops.lock().unwrap().entry((k, op)).or_insert(0) += 1;
    }
    fn take(&self) -> Ops {
        std::mem::take(&mut *self.ops.lock().unwrap())
    }
    fn open_now(&self) -> BTreeMap<&'static str, i64> {
        let mut m = self.open.lock().unwrap().clone();
        m.retain(|_, n| *n != 0);
        m
    }
}

#[derive(Debug)]
struct CountingFile {
    inner: Box<dyn FsFile>,
    kind: &'static str,
    ops: Arc<Mutex<Ops>>,
    open: Arc<Mutex<BTreeMap<&'static str, i64>>>,
}

impl CountingFile {
    fn count(&self, op: &'static str) {
        *self.ops.lock().unwrap().entry((self.kind, op)).or_insert(0) += 1;
    }
}

impl Drop for CountingFile {
    fn drop(&mut self) {
        self.count("close");
        *self.open.lock().unwrap().entry(self.kind).or_insert(0) -= 1;
    }
}

impl FsFile for CountingFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        self.count("read_at");
        self.inner.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
        self.count("write_at");
        self.inner.write_at(buf, offset)
    }
    fn sync_data(&self) -> std::io::Result<()> {
        self.count("sync_data");
        self.inner.sync_data()
    }
    fn sync_all(&self) -> std::io::Result<()> {
        self.count("sync_all");
        self.inner.sync_all()
    }
    fn set_len(&self, len: u64) -> std::io::Result<()> {
        self.count("set_len");
        self.inner.set_len(len)
    }
    fn len(&self) -> std::io::Result<u64> {
        self.count("len");
        self.inner.len()
    }
    fn try_lock_exclusive(&self) -> std::io::Result<bool> {
        self.count("try_lock_exclusive");
        self.inner.try_lock_exclusive()
    }
    fn identity(&self) -> std::io::Result<Option<FileIdentity>> {
        self.count("identity");
        self.inner.identity()
    }
    fn linked(&self) -> std::io::Result<bool> {
        self.count("linked");
        self.inner.linked()
    }
}

impl Fs for Counting {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        let k = kind(path);
        self.count(k, "open");
        let inner = self.inner.open(path, mode)?;
        *self.open.lock().unwrap().entry(k).or_insert(0) += 1;
        Ok(Box::new(CountingFile {
            inner,
            kind: k,
            ops: self.ops.clone(),
            open: self.open.clone(),
        }))
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.count(kind(path), "create_dir_all");
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        self.count(kind(path), "read_dir");
        self.inner.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.count(kind(to), "rename");
        self.inner.rename(from, to)
    }
    fn rename_new(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.count(kind(to), "rename");
        self.inner.rename_new(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        self.count(kind(path), "remove_file");
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        self.count(kind(path), "sync_dir");
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> std::io::Result<kvik_log::fs::Space> {
        self.count(kind(path), "free_space");
        self.inner.space(path)
    }
}

#[derive(Debug, Default)]
struct ManualClock(Mutex<Duration>);

impl ManualClock {
    fn advance(&self, d: Duration) {
        *self.0.lock().unwrap() += d;
    }
}

impl Clock for ManualClock {
    fn monotonic(&self) -> Duration {
        *self.0.lock().unwrap()
    }
    fn wall(&self) -> i64 {
        T0 + self.monotonic().as_nanos() as i64
    }
}

fn new_store() -> NewStore {
    NewStore {
        store_id: STORE_ID,
        created_at: T0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "kvik test".into(),
    }
}

fn cfg(segment_size: u64) -> WriterConfig {
    WriterConfig {
        segment_size,
        max_batch_bytes: 1 << 10,
        disk_critical: 0,
        disk_low_bytes: 0,
        relaxed_limits: true,
        mark_sync: MarkSync::Interval(Duration::from_millis(30)),
        ..WriterConfig::default()
    }
}

fn fact(t: i64) -> Item {
    Item::Fact(FactRow {
        series_id: (t % 3) as u32,
        t: T0 + t,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: Value::F64(t as u64),
        changed_at: None,
    })
}

fn reader_on(fs: Arc<dyn Fs>, clock: &Arc<ManualClock>, id: u8) -> ReaderConfig {
    ReaderConfig::new(dir(), fs, clock.clone(), Some([1; 16]), [id; 16])
}

/// What a reader holds by position, after every void.
#[derive(Debug, Default, PartialEq)]
struct Held(BTreeMap<u64, Item>);

impl Held {
    fn apply(&mut self, u: &Update) {
        for e in &u.events {
            match e {
                ReadEvent::Batch(b) => {
                    for (k, item) in b.content.items.iter().enumerate() {
                        self.0.insert(b.first.sequence + k as u64, item.clone());
                    }
                }
                ReadEvent::Void { above, .. } => self.0.retain(|&k, _| k <= above.sequence),
                ReadEvent::Corruption { .. } => {}
                ReadEvent::Hole { .. } => {}
            }
        }
    }
}

/// A writer driven step by step on a [`MemFs`], which survives its crashes and power losses.
struct Rig {
    fs: MemFs,
    clock: Arc<ManualClock>,
    cfg: WriterConfig,
    boot: u8,
    w: Option<LogWriter>,
    q: IngestQueue,
    next: i64,
}

impl Rig {
    fn new(segment_size: u64) -> Self {
        let cfg = cfg(segment_size);
        let mut r = Self {
            fs: MemFs::new(),
            clock: Arc::new(ManualClock::default()),
            q: IngestQueue::new(cfg.ingest_queue, u64::MAX),
            cfg,
            boot: 1,
            w: None,
            next: 0,
        };
        assert!(r.open(), "the first start");
        r
    }

    fn open(&mut self) -> bool {
        self.w = None;
        let Ok(store) = StoreDir::open(Arc::new(self.fs.clone()), &dir(), Some(&new_store()))
        else {
            return false;
        };
        let Ok(w) = LogWriter::open(
            store,
            self.cfg.clone(),
            Some([self.boot; 16]),
            self.clock.monotonic(),
            self.clock.wall(),
        ) else {
            return false;
        };
        if w.fault().is_some() {
            return false;
        }
        self.w = Some(w);
        self.q = IngestQueue::new(self.cfg.ingest_queue, u64::MAX);
        self.maint();
        true
    }

    fn maint(&mut self) {
        let Some(w) = self.w.as_mut() else { return };
        let fs = self.fs.clone();
        let (now, wall) = (self.clock.monotonic(), self.clock.wall());
        for _ in 0..2 {
            if let Some(req) = w.segment_request(wall) {
                let r = create_segment(&fs, &req, &w.halt());
                w.segment_created(r);
            }
            for job in w.take_seal_jobs(now) {
                let r = seal_segment_described(&fs, &job, &w.halt());
                w.seal_done(job, r, now);
            }
        }
    }

    /// One call of `n` facts, stepped until it is acknowledged or the writer faults.
    fn submit(&mut self, n: usize) {
        if self.w.is_none() {
            return;
        }
        let items: Vec<Item> = (0..n)
            .map(|_| {
                self.next += 1;
                fact(self.next)
            })
            .collect();
        let call = Call::new(items, self.cfg.call_limit()).unwrap();
        self.q.push(call).unwrap();
        for _ in 0..1000 {
            if self.q.is_empty() || self.w.as_ref().is_none_or(|w| w.fault().is_some()) {
                break;
            }
            let (now, wall) = (self.clock.monotonic(), self.clock.wall());
            let w = self.w.as_mut().unwrap();
            let _ = w.step(now, wall, &mut self.q);
            self.maint();
            self.clock.advance(10 * MS);
        }
    }

    /// The process stops; its page cache stays.
    fn kill(&mut self) {
        self.w = None;
        self.fs.restart();
        self.reopen();
    }

    /// A power loss that keeps part of the unsynced work, and a start on the same boot or the next.
    fn power_loss(&mut self, seed: u64) {
        self.w = None;
        self.fs.power_loss_partial(seed);
        self.fs.restart();
        if seed % 2 == 1 {
            self.boot = self.boot.wrapping_add(1);
        }
        self.reopen();
    }

    fn reopen(&mut self) {
        if !self.open() {
            self.fs.restart();
            self.open();
        }
    }
}

/// A started log on a 1 MiB segment and a reader of its process through a [`Counting`] view.
fn local_rig() -> (Log, Arc<Counting>, Arc<ManualClock>, LogReader) {
    let fs = MemFs::new();
    let clock = Arc::new(ManualClock::default());
    let store = StoreDir::open(Arc::new(fs.clone()), &dir(), Some(&new_store())).unwrap();
    let w = LogWriter::open(
        store,
        WriterConfig {
            mark_sync: MarkSync::Interval(Duration::from_secs(1)),
            ..cfg(1 << 20)
        },
        Some([1; 16]),
        Duration::ZERO,
        T0,
    )
    .unwrap();
    let log = Log::start(w, clock.clone()).unwrap();
    let counting = Counting::on(&fs);
    let mut c = reader_on(counting.clone(), &clock, 9);
    c.writer = Some(log.watch());
    let reader = LogReader::open(c).unwrap();
    (log, counting, clock, reader)
}

fn call(log: &Log, clock: &ManualClock, t: i64) {
    clock.advance(50 * MS);
    log.submit(vec![fact(t)]).unwrap().wait().unwrap();
}

#[test]
fn w3_a_reader_of_the_writers_process_performs_no_file_operation_while_nothing_moved() {
    let (log, fs, clock, mut r) = local_rig();
    for t in 0..3 {
        call(&log, &clock, t);
        r.refresh().unwrap();
    }
    fs.take();
    for _ in 0..100 {
        let u = r.refresh().unwrap();
        assert!(u.events.is_empty());
        let (u, more) = r.refresh_some(1).unwrap();
        assert!(u.events.is_empty() && !more);
    }
    assert_eq!(fs.take(), Ops::new());
    drop(r);
    log.shutdown().unwrap();
}

#[test]
fn w3_a_reader_of_the_writers_process_reads_only_the_mark_and_the_new_bytes_when_it_moved() {
    let (log, fs, clock, mut r) = local_rig();
    for t in 0..3 {
        call(&log, &clock, t);
        r.refresh().unwrap();
    }
    for t in 3..20 {
        call(&log, &clock, t);
        fs.take();
        let u = r.refresh().unwrap();
        assert!(
            matches!(&u.events[..], [ReadEvent::Batch(b)] if b.content.items == [fact(t)]),
            "{:?}",
            u.events
        );
        assert_eq!(
            fs.take(),
            Ops::from([(("mark", "read_at"), 1), (("segment", "read_at"), 1)]),
            "call {t}"
        );
    }
    drop(r);
    log.shutdown().unwrap();
}

#[test]
fn w3_a_reader_of_the_writers_process_renews_its_lease_when_due() {
    let (log, fs, clock, mut r) = local_rig();
    call(&log, &clock, 0);
    r.refresh().unwrap();
    fs.take();
    clock.advance(r.ages().0 / 2);
    r.refresh().unwrap();
    let ops = fs.take();
    assert!(ops.contains_key(&("lease", "write_at")), "{ops:?}");
    drop(r);
    log.shutdown().unwrap();
}

#[test]
fn w3_a_reader_whose_writer_stopped_reads_the_files_again() {
    let (log, fs, clock, mut r) = local_rig();
    call(&log, &clock, 0);
    r.refresh().unwrap();
    log.shutdown().unwrap();
    fs.take();
    r.refresh().unwrap();
    let ops = fs.take();
    assert_eq!(ops.get(&("manifest", "open")), Some(&1), "{ops:?}");
}

#[test]
fn a_reader_in_another_process_keeps_its_mark_and_segment_open_and_sees_new_data() {
    let mut rig = Rig::new(1 << 20);
    let fs = Counting::on(&rig.fs);
    let mut r = LogReader::open(reader_on(fs.clone(), &rig.clock, 9)).unwrap();
    let mut held = Held::default();
    for _ in 0..3 {
        rig.submit(1);
        held.apply(&r.refresh().unwrap());
    }
    for k in 0..10 {
        fs.take();
        let u = r.refresh().unwrap();
        assert!(u.events.is_empty());
        let idle = fs.take();
        rig.submit(1);
        let u = r.refresh().unwrap();
        held.apply(&u);
        assert_eq!(held.0.len(), 4 + k, "{:?}", u.events);
        let moved = fs.take();
        for ops in [&idle, &moved] {
            for op in ["open", "close", "len", "identity"] {
                assert_eq!(ops.get(&("mark", op)), None, "{ops:?}");
                assert_eq!(ops.get(&("segment", op)), None, "{ops:?}");
            }
            assert_eq!(ops.get(&("mark", "linked")), Some(&1), "{ops:?}");
        }
        assert_eq!(idle.get(&("mark", "read_at")), Some(&1), "{idle:?}");
        // The mark, the new bytes, the last batch checked again and the mark after the pass.
        assert_eq!(moved.get(&("mark", "read_at")), Some(&2), "{moved:?}");
        assert_eq!(moved.get(&("segment", "read_at")), Some(&2), "{moved:?}");
    }
}

#[test]
fn kept_descriptors_stay_bounded_over_many_rotations_and_close_with_the_reader() {
    let mut rig = Rig::new(4 << 10);
    let fs = Counting::on(&rig.fs);
    let mut r = LogReader::open(reader_on(fs.clone(), &rig.clock, 9)).unwrap();
    let mut held = Held::default();
    let first = |r: &Rig| rig_mark(r).map_or(0, |m| m.file_id);
    let start = first(&rig);
    for _ in 0..400 {
        rig.submit(20);
        held.apply(&r.refresh().unwrap());
        let open = fs.open_now();
        assert!(open.get("mark").copied().unwrap_or(0) <= 1, "{open:?}");
        assert!(open.get("segment").copied().unwrap_or(0) <= 1, "{open:?}");
        assert_eq!(open.get("manifest"), None, "{open:?}");
        assert_eq!(open.get("lease"), None, "{open:?}");
    }
    assert!(
        first(&rig) > start + 50,
        "rotated {} times",
        first(&rig) - start
    );
    assert_eq!(held.0.len() as i64, rig.next);
    drop(r);
    assert_eq!(fs.open_now(), BTreeMap::new());
}

fn rig_mark(r: &Rig) -> Option<kvik_log::mark::MarkSlot> {
    let b = r.fs.read(&dir().join("log").join("MARK"))?;
    kvik_log::mark::read_mark(&b, &STORE_ID).ok()?.map(|m| m.1)
}

#[derive(Clone, Debug)]
enum Step {
    Submit(usize),
    Poll,
    Kill,
    PowerLoss(u64),
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    prop::collection::vec(
        prop_oneof![
            6 => (1usize..24).prop_map(Step::Submit),
            4 => Just(Step::Poll),
            1 => Just(Step::Kill),
            1 => any::<u64>().prop_map(Step::PowerLoss),
        ],
        1..48,
    )
}

/// The refresh as a comparable result: the events and the position, or the error's text.
fn outcome(r: Result<Update, ReaderError>) -> Result<(Vec<ReadEvent>, bool, u64), String> {
    r.map(|u| (u.events, u.discarded, u.state.durable.sequence))
        .map_err(|e| e.to_string())
}

/// Runs `steps`: at each poll, the reader with kept descriptors returns exactly what a reader that opens every file
/// again returns, and holds what a reader opened now holds.
fn differential(steps: &[Step]) -> Result<(), TestCaseError> {
    let mut rig = Rig::new(4 << 10);
    let fs: Arc<dyn Fs> = Arc::new(rig.fs.clone());
    let mut kept = LogReader::open(reader_on(fs.clone(), &rig.clock, 1)).unwrap();
    let mut reopening = LogReader::open(reader_on(fs.clone(), &rig.clock, 2)).unwrap();
    let mut held = Held::default();
    let mut fresh_id = 2u8;
    for s in steps {
        match s {
            Step::Submit(n) => rig.submit(*n),
            Step::Kill => rig.kill(),
            Step::PowerLoss(seed) => rig.power_loss(*seed),
            Step::Poll => {
                let k = kept.refresh();
                reopening.drop_descriptors();
                let o = reopening.refresh();
                if let Ok(u) = &k {
                    held.apply(u);
                }
                prop_assert_eq!(outcome(k), outcome(o));
                fresh_id = fresh_id.wrapping_add(1).max(3);
                let Ok(mut fresh) = LogReader::open(reader_on(fs.clone(), &rig.clock, fresh_id))
                else {
                    continue;
                };
                let mut all = Held::default();
                match fresh.refresh() {
                    Ok(u) => all.apply(&u),
                    Err(_) => continue,
                }
                if kept.state().durable == fresh.state().durable {
                    prop_assert_eq!(&held, &all);
                }
                let _ = fresh.close();
            }
        }
    }
    Ok(())
}

proptest! {
    #[test]
    fn kept_descriptors_read_what_reopening_every_file_reads(s in steps()) {
        differential(&s)?;
    }
}

#[test]
fn w3_a_reader_of_the_writers_process_stopped_short_of_its_mark_reads_the_rest_at_the_next_refresh()
{
    let (log, _fs, clock, mut r) = local_rig();
    for t in 0..4 {
        call(&log, &clock, t);
    }
    let mut held = Held::default();
    let (u, more) = r
        .refresh_upto(
            100,
            kvik_log::writer::Position {
                generation: 0,
                sequence: 2,
            },
        )
        .unwrap();
    held.apply(&u);
    assert!(!more);
    assert_eq!(held.0.len(), 2);
    held.apply(&r.refresh().unwrap());
    assert_eq!(held.0.len(), 4);
    let (u, more) = r.refresh_some(1).unwrap();
    assert!(u.events.is_empty() && !more);
    drop(r);
    log.shutdown().unwrap();
}

/// A threaded log on 4 KiB segments that stops, loses power and starts again on the same [`MemFs`].
struct Live {
    fs: MemFs,
    clock: Arc<ManualClock>,
    boot: u8,
    log: Option<Log>,
}

impl Live {
    fn new() -> Self {
        let mut l = Self {
            fs: MemFs::new(),
            clock: Arc::new(ManualClock::default()),
            boot: 1,
            log: None,
        };
        assert!(l.start(), "the first start");
        l
    }

    fn start(&mut self) -> bool {
        let Ok(store) = StoreDir::open(Arc::new(self.fs.clone()), &dir(), Some(&new_store()))
        else {
            return false;
        };
        let Ok(w) = LogWriter::open(
            store,
            cfg(4 << 10),
            Some([self.boot; 16]),
            self.clock.monotonic(),
            self.clock.wall(),
        ) else {
            return false;
        };
        if w.fault().is_some() {
            return false;
        }
        self.log = Log::start(w, self.clock.clone()).ok();
        self.log.is_some()
    }

    fn restart(&mut self, loss: Option<u64>) {
        if let Some(log) = self.log.take() {
            let _ = log.shutdown();
        }
        if let Some(seed) = loss {
            self.fs.power_loss_partial(seed);
            if seed % 2 == 1 {
                self.boot = self.boot.wrapping_add(1);
            }
        }
        self.fs.restart();
        if !self.start() {
            self.fs.restart();
            self.start();
        }
    }

    fn readers(&self, id: u8) -> (LogReader, LogReader) {
        let fs: Arc<dyn Fs> = Arc::new(self.fs.clone());
        let mut c = reader_on(fs.clone(), &self.clock, id);
        c.writer = self.log.as_ref().map(Log::watch);
        (
            LogReader::open(c).unwrap(),
            LogReader::open(reader_on(fs, &self.clock, id + 1)).unwrap(),
        )
    }
}

#[derive(Clone, Debug)]
enum LiveStep {
    Calls(usize),
    Refresh(Option<usize>),
    Stop,
    PowerLoss(u64),
}

/// Runs `steps`: at each refresh the reader given the running writer's `Watch` returns what a reader with no writer
/// and no kept descriptors returns; both are opened again at each restart and hold the same after draining.
fn local_differential(steps: &[LiveStep]) -> Result<(), TestCaseError> {
    let mut live = Live::new();
    let (mut local, mut oracle) = live.readers(8);
    let (mut hl, mut ho) = (Held::default(), Held::default());
    let (mut t, mut id) = (0, 8u8);
    for s in steps {
        match s {
            LiveStep::Calls(n) => {
                for _ in 0..*n {
                    if let Some(log) = &live.log {
                        call(log, &live.clock, t);
                        t += 1;
                    }
                }
            }
            LiveStep::Refresh(b) => {
                let (ul, uo) = match b {
                    Some(k) => {
                        let l = local.refresh_some(*k).map(|x| x.0);
                        oracle.drop_descriptors();
                        (l, oracle.refresh_some(*k).map(|x| x.0))
                    }
                    None => {
                        let l = local.refresh();
                        oracle.drop_descriptors();
                        (l, oracle.refresh())
                    }
                };
                if let Ok(u) = &ul {
                    hl.apply(u);
                }
                if let Ok(u) = &uo {
                    ho.apply(u);
                }
                prop_assert_eq!(outcome(ul), outcome(uo));
            }
            LiveStep::Stop | LiveStep::PowerLoss(_) => {
                drop(local);
                drop(oracle);
                live.restart(match s {
                    LiveStep::PowerLoss(seed) => Some(*seed),
                    _ => None,
                });
                id = id.wrapping_add(2).max(8);
                (local, oracle) = live.readers(id);
                (hl, ho) = (Held::default(), Held::default());
            }
        }
    }
    for _ in 0..10_000 {
        let (u, v) = (local.refresh(), oracle.refresh());
        let done = matches!((&u, &v), (Ok(a), Ok(b)) if a.events.is_empty() && b.events.is_empty());
        if let Ok(u) = &u {
            hl.apply(u);
        }
        if let Ok(v) = &v {
            ho.apply(v);
        }
        if done || u.is_err() || v.is_err() {
            break;
        }
    }
    prop_assert_eq!(&hl, &ho);
    drop(local);
    drop(oracle);
    if let Some(log) = live.log.take() {
        let _ = log.shutdown();
    }
    Ok(())
}

proptest! {
    #[test]
    fn local_short_cut_reads_what_a_reader_with_no_writer_reads(s in prop::collection::vec(
        prop_oneof![
            6 => (1usize..40).prop_map(LiveStep::Calls),
            6 => prop::option::of(1usize..8).prop_map(LiveStep::Refresh),
            1 => Just(LiveStep::Stop),
            1 => any::<u64>().prop_map(LiveStep::PowerLoss),
        ],
        1..32,
    )) {
        local_differential(&s)?;
    }
}
