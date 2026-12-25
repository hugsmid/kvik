//! A handle on a [`MemFs`] file.

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use super::{Change, FaultOp, MemData, MemFs, fault_name};
use crate::fs::{FileIdentity, FsFile, lock};

#[derive(Debug)]
pub(super) struct MemFile {
    pub(super) fs: MemFs,
    pub(super) data: Arc<Mutex<MemData>>,
    pub(super) holds: Mutex<Hold>,
}

/// The locks on a file, over all its handles.
#[derive(Debug, Default)]
pub(super) struct Locked {
    exclusive: bool,
    shared: usize,
}

/// The lock a handle holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Hold {
    None,
    Shared,
    Exclusive,
}

impl MemFile {
    fn path(&self) -> PathBuf {
        lock(&self.data).path.clone()
    }

    fn sync(&self) -> io::Result<()> {
        let path = self.path();
        let hook = lock(&self.fs.hook).clone();
        if let Some(h) = hook {
            h(&path);
        }
        let mut r = self.fs.check(FaultOp::Sync, &path, 0, 0);
        let mut d = lock(&self.data);
        match &mut r {
            Ok(()) => {
                let mut durable = d.bytes.clone();
                for &(a, b) in &d.lost {
                    for i in a..b.min(durable.len()) {
                        durable[i] = d.durable.get(i).copied().unwrap_or(0);
                    }
                }
                d.durable = durable;
                d.pending.clear();
            }
            // A failed write-back: the pages are clean but not on disk (Linux).
            Err(f) if !f.crashed => {
                let ranges: Vec<_> = d
                    .pending
                    .iter()
                    .filter_map(|c| match c {
                        Change::Write(at, b) => Some((*at, at + b.len())),
                        Change::Len(_) => None,
                    })
                    .collect();
                d.lost.extend(ranges);
                d.pending.clear();
            }
            Err(_) => {}
        }
        r.map_err(io::Error::from)
    }
}

impl FsFile for MemFile {
    fn drop_cache(&self) -> io::Result<bool> {
        let mut s = lock(&self.fs.state);
        if s.no_cache_drop {
            return Ok(false);
        }
        *s.cache_drops.entry(self.path()).or_default() += 1;
        Ok(true)
    }
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let name = fault_name(&self.path());
        if lock(&self.fs.state)
            .fail_reads
            .as_deref()
            .is_some_and(|p| name.contains(p))
        {
            return Err(io::Error::other("injected read failure"));
        }
        self.fs.check_read(&self.path())?;
        let d = lock(&self.data);
        let start = usize::try_from(offset).map_err(io::Error::other)?;
        if start >= d.bytes.len() {
            return Ok(0);
        }
        let n = buf.len().min(d.bytes.len() - start);
        buf[..n].copy_from_slice(&d.bytes[start..start + n]);
        Ok(n)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.fs
            .check(FaultOp::Write, &self.path(), offset, buf.len() as u64)?;
        let mut d = lock(&self.data);
        let start = usize::try_from(offset).map_err(io::Error::other)?;
        let end = start + buf.len();
        if end > d.bytes.len() {
            self.fs.resize(d.bytes.len(), end)?;
            d.bytes.resize(end, 0);
        }
        d.bytes[start..end].copy_from_slice(buf);
        d.pending.push(Change::Write(start, buf.to_vec()));
        d.forget_lost(start, end);
        Ok(())
    }
    fn sync_data(&self) -> io::Result<()> {
        self.sync()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.sync()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.fs.check(FaultOp::SetLen, &self.path(), 0, len)?;
        let mut d = lock(&self.data);
        let len = usize::try_from(len).map_err(io::Error::other)?;
        self.fs.resize(d.bytes.len(), len)?;
        d.bytes.resize(len, 0);
        // Else each sealed segment keeps the memory of its preallocated tail.
        d.bytes.shrink_to_fit();
        d.pending.push(Change::Len(len));
        Ok(())
    }
    fn len(&self) -> io::Result<u64> {
        Ok(lock(&self.data).bytes.len() as u64)
    }
    fn identity(&self) -> io::Result<Option<FileIdentity>> {
        Ok(Some(FileIdentity {
            device: 0,
            inode: lock(&self.data).id,
        }))
    }
    fn linked(&self) -> io::Result<bool> {
        Ok(lock(&self.fs.state)
            .files
            .values()
            .any(|d| Arc::ptr_eq(d, &self.data)))
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        let mut held = lock(&self.holds);
        if *held == Hold::Exclusive {
            return Ok(true);
        }
        let l = &mut lock(&self.data).lock;
        if l.exclusive || l.shared > usize::from(*held == Hold::Shared) {
            return Ok(false);
        }
        *l = Locked {
            exclusive: true,
            shared: 0,
        };
        *held = Hold::Exclusive;
        Ok(true)
    }
    fn try_lock_shared(&self) -> io::Result<bool> {
        let mut held = lock(&self.holds);
        if *held != Hold::None {
            return Ok(true);
        }
        let l = &mut lock(&self.data).lock;
        if l.exclusive {
            return Ok(false);
        }
        l.shared += 1;
        *held = Hold::Shared;
        Ok(true)
    }
}

impl Drop for MemFile {
    fn drop(&mut self) {
        let l = &mut lock(&self.data).lock;
        match *lock(&self.holds) {
            Hold::None => {}
            // A crash lets go of every lock before its handles are dropped.
            Hold::Shared => l.shared = l.shared.saturating_sub(1),
            Hold::Exclusive => l.exclusive = false,
        }
    }
}
