//! A store on an in-memory file system and a manual clock, and the tool run against it.

#![allow(dead_code)]

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use kvik::env::{DirEntry, Env, Fs, FsFile, ManualClock, MemFs, OpenMode};
use kvik::{
    Kind, Quality, Reading, SeriesId, SeriesSpec, StateValues, Store, StoreConfig, Timestamp,
    Value, ValueType,
};
use kvik_log::directory::{self, Family};

pub const T0: i64 = 1_767_225_600_000_000_000;
pub const S: i64 = 1_000_000_000;
/// The default log segment size.
pub const SEGMENT: u64 = 64 << 20;

struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

pub fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "the future did not complete");
        thread::park_timeout(left);
    }
}

pub struct Fixture {
    pub clock: ManualClock,
    pub env: Env,
    pub fs: MemFs,
    pub dir: PathBuf,
    pub store: Option<Store>,
    pub ids: Vec<SeriesId>,
    pub hold: Option<Arc<FillHold>>,
}

impl Fixture {
    /// Four series of different kinds, one aliased, with readings a minute old and newer; one series has none.
    pub fn new() -> Fixture {
        Fixture::with_seal_interval(None)
    }

    /// [`Fixture::new`] whose log seals by time after `seal` of the log's own clock, when given.
    pub fn with_seal_interval(seal: Option<Duration>) -> Fixture {
        Fixture::build(seal, None)
    }

    /// [`Fixture::new`] on a file system that stops the zero-fill of the second segment it sees created halfway,
    /// until [`Fixture::release_fill`]: that segment's length stays short of whole in view.
    pub fn with_held_fill() -> Fixture {
        Fixture::build(None, Some(Arc::default()))
    }

    fn build(seal: Option<Duration>, hold: Option<Arc<FillHold>>) -> Fixture {
        let clock = ManualClock::new(Timestamp(T0));
        let mut env = Env::test(clock.clone());
        let fs = MemFs::new();
        env.fs = match &hold {
            Some(h) => Arc::new(Recording::held(Arc::new(fs.clone()), h.clone())),
            None => Arc::new(fs.clone()),
        };
        env.background_timers = false;
        let dir = PathBuf::from("store");
        let mut config = StoreConfig::new(&dir, "Etc/UTC")
            .create_if_missing(true)
            // The tree's first interval checkpoint, about 20 s after the open by the log's own clock, opens the
            // store's reader and its lookups reader: two leases more in a slow run's `health` (Q-3401).
            .tree(kvik::TreeConfig::default().enabled(false))
            .compaction(kvik::CompactionConfig::default().enabled(false))
            .env(env.clone());
        if let Some(d) = seal {
            config.log.seal_interval = d;
        }
        let store = block_on(Store::open(config)).unwrap();
        let f64 = ValueType::F64;
        let specs = [
            SeriesSpec::new("site/meter/power", Kind::Gauge { value: f64 }, "W"),
            SeriesSpec::new("site/meter/energy", Kind::Counter { value: f64 }, "kWh"),
            SeriesSpec::new(
                "site/hall/mode",
                Kind::State {
                    values: StateValues::Named(vec!["off".into(), "on, quiet".into()]),
                },
                "",
            ),
            SeriesSpec::new("site/hall/note", Kind::Text, ""),
        ];
        let ids: Vec<SeriesId> = specs
            .into_iter()
            .map(|s| block_on(store.define_series(s)).unwrap())
            .collect();
        block_on(store.alias(ids[0], "site/meter/watts")).unwrap();
        let mut f = Fixture {
            clock,
            env,
            fs,
            dir,
            store: Some(store),
            ids,
            hold,
        };
        f.emit(&[
            Reading::new(f.ids[0], f.at(-60), Value::F64(412.5)),
            Reading::new(f.ids[1], f.at(-60), Value::F64(1_204.25)),
            Reading::new(f.ids[2], f.at(-30), Value::State(1)),
            Reading::new(f.ids[0], f.at(-10), Value::F64(420.0)).with_quality(Quality::Suspect),
        ]);
        f
    }

    pub fn at(&self, secs: i64) -> Timestamp {
        Timestamp(self.clock.wall().0 + secs * S)
    }

    pub fn emit(&mut self, readings: &[Reading]) {
        let store = self.store.as_ref().expect("an open store");
        block_on(store.emit(readings)).unwrap();
    }

    pub fn shut(&mut self) {
        if let Some(s) = self.store.take() {
            block_on(s.shutdown()).unwrap();
        }
    }

    /// Waits until the writer has written a status file. It does so on its own thread, polling the log's monotonic
    /// clock, which the manual clock does not drive; this asserts nothing about timing.
    pub fn await_status(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while directory::generations(&self.fs, &self.dir, Family::Status).is_empty() {
            assert!(Instant::now() < deadline, "no status file");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits until the store directory holds `name`, a file the writer's start work writes on its own thread.
    pub fn await_file(&self, name: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !kvik::env::Fs::read_dir(&self.fs, &self.dir)
            .unwrap_or_default()
            .iter()
            .any(|e| e.name == name)
        {
            assert!(Instant::now() < deadline, "no {name} file");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Blocks until every log segment the writer creates ahead is whole. A segment is visible under its own name
    /// while it is zero-filled, so its length is the segment's only afterwards; the fill takes longer on some hosts.
    pub fn await_segments(&self) {
        let log = self.dir.join("log");
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let open: Vec<u64> = kvik::env::Fs::read_dir(&self.fs, &log)
                .unwrap_or_default()
                .into_iter()
                .filter(|e| e.name.ends_with(".open"))
                .map(|e| e.len)
                .collect();
            if open.len() >= 2 && open.iter().all(|l| *l == SEGMENT) {
                return;
            }
            assert!(Instant::now() < deadline, "segment lengths {open:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Blocks until the held segment's zero-fill has stopped halfway.
    pub fn await_fill_held(&self) {
        let h = self.hold.as_ref().expect("a held fill");
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut s = h.state.lock().unwrap();
        while !s.held {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the fill was not held");
            s = h.moved.wait_timeout(s, left).unwrap().0;
        }
    }

    /// Lets the held zero-fill go on.
    pub fn release_fill(&self) {
        let h = self.hold.as_ref().expect("a held fill");
        h.state.lock().unwrap().released = true;
        h.moved.notify_all();
    }

    /// Blocks until the running store's own readers hold `n` leases: they open on the store's threads, after its
    /// status file, and a lease's identity is the next draw of the fixture's entropy.
    pub fn await_leases(&self, n: usize) {
        let dir = self.dir.join("leases");
        let id = self.store_id();
        let deadline = Instant::now() + Duration::from_secs(60);
        while kvik_log::lease::read_leases(&self.fs, &dir, &id).map_or(0, |v| v.len()) < n {
            assert!(
                Instant::now() < deadline,
                "the store holds fewer than {n} leases"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Opens the store again after [`Fixture::shut`].
    pub fn reopen(&mut self) {
        assert!(self.store.is_none());
        let config = StoreConfig::new(&self.dir, "Etc/UTC").env(self.env.clone());
        self.store = Some(block_on(Store::open(config)).unwrap());
    }

    /// Flips a byte of the eight bytes of `v` in every log segment holding them.
    pub fn damage(&self, v: f64) {
        let bytes = v.to_bits().to_le_bytes();
        let mut hit = false;
        for p in self.fs.paths() {
            if !p.extension().is_some_and(|e| e == "open" || e == "kvl") {
                continue;
            }
            let Some(b) = self.fs.read(&p) else { continue };
            if let Some(at) = b.windows(8).position(|x| x == bytes) {
                self.fs.poke(&p, at, &[b[at] ^ 0xFF]);
                hit = true;
            }
        }
        assert!(hit, "no segment holds {v}");
    }

    /// The store id from the descriptor.
    pub fn store_id(&self) -> [u8; 16] {
        kvik_log::store::read_descriptor(&self.fs, &self.dir)
            .unwrap()
            .store_id
    }

    /// The tool's output for `args`, split at spaces; `--store` is the fixture's.
    pub fn run(&self, args: &str) -> Result<String, kvik_cli::Error> {
        self.run_in(args, self.env.clone())
    }

    /// [`Fixture::run`] in `env`.
    pub fn run_in(&self, args: &str, env: Env) -> Result<String, kvik_cli::Error> {
        let (out, done) = self.run_both(args, env);
        done.map(|()| out)
    }

    /// What the tool wrote for `args` in `env`, and how it ended.
    pub fn run_both(&self, args: &str, env: Env) -> (String, Result<(), kvik_cli::Error>) {
        let v: Vec<String> = args.split_whitespace().map(String::from).collect();
        let mut out = Vec::new();
        let done = kvik_cli::run(&v, Some(self.dir.clone()), env, &mut out);
        (String::from_utf8(out).unwrap(), done)
    }

    /// The table of `health` of a store that is well.
    pub fn health(&self) -> String {
        self.run("health").unwrap()
    }

    /// Every file of the store with its bytes.
    pub fn files(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut v: Vec<_> = self
            .fs
            .paths()
            .into_iter()
            .filter(|p| p.starts_with(&self.dir))
            .map(|p| {
                let b = self.fs.read(&p).unwrap_or_default();
                (p, b)
            })
            .collect();
        v.sort();
        v
    }
}

// A failing test must not leave the store's threads held at its drop.
impl Drop for Fixture {
    fn drop(&mut self) {
        if self.hold.is_some() {
            self.release_fill();
        }
    }
}

/// Where [`Recording::held`] stops a segment's zero-fill, and the test's leave to go on.
#[derive(Debug, Default)]
pub struct FillHold {
    state: Mutex<HoldState>,
    moved: Condvar,
}

#[derive(Debug, Default)]
struct HoldState {
    first: Option<PathBuf>,
    held: bool,
    released: bool,
}

impl FillHold {
    /// Blocks a write at `offset` to the segment under creation `path` while it is the second one seen and past
    /// half its length, until released.
    fn pass(&self, path: &Path, offset: u64) {
        let mut s = self.state.lock().unwrap();
        let first = s.first.get_or_insert_with(|| path.to_path_buf());
        if first.as_path() == path || offset < SEGMENT / 2 {
            return;
        }
        s.held = true;
        self.moved.notify_all();
        while !s.released {
            s = self.moved.wait(s).unwrap();
        }
    }
}

/// What is done to a file on the file system beneath.
pub type Then = fn(&dyn Fs, &Path);
type OnOpen = (PathBuf, Arc<AtomicUsize>, Then);

/// A file system that records every call that could change a file or take a lock, with its path.
#[derive(Debug, Clone)]
pub struct Recording {
    inner: Arc<dyn Fs>,
    hold: Option<Arc<FillHold>>,
    swaps: Arc<Mutex<Vec<Swap>>>,
    denied: Option<PathBuf>,
    /// Calls for each file whose opens are watched, with how many came so far.
    on_open: Vec<OnOpen>,
    pub log: Arc<Mutex<Vec<(&'static str, PathBuf)>>>,
}

/// What a running writer does right after a listing of `gone`'s directory: removes `gone` and puts a file in place.
#[derive(Debug, Clone)]
pub struct Swap {
    pub gone: PathBuf,
    pub put: Option<(PathBuf, Vec<u8>)>,
}

#[derive(Debug)]
struct RecordingFile {
    inner: Box<dyn FsFile>,
    path: PathBuf,
    hold: Option<Arc<FillHold>>,
    log: Arc<Mutex<Vec<(&'static str, PathBuf)>>>,
}

impl Recording {
    pub fn new(inner: Arc<dyn Fs>) -> Self {
        Recording {
            inner,
            hold: None,
            swaps: Arc::default(),
            denied: None,
            on_open: Vec::new(),
            log: Arc::default(),
        }
    }

    /// [`Recording::new`] that makes the first of `swaps` left for a directory at each listing of it.
    pub fn swapping(inner: Arc<dyn Fs>, swaps: Vec<Swap>) -> Self {
        Recording {
            swaps: Arc::new(Mutex::new(swaps)),
            ..Recording::new(inner)
        }
    }

    /// [`Recording::new`] that may not open `denied`.
    pub fn denying(inner: Arc<dyn Fs>, denied: PathBuf) -> Self {
        Recording {
            denied: Some(denied),
            ..Recording::new(inner)
        }
    }

    /// [`Recording::new`] that does each `then` to its file as the file is opened for the third time.
    pub fn at_third_open(inner: Arc<dyn Fs>, then: Vec<(PathBuf, Then)>) -> Self {
        let on_open = then.into_iter().map(|(p, f)| (p, Arc::default(), f));
        Recording {
            on_open: on_open.collect(),
            ..Recording::new(inner)
        }
    }

    /// [`Recording::new`] whose writes to files being created (`.open`) pass `hold`.
    pub fn held(inner: Arc<dyn Fs>, hold: Arc<FillHold>) -> Self {
        Recording {
            hold: Some(hold),
            ..Recording::new(inner)
        }
    }

    fn note(&self, what: &'static str, p: &Path) {
        self.log.lock().unwrap().push((what, p.to_path_buf()));
    }
}

impl Fs for Recording {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        if mode != OpenMode::Read {
            self.note("open for writing", path);
        }
        if self.denied.as_deref() == Some(path) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        for (_, n, then) in self.on_open.iter().filter(|(p, ..)| p == path) {
            if n.fetch_add(1, Ordering::SeqCst) == 2 {
                then(&*self.inner, path);
            }
        }
        let inner = self.inner.open(path, mode)?;
        Ok(Box::new(RecordingFile {
            inner,
            path: path.to_path_buf(),
            hold: self.hold.clone(),
            log: self.log.clone(),
        }))
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.note("create_dir_all", path);
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let listed = self.inner.read_dir(path)?;
        let mut swaps = self.swaps.lock().unwrap();
        if let Some(i) = swaps.iter().position(|s| s.gone.parent() == Some(path)) {
            let swap = swaps.remove(i);
            self.inner.remove_file(&swap.gone)?;
            if let Some((to, bytes)) = swap.put {
                let f = self.inner.open(&to, OpenMode::CreateNew)?;
                f.write_at(&bytes, 0)?;
            }
        }
        Ok(listed)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.note("rename from", from);
        self.note("rename to", to);
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.note("remove_file", path);
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> io::Result<kvik_log::fs::Space> {
        self.inner.space(path)
    }
}

impl RecordingFile {
    fn note(&self, what: &'static str) {
        self.log.lock().unwrap().push((what, self.path.clone()));
    }
}

impl FsFile for RecordingFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.inner.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.note("write_at");
        if let Some(h) = self
            .hold
            .as_ref()
            .filter(|_| self.path.extension().is_some_and(|e| e == "open"))
        {
            h.pass(&self.path, offset);
        }
        self.inner.write_at(buf, offset)
    }
    fn sync_data(&self) -> io::Result<()> {
        self.inner.sync_data()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.inner.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.note("set_len");
        self.inner.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.note("try_lock_exclusive");
        self.inner.try_lock_exclusive()
    }
    fn try_lock_shared(&self) -> io::Result<bool> {
        self.inner.try_lock_shared()
    }
    fn identity(&self) -> io::Result<Option<kvik_log::fs::FileIdentity>> {
        self.inner.identity()
    }
}

/// A file system that refuses to create any file `refuse` matches, as one that failed at that write.
#[derive(Debug)]
pub struct Refusing {
    pub inner: Arc<dyn Fs>,
    pub refuse: fn(&Path) -> bool,
}

impl Fs for Refusing {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        if mode != OpenMode::Read && (self.refuse)(path) {
            return Err(io::Error::other("refused"));
        }
        self.inner.open(path, mode)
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
    fn space(&self, path: &Path) -> io::Result<kvik_log::fs::Space> {
        self.inner.space(path)
    }
}

impl Refusing {
    /// `inner` for a store that lists its sealed segments and compacts none: when a compacted file is written,
    /// uploaded and named by an uploaded record depends on timing.
    pub fn compacted_files(inner: Arc<dyn Fs>) -> Arc<dyn Fs> {
        let refuse: fn(&Path) -> bool = |p| {
            p.parent()
                .is_some_and(|d| d.ends_with(kvik_files::name::DATA_DIR))
        };
        Arc::new(Refusing { inner, refuse })
    }
}

/// The sealed log segments the manifest of the store in `dir` lists.
pub fn listed(fs: &dyn Fs, dir: &Path) -> usize {
    let id = kvik_log::store::read_descriptor(fs, dir).unwrap().store_id;
    let b = kvik_log::manifest::read_path(fs, &dir.join(kvik_files::MANIFEST)).unwrap();
    let m = kvik_log::manifest::read_manifest(&b, &id).unwrap();
    kvik_log::manifest::listed_segments(&b, &m).len()
}
