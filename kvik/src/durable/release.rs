//! The grace hour, the lease-epoch check and the device read-back that license a release (chunk track design 6.1 items
//! 4 and 5, C3f1). The executor (C3f2) and retirement (C4c1) use these and build none of them again.

use std::io;
use std::path::Path;
use std::time::Duration;

use kvik_files::release::ReadBack;
use kvik_log::fs::{Fs, FsFile, OpenMode};
use kvik_log::lease::LeaseTable;
use sha2::{Digest, Sha256};

use crate::env::Monotonic;

/// The writer's start on the monotonic clock: the origin of the grace hour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Started(pub(crate) Monotonic);

impl Started {
    /// Monotonic time since the start; zero if the clock reads earlier.
    pub(crate) fn elapsed(self, now: Monotonic) -> Duration {
        Duration::from_nanos(now.0.saturating_sub(self.0.0))
    }
}

/// Whether no live lease names an epoch older than `record_epoch`, the residence record's (6.1, X-6). An invalid
/// lease counts as epoch 0 and so holds every release.
pub(crate) fn leases_clear(leases: &LeaseTable, now: Duration, record_epoch: u64) -> bool {
    leases
        .oldest_live_epoch(now)
        .is_none_or(|e| e >= record_epoch)
}

/// A read-back of one file from the device, in pieces a governed step takes one at a time (6.1 item 4, Q-3577,
/// Q-3589).
pub(crate) struct DeviceReadBack {
    file: Box<dyn FsFile>,
    expected: [u8; 32],
    started_at: i64,
    cache_dropped: bool,
    hasher: Sha256,
    offset: u64,
    len: u64,
    buf: Vec<u8>,
}

impl DeviceReadBack {
    /// Opens the file and drops its cached pages; `started_at` is the engine clock now.
    pub(crate) fn start(
        fs: &dyn Fs,
        path: &Path,
        expected: [u8; 32],
        started_at: i64,
    ) -> io::Result<Self> {
        let file = fs.open(path, OpenMode::Read)?;
        let cache_dropped = file.drop_cache()?;
        let len = file.len()?;
        Ok(Self {
            file,
            expected,
            started_at,
            cache_dropped,
            hasher: Sha256::new(),
            offset: 0,
            len,
            buf: Vec::new(),
        })
    }

    /// Reads at most `budget` more bytes (at least one); the evidence once the whole file is read.
    pub(crate) fn step(&mut self, budget: usize) -> io::Result<Option<ReadBack>> {
        self.step_feeding(budget, &mut |_| {})
    }

    /// [`Self::step`], handing each piece read to `feed` before it is hashed, so one device read serves the hash and
    /// another check of the same bytes (repair design A1.3).
    pub(crate) fn step_feeding(
        &mut self,
        budget: usize,
        feed: &mut dyn FnMut(&[u8]),
    ) -> io::Result<Option<ReadBack>> {
        let want = budget
            .max(1)
            .min(usize::try_from(self.len - self.offset).unwrap_or(usize::MAX));
        self.buf.resize(want, 0);
        let buf = &mut self.buf[..want];
        if !buf.is_empty() {
            let n = self.file.read_at(buf, self.offset)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "file shorter than its length",
                ));
            }
            feed(&buf[..n]);
            self.hasher.update(&buf[..n]);
            self.offset += n as u64;
        }
        if self.offset < self.len {
            return Ok(None);
        }
        let got: [u8; 32] = self.hasher.clone().finalize().into();
        Ok(Some(ReadBack {
            started_at: self.started_at,
            cache_dropped: self.cache_dropped,
            matched: got == self.expected,
        }))
    }
}

#[cfg(test)]
#[path = "release_tests.rs"]
mod tests;
