//! [`StorePort`]: the upload driver's [`ManifestPort`] over the running store's manifest slot (backup-81d 3.1). Each
//! call takes the slot for one write or read and gives it back; none is held across a sink await (I-1).

use std::cell::RefCell;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use kvik_backup::port::{ManifestPort, PortError};
use kvik_files::appender::Settled;
use kvik_files::catalogue::Catalogue;
use kvik_files::image;
use kvik_files::record::{Body, Record, record_type};
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::store::MANIFEST;

use crate::durable::Writer;
use crate::durable::manifest::{Busy, DriveError, Driver, Rebuilds, Slot};
use crate::durable::repair::driver::RepairDriver;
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
    driver: Arc<RepairDriver>,
    snap: RefCell<Option<Arc<Catalogue>>>,
}

impl std::fmt::Debug for StorePort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorePort")
            .field("dir", &self.dir)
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
            driver: writer.driver.clone(),
            snap: RefCell::new(None),
        }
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
        let copy = body.record_type() == record_type::TIER_MOVE;
        let epoch = self.take()?.append(body, wall).map_err(drive)?;
        if copy {
            self.driver.note_copy();
        }
        Ok(epoch)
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

    fn snapshot(&self) -> Arc<Catalogue> {
        let last = self.slot.last_epoch();
        let mut snap = self.snap.borrow_mut();
        if let Some(c) = snap.as_ref().filter(|c| c.last_epoch() == last) {
            return c.clone();
        }
        let c = match self.slot.wait() {
            Ok(d) => Arc::new(d.appender().catalogue().clone()),
            // A closed store keeps the last fold seen; the port's writes refuse.
            Err(_) => return snap.clone().unwrap_or_default(),
        };
        *snap = Some(c.clone());
        c
    }

    fn records_after(&self, after: u64) -> Result<Vec<Record>, PortError> {
        // Read under the slot so no append is half written (Q-10345: the whole file, as `DirectPort` reads it).
        let d = self.take()?;
        let bytes = self
            .fs
            .open(&self.dir.join(MANIFEST), OpenMode::Read)
            .and_then(|f| kvik_log::fs::read_whole(&*f, kvik_log::manifest::MAX_MANIFEST_FILE))?;
        drop(d);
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
        Ok(img.records().filter(|r| r.epoch > after).cloned().collect())
    }
}
