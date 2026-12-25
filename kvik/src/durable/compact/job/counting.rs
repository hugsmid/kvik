//! The job's view of the store's file system, counting the bytes it reads and writes (S-1).

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use kvik_log::fs::{DirEntry, FileIdentity, Fs, FsFile, OpenMode};

/// Bytes read and written through a [`Counting`] file system.
#[derive(Debug, Default)]
pub(crate) struct Bytes {
    pub(crate) read: AtomicU64,
    pub(crate) written: AtomicU64,
}

/// A file system that counts the bytes of every read and write into [`Bytes`].
#[derive(Debug)]
pub(crate) struct Counting {
    pub(crate) inner: Arc<dyn Fs>,
    pub(crate) bytes: Arc<Bytes>,
}

#[derive(Debug)]
struct File {
    inner: Box<dyn FsFile>,
    bytes: Arc<Bytes>,
}

impl Fs for Counting {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        Ok(Box::new(File {
            inner: self.inner.open(path, mode)?,
            bytes: self.bytes.clone(),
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
    fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename_new(from, to)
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
    fn device(&self, path: &Path) -> io::Result<Option<u64>> {
        self.inner.device(path)
    }
    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.hard_link(from, to)
    }
}

impl FsFile for File {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let n = self.inner.read_at(buf, offset)?;
        self.bytes.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.inner.write_at(buf, offset)?;
        self.bytes
            .written
            .fetch_add(buf.len() as u64, Ordering::Relaxed);
        Ok(())
    }
    fn sync_data(&self) -> io::Result<()> {
        self.inner.sync_data()
    }
    fn drop_cache(&self) -> io::Result<bool> {
        self.inner.drop_cache()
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
    fn linked(&self) -> io::Result<bool> {
        self.inner.linked()
    }
}

impl PartialEq for Bytes {
    fn eq(&self, o: &Self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        self.read.load(Relaxed) == o.read.load(Relaxed)
            && self.written.load(Relaxed) == o.written.load(Relaxed)
    }
}

impl Eq for Bytes {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MemFs;

    #[test]
    fn a_counted_file_forwards_the_cache_drop_to_the_store_file_system() {
        let mem = MemFs::new();
        let p = Path::new("d/f");
        mem.open(p, OpenMode::CreateNew).unwrap();
        let fs = Counting {
            inner: Arc::new(mem.clone()),
            bytes: Arc::default(),
        };
        assert!(fs.open(p, OpenMode::Read).unwrap().drop_cache().unwrap());
        assert_eq!(mem.cache_drops(p), 1);
    }

    #[test]
    fn the_job_file_system_forwards_links_and_the_device_to_the_store_file_system() {
        let mem = MemFs::new();
        let (p, q) = (Path::new("d/f"), Path::new("d/f.damaged-0"));
        mem.open(p, OpenMode::CreateNew).unwrap();
        let fs = Counting {
            inner: Arc::new(mem.clone()),
            bytes: Arc::default(),
        };
        fs.hard_link(p, q).unwrap();
        assert!(kvik_log::fs::same_file(&mem, p, q).unwrap());
        assert_eq!(fs.device(p).unwrap(), mem.device(p).unwrap());
        assert!(fs.device(p).unwrap().is_some());
    }
}
