//! A page cache that can hold wrong bytes over a sound device, for the tests of a read the device does not bear out.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use kvik_log::fs::{DirEntry, FileIdentity, Fs, FsFile, OpenMode, Space};

use super::lock;
use crate::env::MemFs;

/// The pages a test spoiled in the cache, by file, until the file's cached pages are dropped. A file has one name here,
/// its sealed one: a handle opened before the seal reads the same pages.
pub(crate) type Spoiled = Arc<Mutex<BTreeMap<PathBuf, (u64, Vec<u8>)>>>;

/// A store's files behind a page cache that can hold wrong bytes; the device never does.
#[derive(Debug)]
pub(crate) struct Cached {
    device: MemFs,
    spoiled: Spoiled,
}

#[derive(Debug)]
struct CachedFile {
    device: Box<dyn FsFile>,
    path: PathBuf,
    spoiled: Spoiled,
}

impl Cached {
    pub(crate) fn new(device: MemFs, spoiled: Spoiled) -> Self {
        Self { device, spoiled }
    }
}

impl FsFile for CachedFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let n = self.device.read_at(buf, offset)?;
        if let Some((at, bytes)) = lock(&self.spoiled).get(&self.path) {
            for (i, b) in buf[..n].iter_mut().enumerate() {
                let byte = (offset + i as u64).checked_sub(*at);
                if let Some(s) = byte.and_then(|k| bytes.get(k as usize)) {
                    *b = *s;
                }
            }
        }
        Ok(n)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.device.write_at(buf, offset)
    }
    fn drop_cache(&self) -> io::Result<bool> {
        lock(&self.spoiled).remove(&self.path);
        self.device.drop_cache()
    }
    fn sync_data(&self) -> io::Result<()> {
        self.device.sync_data()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.device.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.device.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.device.len()
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.device.try_lock_exclusive()
    }
    fn identity(&self) -> io::Result<Option<FileIdentity>> {
        self.device.identity()
    }
    fn linked(&self) -> io::Result<bool> {
        self.device.linked()
    }
}

impl Fs for Cached {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        Ok(Box::new(CachedFile {
            device: self.device.open(path, mode)?,
            path: path.with_extension("kvl"),
            spoiled: self.spoiled.clone(),
        }))
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.device.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.device.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.device.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.device.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.device.sync_dir(path)
    }
    fn space(&self, path: &Path) -> io::Result<Space> {
        self.device.space(path)
    }
    fn device(&self, path: &Path) -> io::Result<Option<u64>> {
        self.device.device(path)
    }
    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.device.hard_link(from, to)
    }
}
