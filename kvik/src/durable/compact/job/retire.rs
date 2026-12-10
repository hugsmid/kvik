//! Removal of retired inputs (chunk track design 7.1 C4c1, G-5): the job's second read-back of each holder, then the
//! retirement check run again in the step that removes.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kvik_files::appender::{Appender, Held};
use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileRef, kind};
use kvik_files::release::{Clocks, Rules};
use kvik_files::retire::{Facts, Kept, holders, past_grace, retire_check};
use kvik_log::fs::OpenMode;
use kvik_log::name::SegmentName;
use kvik_log::store::{LEASES_DIR, LOG_DIR, MANIFEST};

use super::super::super::lock;
use super::super::super::release::{DeviceReadBack, leases_clear};
use super::super::final_path;
use super::super::run::{DATA_DIR, read_whole};
use super::{Compactor, GRACE, RETRY, State};

/// Bytes a read-back step reads.
pub(super) const READ_BACK_PIECE: usize = 1 << 20;

/// Read-backs or unlinks tried for one retired file in a process run before it is left for the next (Q-4512).
pub(super) const TRIES: u32 = 4;

/// What a retirement step did.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Retired {
    /// A file was removed or a read-back started.
    Stepped,
    /// Retired files remain on disk, each kept for now; look again within this.
    Waiting(Duration),
    /// No retired file is on disk that this process run still tries.
    None,
}

/// Attempts at one retired file in this process run.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Tries {
    count: u32,
    next: Duration,
}

impl Compactor {
    /// One step of retirement over `c`, run while the driver is held so the catalogue and `a` are current (design
    /// 7.1: checked in the step that removes): removes every retired file the check allows, else starts the
    /// read-back the first kept file lacks. Also returns the highest record a kept file waits on to be settled: in a
    /// quiet store nothing else appends after it.
    pub(super) fn retire(&mut self, c: &Catalogue, a: &Appender) -> (Retired, Option<u64>) {
        let mono = self.clock.monotonic();
        let since_start = self
            .started
            .elapsed(crate::env::Monotonic(mono.as_nanos() as u64));
        let on_disk: Vec<FileRef> = c
            .files()
            .filter(|e| e.description.kind == kind::COMPACTED && e.retired.is_some())
            .map(|e| e.description.file_ref())
            .filter(|f| {
                let d = &c.file(*f).expect("listed").description;
                self.fs
                    .open(
                        &final_path(&self.dir, d.generation, d.file_id),
                        OpenMode::Read,
                    )
                    .is_ok()
            })
            .collect();
        if on_disk.is_empty() {
            return (Retired::None, None);
        }

        if since_start < GRACE {
            return (Retired::Waiting(GRACE - since_start), None);
        }
        if self
            .leases
            .scan(&*self.fs, &self.dir.join(LEASES_DIR), &self.store_id, mono)
            .is_err()
        {
            return (Retired::Waiting(RETRY), None);
        }
        let local = self.local_segments();
        let written_at = self.written_at();
        let damaged = super::repair::damaged_or_quarantined(&self.latch, c);
        let clocks = Clocks {
            now: self.clock.wall(),
            synchronised: self.engine.synchronised(),
            since_start,
        };
        let rules = Rules {
            release_after: self.settings.release_after,
            grace: GRACE,
        };
        let mut stepped = false;
        let mut settle = None;
        let mut open = false;
        let mut wait = RETRY;
        for file in on_disk {
            let entry = c.file(file).expect("listed");
            let retired_at = entry.retired.unwrap_or(0);
            let last = holders(c, file)
                .iter()
                .filter_map(|h| c.file(*h).and_then(|e| e.published))
                .fold(retired_at, u64::max);
            let facts = Facts {
                local: &local,
                written_at: &written_at,
                damaged: &damaged,
                leases_clear: leases_clear(&self.leases, mono, retired_at),
                irreversible: match a.irreversible(last) {
                    Ok(_) => true,
                    Err(Held::NotSettled) => {
                        settle = settle.max(Some(last));
                        false
                    }
                    Err(Held::Provisional) => false,
                },
            };
            let checked = retire_check(c, file, &facts, &self.evidence, clocks, rules);
            if checked == Err(Kept::Grace) {
                open = true;
                let left = written_at
                    .get(&retired_at)
                    .map(|w| w.saturating_add(GRACE.as_nanos() as i64) - clocks.now)
                    .filter(|_| !past_grace(Some(retired_at), &facts, clocks, rules));
                if let Some(n) = left.filter(|n| *n > 0) {
                    wait = wait.min(Duration::from_nanos(n as u64));
                }
                continue;
            }
            // Unlinks are counted by the file, read-backs by the holder several files may share.
            let key = match checked {
                Ok(_) => Some(file),
                Err(Kept::NoDeviceReadBack(h)) => Some(h),
                Err(_) => None,
            };
            let t = key.and_then(|k| self.tries.get(&k).copied());
            if t.is_some_and(|t| t.count >= TRIES) {
                continue;
            }
            open = true;
            if let Some(t) = t.filter(|t| mono < t.next) {
                wait = wait.min(t.next - mono);
                continue;
            }
            match checked {
                Ok(r) => {
                    let d = &c.file(r.file()).expect("checked").description;
                    let path = final_path(&self.dir, d.generation, d.file_id);
                    if self.fs.remove_file(&path).is_ok() {
                        let _ = self.fs.sync_dir(&self.dir.join(DATA_DIR));
                        lock(&self.report).removed += 1;
                        self.tries.remove(&file);
                        stepped = true;
                    } else {
                        self.tried(file, mono);
                    }
                }
                Err(Kept::NoDeviceReadBack(h)) if !stepped => {
                    self.tried(h, mono);
                    let Some(e) = c.file(h) else { continue };
                    let d = &e.description;
                    let path = final_path(&self.dir, d.generation, d.file_id);
                    if let Ok(rb) = DeviceReadBack::start(&*self.fs, &path, d.hash, clocks.now) {
                        self.state = State::ReadBack(Box::new(rb), (h, d.hash));
                        return (Retired::Stepped, settle);
                    }
                }
                Err(_) => {}
            }
        }
        let r = match (stepped, open) {
            (true, _) => Retired::Stepped,
            (false, true) => Retired::Waiting(wait),
            (false, false) => Retired::None,
        };
        (r, settle)
    }

    /// Counts one attempt at `key` and spaces the next; the last one is counted in the report.
    fn tried(&mut self, key: FileRef, mono: Duration) {
        let t = self.tries.entry(key).or_default();
        t.count += 1;
        t.next = mono + RETRY * t.count;
        if t.count == TRIES {
            lock(&self.report).retire_given_up += 1;
        }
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
