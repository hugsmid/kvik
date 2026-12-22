//! A file system that counts the bytes read of the manifest.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use kvik_log::fs::{DirEntry, FileIdentity, Fs, FsFile, MemFs, OpenMode, Space};
use kvik_log::store::MANIFEST;

#[derive(Clone, Debug, Default)]
pub(super) struct Counting {
    inner: MemFs,
    read: Arc<AtomicU64>,
}

impl Counting {
    /// The bytes read of the manifest since the last call.
    pub(super) fn take(&self) -> u64 {
        self.read.swap(0, Ordering::Relaxed)
    }
}

#[derive(Debug)]
struct Counted(Box<dyn FsFile>, Arc<AtomicU64>);

impl FsFile for Counted {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        let n = self.0.read_at(buf, offset)?;
        self.1.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
        self.0.write_at(buf, offset)
    }
    fn sync_data(&self) -> std::io::Result<()> {
        self.0.sync_data()
    }
    fn sync_all(&self) -> std::io::Result<()> {
        self.0.sync_all()
    }
    fn set_len(&self, len: u64) -> std::io::Result<()> {
        self.0.set_len(len)
    }
    fn len(&self) -> std::io::Result<u64> {
        self.0.len()
    }
    fn try_lock_exclusive(&self) -> std::io::Result<bool> {
        self.0.try_lock_exclusive()
    }
    fn identity(&self) -> std::io::Result<Option<FileIdentity>> {
        self.0.identity()
    }
}

impl Fs for Counting {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        let f = self.inner.open(path, mode)?;
        Ok(if path.ends_with(MANIFEST) {
            Box::new(Counted(f, self.read.clone()))
        } else {
            f
        })
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        self.inner.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> std::io::Result<Space> {
        self.inner.space(path)
    }
}
