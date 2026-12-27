//! Stores on real directories whose file system can be made to fail, and the tool run beside them.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use kvik::env::{DirEntry, Env, Fs, FsFile, OpenMode};
use kvik::{
    CompactionConfig, Kind, LogConfig, Reading, SeriesSpec, Store, StoreConfig, Value, ValueType,
};
use kvik_backup::fake::block_on;
use kvik_log::directory::status::StatusFile;
use kvik_log::directory::{Family, Frame, generations, read_latest, write_file};
use kvik_log::fs::StdFs;

/// A directory of its own, removed at the end.
pub struct Dir(PathBuf, bool);

impl Dir {
    pub fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("kvik-ended-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        Dir(d, true)
    }

    /// One that another process removes.
    pub fn of(dir: PathBuf) -> Dir {
        Dir(dir, false)
    }
}

impl std::ops::Deref for Dir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        if self.1 {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// The real file system, which fails one sync of an open log segment, or every write from now on, when told to.
#[derive(Debug, Default)]
pub struct Failing {
    pub log_sync: AtomicBool,
    pub writes: AtomicBool,
}

impl Failing {
    pub fn new() -> Arc<Failing> {
        Arc::default()
    }

    fn write(&self) -> io::Result<()> {
        match self.writes.load(Ordering::SeqCst) {
            true => Err(io::Error::other("injected write failure")),
            false => Ok(()),
        }
    }
}

#[derive(Debug)]
struct Shim(Arc<Failing>);

#[derive(Debug)]
struct ShimFile {
    fs: Arc<Failing>,
    file: Box<dyn FsFile>,
    open_segment: bool,
}

impl Fs for Shim {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        if mode != OpenMode::Read {
            self.0.write()?;
        }
        Ok(Box::new(ShimFile {
            fs: self.0.clone(),
            file: StdFs.open(path, mode)?,
            open_segment: path.extension().is_some_and(|e| e == "open"),
        }))
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.0.write()?;
        StdFs.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        StdFs.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.0.write()?;
        StdFs.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.0.write()?;
        StdFs.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.0.write()?;
        StdFs.sync_dir(path)
    }
    fn space(&self, path: &Path) -> io::Result<kvik_log::fs::Space> {
        StdFs.space(path)
    }
    fn device(&self, path: &Path) -> io::Result<Option<u64>> {
        StdFs.device(path)
    }
}

impl FsFile for ShimFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.file.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.fs.write()?;
        self.file.write_at(buf, offset)
    }
    fn sync_data(&self) -> io::Result<()> {
        self.fs.write()?;
        if self.open_segment && self.fs.log_sync.swap(false, Ordering::SeqCst) {
            return Err(io::Error::other("injected sync failure"));
        }
        self.file.sync_data()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.sync_data()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.fs.write()?;
        self.file.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.file.len()
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.file.try_lock_exclusive()
    }
    fn identity(&self) -> io::Result<Option<kvik_log::fs::FileIdentity>> {
        self.file.identity()
    }
    fn linked(&self) -> io::Result<bool> {
        self.file.linked()
    }
}

/// Segments of the least size, sealed each second.
pub fn config(dir: &Path, fs: Arc<Failing>) -> StoreConfig {
    let mut log = LogConfig::default();
    log.segment_size = 16 << 20;
    log.seal_interval = Duration::from_secs(1);
    let mut env = Env::system();
    env.fs = Arc::new(Shim(fs));
    StoreConfig::new(dir, "Etc/UTC")
        .create_if_missing(true)
        .log(log)
        .env(env)
        .compaction(CompactionConfig::default().enabled(false))
}

pub fn open(dir: &Path, fs: Arc<Failing>) -> Store {
    let s = block_on(Store::open(config(dir, fs))).unwrap();
    emit(&s).unwrap();
    s
}

/// One reading of the one series.
pub fn emit(s: &Store) -> Result<(), String> {
    let gauge = Kind::Gauge {
        value: ValueType::F64,
    };
    let spec = SeriesSpec::new("site/a/power", gauge, "W");
    let id = block_on(s.define_series(spec)).map_err(|e| e.to_string())?;
    let r = Reading::new(id, s.now(), Value::F64(1.0));
    block_on(s.emit(&[r])).map(drop).map_err(|e| e.to_string())
}

/// The tool's exit status, its rows and everything it wrote.
pub struct Said {
    pub code: Option<i32>,
    pub rows: Vec<Vec<String>>,
    pub all: String,
}

impl Said {
    pub fn has(&self, row: &[&str]) -> bool {
        self.rows.iter().any(|r| r == row)
    }
}

pub fn health(dir: &Path) -> Said {
    let o = Command::new(env!("CARGO_BIN_EXE_kvik"))
        .args(["health", "--store"])
        .arg(dir)
        .output()
        .unwrap();
    let out = String::from_utf8(o.stdout).unwrap();
    Said {
        code: o.status.code(),
        rows: out
            .lines()
            .map(|l| l.split_whitespace().map(String::from).collect())
            .collect(),
        all: format!("{out}{}", String::from_utf8_lossy(&o.stderr)),
    }
}

pub fn until(what: &str, mut f: impl FnMut() -> (bool, String)) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (done, seen) = f();
        if done {
            return;
        }
        assert!(Instant::now() < deadline, "{what}:\n{seen}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn await_status(dir: &Path) {
    until("no status file", || {
        let g = generations(&StdFs, dir, Family::Status);
        (!g.is_empty(), format!("{g:?}"))
    });
}

/// Replaces the newest status file with the same one written five minutes ago, more than twice its interval.
pub fn age(dir: &Path) {
    let s = newest(dir).1;
    age_as(dir, s.stop);
}

fn newest(dir: &Path) -> (Frame, StatusFile) {
    let id = kvik_log::store::read_descriptor(&StdFs, dir)
        .unwrap()
        .store_id;
    read_latest(&StdFs, dir, Family::Status, |b| StatusFile::decode(b, &id))
        .unwrap()
        .expect("a status file")
}

/// [`age`], with another mark of the stop.
pub fn age_as(dir: &Path, stop: u8) {
    let id = kvik_log::store::read_descriptor(&StdFs, dir)
        .unwrap()
        .store_id;
    let (f, s) = newest(dir);
    let s = StatusFile { stop, ..s };
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap();
    let frame = Frame {
        file_id: f.file_id + 1,
        written_at: i64::try_from(now.as_nanos()).unwrap() - 300_000_000_000,
        ..f
    };
    let bytes = s.encode(frame, id).unwrap();
    write_file(&StdFs, dir, Family::Status, frame.file_id, &bytes).unwrap();
}
