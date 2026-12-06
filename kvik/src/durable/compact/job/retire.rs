//! Removal of retired inputs (chunk track design 7.1 C4c1, G-5): the job's second read-back of each holder, then the
//! retirement check run again in the step that removes.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileRef, kind};
use kvik_files::release::{Clocks, Rules};
use kvik_files::retire::{Facts, Kept, retire_check};
use kvik_log::fs::OpenMode;
use kvik_log::name::SegmentName;
use kvik_log::store::{LEASES_DIR, LOG_DIR, MANIFEST};

use super::super::super::lock;
use super::super::super::release::{DeviceReadBack, leases_clear};
use super::super::final_path;
use super::super::run::{DATA_DIR, read_whole};
use super::{Compactor, State};

/// The grace period after the writer's start (design 6.1 item 2).
pub(super) const GRACE: Duration = Duration::from_secs(3_600);
/// Bytes a read-back step reads.
pub(super) const READ_BACK_PIECE: usize = 1 << 20;

/// What a retirement step did.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Retired {
    /// A file was removed or a read-back started.
    Stepped,
    /// Retired files remain on disk, each kept for now.
    Waiting,
    /// No retired file is on disk.
    None,
}

impl Compactor {
    /// One step of retirement over `c`: removes the first retired file the check allows, else starts the read-back
    /// the first kept file lacks.
    pub(super) fn retire(&mut self, c: &Catalogue) -> Retired {
        let on_disk: Vec<FileRef> = c
            .files()
            .filter(|e| e.description.kind == kind::COMPACTED && e.retired.is_some())
            .filter(|e| {
                let d = &e.description;
                self.fs
                    .open(
                        &final_path(&self.dir, d.generation, d.file_id),
                        OpenMode::Read,
                    )
                    .is_ok()
            })
            .map(|e| e.description.file_ref())
            .collect();
        if on_disk.is_empty() {
            return Retired::None;
        }
        let mono = self.clock.monotonic();
        let _ = self
            .leases
            .scan(&*self.fs, &self.dir.join(LEASES_DIR), &self.store_id, mono);
        let local = self.local_segments();
        let written_at = self.written_at();
        let damaged = BTreeSet::new();
        let clocks = Clocks {
            now: self.clock.wall(),
            synchronised: true,
            since_start: self
                .started
                .elapsed(crate::env::Monotonic(mono.as_nanos() as u64)),
        };
        let rules = Rules {
            release_after: self.settings.release_after,
            grace: GRACE,
        };
        for file in on_disk {
            let retired_at = c.file(file).and_then(|e| e.retired).unwrap_or(0);
            let facts = Facts {
                local: &local,
                written_at: &written_at,
                damaged: &damaged,
                leases_clear: leases_clear(&self.leases, mono, retired_at),
            };
            match retire_check(c, file, &facts, &self.evidence, clocks, rules) {
                Ok(r) => {
                    let d = &c.file(r.file()).expect("checked").description;
                    let path = final_path(&self.dir, d.generation, d.file_id);
                    if self.fs.remove_file(&path).is_ok() {
                        let _ = self.fs.sync_dir(&self.dir.join(DATA_DIR));
                        lock(&self.report).removed += 1;
                    }
                    return Retired::Stepped;
                }
                Err(Kept::NoDeviceReadBack(h)) => {
                    let Some(e) = c.file(h) else { continue };
                    let d = &e.description;
                    let path = final_path(&self.dir, d.generation, d.file_id);
                    match DeviceReadBack::start(&*self.fs, &path, d.hash, clocks.now) {
                        Ok(rb) => {
                            self.state = State::ReadBack(Box::new(rb), (h, d.hash));
                            return Retired::Stepped;
                        }
                        Err(_) => continue,
                    }
                }
                Err(_) => {}
            }
        }
        Retired::Waiting
    }

    /// One governed piece of the read-back in progress; its evidence is kept once the whole file is hashed.
    pub(super) fn read_back(&mut self) {
        let State::ReadBack(rb, key) = &mut self.state else {
            return;
        };
        match rb.step(READ_BACK_PIECE) {
            Ok(None) => {}
            Ok(Some(r)) => {
                self.evidence.device.insert(*key, r);
                self.state = State::Plan;
            }
            Err(_) => self.state = State::Plan,
        }
    }

    /// Sealed log segments present in the log directory.
    fn local_segments(&self) -> BTreeSet<FileRef> {
        self.fs
            .read_dir(&self.dir.join(LOG_DIR))
            .map(|v| {
                v.into_iter()
                    .filter_map(|e| SegmentName::parse(&e.name))
                    .filter(|n| n.sealed)
                    .map(|n| FileRef {
                        kind: kind::LOG_SEGMENT,
                        file_id: n.file_id,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The `written_at` of every record of the manifest, by epoch.
    fn written_at(&self) -> BTreeMap<u64, i64> {
        self.fs
            .open(&self.dir.join(MANIFEST), OpenMode::Read)
            .and_then(|f| read_whole(&*f))
            .ok()
            .and_then(|b| kvik_files::image::read(&b, &self.store_id).ok())
            .map(|i| {
                i.records
                    .iter()
                    .map(|p| (p.record.epoch, p.record.written_at))
                    .collect()
            })
            .unwrap_or_default()
    }
}
