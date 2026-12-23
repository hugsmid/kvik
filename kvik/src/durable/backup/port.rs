//! [`StorePort`]: the upload driver's [`ManifestPort`] over the running store's manifest slot (backup-81d 3.1). Each
//! call takes the slot for one write or read and gives it back; none is held across a sink await (I-1).

use std::cell::Cell;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use kvik_backup::port::{ManifestPort, PortError};
use kvik_files::appender::Settled;
use kvik_files::catalogue::Catalogue;
use kvik_files::image::{self, Placed};
use kvik_files::record::{Body, Record};
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::store::MANIFEST;

use crate::durable::Writer;
use crate::durable::manifest::{Busy, DriveError, Driver, Rebuilds, Slot};
use crate::env::Clock;

/// The store's manifest as the upload driver sees it.
pub(crate) struct StorePort {
    slot: Arc<Slot>,
    faults: super::super::Faults,
    rebuilds: Arc<Mutex<Rebuilds>>,
    clock: Arc<dyn Clock>,
    fs: Arc<dyn Fs>,
    dir: PathBuf,
    store_id: [u8; 16],
    /// The last synced record read, by its epoch and offset in the file: where the next read starts (Q-10345).
    held: Cell<Option<(u64, u64)>>,
    /// Bytes of the manifest read so far.
    manifest_bytes: Cell<u64>,
}

impl std::fmt::Debug for StorePort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorePort")
            .field("dir", &self.dir)
            .field("manifest_bytes", &self.manifest_bytes.get())
            .finish_non_exhaustive()
    }
}

impl StorePort {
    /// A port over `slot`, the manifest of `writer`'s store.
    pub(crate) fn new(
        slot: Arc<Slot>,
        writer: &Arc<Writer>,
        rebuilds: Arc<Mutex<Rebuilds>>,
    ) -> Self {
        Self {
            slot,
            faults: writer.faults(),
            rebuilds,
            clock: writer.env.clock.clone(),
            fs: writer.env.fs.clone(),
            dir: writer.dir.clone(),
            store_id: writer.store_id,
            held: Cell::new(None),
            manifest_bytes: Cell::new(0),
        }
    }

    /// This port, reading the manifest through `fs`.
    #[cfg(test)]
    pub(crate) fn reading(mut self, fs: Arc<dyn Fs>) -> Self {
        self.fs = fs;
        self
    }

    #[cfg(test)]
    pub(crate) fn manifest_bytes(&self) -> u64 {
        self.manifest_bytes.get()
    }

    fn take(&self) -> Result<Driver, PortError> {
        self.slot.wait().map_err(|_: Busy| PortError::Closed)
    }

    fn writable(&self) -> Result<(), PortError> {
        if self.faults.any() {
            return Err(PortError::ReadOnly);
        }
        Ok(())
    }

    fn wall(&self) -> i64 {
        self.clock.wall().0
    }

    /// The manifest from `offset` to its end with the last synced epoch, read under the slot so no append is half
    /// written; `None` where the file does not reach past `offset`.
    fn read_from(&self, offset: u64) -> Result<Option<(Vec<u8>, u64)>, PortError> {
        let d = self.take()?;
        let f = self.fs.open(&self.dir.join(MANIFEST), OpenMode::Read)?;
        let Some(len) = f.len()?.checked_sub(offset).filter(|n| *n > 0) else {
            return Ok(None);
        };
        let mut bytes = vec![0u8; usize::try_from(len).map_err(io::Error::other)?];
        let mut done = 0;
        while done < bytes.len() {
            match f.read_at(&mut bytes[done..], offset + done as u64)? {
                0 => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
                n => done += n,
            }
        }
        self.manifest_bytes
            .set(self.manifest_bytes.get().saturating_add(len));
        Ok(Some((bytes, d.appender().catalogue().last_epoch())))
    }

    /// Holds the last of `records`, read from `offset`, that the driver can ask after: it ignores one above the last
    /// synced epoch, as one whose sync failed.
    fn hold(&self, records: &[Placed], offset: u64, synced: u64) {
        if let Some(p) = records.iter().rfind(|p| p.record.epoch <= synced) {
            self.held.set(Some((p.record.epoch, offset + p.offset)));
        }
    }

    /// The records after `after`, read from the held record on; `None` where the whole file is to be read: another
    /// epoch is held, the held record is not at its offset (a rebuilt manifest took the file's place), or the bytes
    /// from it are not valid records to the end.
    fn records_from_held(&self, after: u64) -> Result<Option<Vec<Record>>, PortError> {
        let Some((epoch, offset)) = self.held.get().filter(|(e, _)| *e == after) else {
            return Ok(None);
        };
        let Some((bytes, synced)) = self.read_from(offset)? else {
            return Ok(None);
        };
        let Ok(Some(placed)) = image::read_tail_placed(&bytes, epoch.saturating_sub(1)) else {
            return Ok(None);
        };
        if placed.first().is_none_or(|p| p.record.epoch != epoch) {
            return Ok(None);
        }
        self.hold(&placed, offset, synced);
        Ok(Some(placed.into_iter().skip(1).map(|p| p.record).collect()))
    }
}

fn drive(e: DriveError) -> PortError {
    match e {
        DriveError::Append(e) => PortError::Append(e),
        e => PortError::Io(io::Error::other(e.to_string())),
    }
}

impl ManifestPort for StorePort {
    fn append(&mut self, body: Body) -> Result<u64, PortError> {
        self.writable()?;
        let wall = self.wall();
        self.take()?.append(body, wall).map_err(drive)
    }

    fn settle(&mut self, epoch: u64) -> Result<Settled, PortError> {
        let wall = self.wall();
        let d = self.take()?;
        if let Some(s) = d.appender().settled(epoch) {
            return Ok(s);
        }
        drop(d);
        self.writable()?;
        self.take()?.settle(epoch, wall).map_err(drive)
    }

    fn holds(&self) -> bool {
        crate::durable::lock(&self.rebuilds).holds
    }

    /// Empty once the store is closed; the port's reads and writes refuse then.
    fn snapshot(&self) -> Arc<Catalogue> {
        self.slot.wait().map_or_else(
            |_| Arc::default(),
            |d| Arc::new(d.appender().catalogue().clone()),
        )
    }

    fn last_epoch(&self) -> u64 {
        self.slot.last_epoch()
    }

    fn records_after(&self, after: u64) -> Result<Vec<Record>, PortError> {
        if let Some(records) = self.records_from_held(after)? {
            return Ok(records);
        }
        let (bytes, synced) = self
            .read_from(0)?
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        let img = image::read(&bytes, &self.store_id).map_err(io::Error::other)?;
        if let Some(c) = img
            .corrupt
            .iter()
            .find(|c| c.before_epoch.is_none_or(|b| b > after))
        {
            return Err(PortError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("a record after epoch {} cannot be read", c.after_epoch),
            )));
        }
        self.hold(&img.records, 0, synced);
        Ok(img
            .records
            .into_iter()
            .map(|p| p.record)
            .filter(|r| r.epoch > after)
            .collect())
    }
}
