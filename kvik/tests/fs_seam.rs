//! The file-system seam (`docs/api.md` Environment seams) implemented outside the workspace: this test names `kvik`
//! and `std` only, and every method of both traits.

use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use kvik::env::{DirEntry, Env, FileIdentity, Fs, FsFile, ManualClock, MemFs, OpenMode, Space};
use kvik::{
    Backend, Kind, Reading, SeriesSpec, Store, StoreConfig, TimeRange, Timestamp, Value, ValueType,
    View,
};

/// A file system that counts what is written through it.
#[derive(Debug)]
struct Counting {
    inner: MemFs,
    written: Arc<AtomicU64>,
}

#[derive(Debug)]
struct CountingFile {
    inner: Box<dyn FsFile>,
    written: Arc<AtomicU64>,
}

impl Fs for Counting {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        Ok(Box::new(CountingFile {
            inner: self.inner.open(path, mode)?,
            written: self.written.clone(),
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
        let Space { free, total } = self.inner.space(path)?;
        Ok(Space { free, total })
    }
    fn device(&self, path: &Path) -> io::Result<Option<u64>> {
        self.inner.device(path)
    }
    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.hard_link(from, to)
    }
}

impl FsFile for CountingFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.inner.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.written.fetch_add(buf.len() as u64, Ordering::Relaxed);
        self.inner.write_at(buf, offset)
    }
    fn drop_cache(&self) -> io::Result<bool> {
        self.inner.drop_cache()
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
    fn is_empty(&self) -> io::Result<bool> {
        self.inner.is_empty()
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.inner.try_lock_exclusive()
    }
    fn identity(&self) -> io::Result<Option<FileIdentity>> {
        let id = self.inner.identity()?;
        Ok(id.map(|FileIdentity { device, inode }| FileIdentity { device, inode }))
    }
    fn linked(&self) -> io::Result<bool> {
        self.inner.linked()
    }
}

fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        assert!(Instant::now() < deadline, "the future did not complete");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_file_system_written_against_kvik_alone_holds_a_store() {
    let start: Timestamp = "2026-01-05T12:00:00Z".parse().unwrap();
    let written = Arc::new(AtomicU64::new(0));
    let mut env = Env::test(ManualClock::new(start));
    env.fs = Arc::new(Counting {
        inner: MemFs::new(),
        written: written.clone(),
    });
    let config = StoreConfig::new("kvik-test/seam", "Europe/London")
        .create_if_missing(true)
        .backend(Backend::Durable)
        .env(env);
    let value = ValueType::F64;
    let spec = SeriesSpec::new("plant/line-1/power", Kind::Gauge { value }, "W");

    let s = block_on(Store::open(config.clone())).unwrap();
    let id = block_on(s.define_series(spec.clone())).unwrap();
    block_on(s.emit(&[Reading::new(id, start, Value::F64(4.5))])).unwrap();
    block_on(s.shutdown()).unwrap();
    drop(s);
    assert!(written.load(Ordering::Relaxed) > 0);

    let s = block_on(Store::open(config)).unwrap();
    assert_eq!(block_on(s.define_series(spec)).unwrap(), id);
    let range = TimeRange::new(start, start + Duration::from_secs(1));
    let facts: Vec<_> = s
        .reader()
        .facts(id, range, View::Current)
        .unwrap()
        .map(|f| f.unwrap().value)
        .collect();
    assert_eq!(facts, [Value::F64(4.5)]);
}
