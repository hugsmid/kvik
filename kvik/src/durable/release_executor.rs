//! The release executor (chunk track design §6.2 C3f2): one governed step at a time, the second read-back, the
//! residence record and the unlink, each licensed by a [`Release`] made in that same step (X-1, Q-3617).

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::time::Duration;

use kvik_files::appender::Appender;
use kvik_files::catalogue::Catalogue;
use kvik_files::compaction::compacted_through;
use kvik_files::damage::Damaged;
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_files::record::Body;
use kvik_files::release::{
    Clocks, Evidence, Facts, Held, Release, Rules, expected_positions, open_log_loss, release_check,
};
use kvik_files::residence::{RELEASED_DEEP, RELEASED_NO_COPY, Residence};
use kvik_log::directory::catalogue::read_trailer;
use kvik_log::fs::Fs;
use kvik_log::lease::LeaseTable;
use kvik_log::name::SegmentName;
use kvik_log::store::{LEASES_DIR, LOG_DIR};
use kvik_log::writer::{Halt, SealError, keep_aside};

use super::manifest::listing;
use super::release::{DeviceReadBack, Started, leases_clear};
use crate::env::Monotonic;

/// The segments one residence record names at most. Each record waits for every reader's lease to pass it, up to an
/// hour, so this bounds the release rate: at the largest default segment it keeps up with the maintenance `io_rate`
/// (Q-12875).
pub(crate) const MAX_RECORD_SEGMENTS: usize = 256;

/// The hash of a segment's file, and its length.
type Hashed = (Option<[u8; 32]>, u64);

/// [`Releaser::hash_budget`]: one segment of the default size.
const HASHED_PER_STEP: u64 = 64 << 20;

/// What the executor has done and why it waits (spec §7 Release statistics).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReleaseStats {
    /// Segments unlinked by this process.
    pub released_segments: u64,
    /// Their bytes.
    pub released_bytes: u64,
    /// Bytes of sealed segments still local and inside C(g).
    pub awaiting_bytes: u64,
    /// Why the lowest of them waits, as the check named it.
    pub awaiting_why: Option<String>,
    /// Checks at the unlink that held a segment the check at the record had passed: a statistic, not a fault.
    pub held_at_unlink: u64,
    /// Device read-backs that did not match the manifest's hash (the holder is held, never released).
    pub read_back_mismatches: u64,
    /// Device read-backs whose cache drop the file system could not do (the holder is held for the process run,
    /// Q-4531).
    pub read_back_cache_kept: u64,
    /// Steps that failed with an I/O error and are retried.
    pub step_errors: u64,
    /// Of `released_segments`, those a retired file named by a file-scoped loss met, abandoned or back (A1.4).
    pub released_under_file_loss: u64,
}

/// The state around a release that the catalogue does not hold.
pub(crate) struct Inputs<'a> {
    pub(crate) fs: &'a dyn Fs,
    pub(crate) dir: &'a Path,
    pub(crate) store_id: [u8; 16],
    /// Engine clock (nanoseconds) and whether it is synchronised.
    pub(crate) now: i64,
    pub(crate) synchronised: bool,
    pub(crate) monotonic: Monotonic,
    /// Compacted files marked damaged in this process run or quarantined (Q-7086).
    pub(crate) damaged: &'a Damaged,
    pub(crate) backup: Option<kvik_files::release::Backup>,
    /// Bytes a read-back step may read.
    pub(crate) budget: usize,
}

/// One step's outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Did {
    /// No sealed segment inside C(g) is local below the highest.
    Nothing,
    /// A piece of a device read-back.
    Read,
    /// A residence record was appended whose lowest segment is this one.
    Recorded((u32, u64)),
    /// The segment was unlinked.
    Unlinked((u32, u64)),
    /// A file taken for a released segment, and not it, was moved aside.
    KeptAside,
    /// The segment waits.
    Held(Held),
    /// A removal's durability is unknown: nothing more in this process run (Q-7101, H-7).
    Faulted,
}

/// Where the executor's records go: the store's manifest routes a failed write to the store's fault (Q-4530).
pub(crate) trait Records {
    /// The appender, read only.
    fn appender(&self) -> &Appender;
    /// Appends and syncs `body`.
    fn append(&mut self, body: Body, written_at: i64) -> io::Result<u64>;
    /// Settles `epoch`.
    fn settle(&mut self, epoch: u64, written_at: i64) -> io::Result<()>;
    /// Routes a failed directory sync after an unlink to the store's fault (Q-7101); the first fault is kept.
    fn fault(&mut self, path: &Path, e: &io::Error);
}

impl Records for Appender {
    fn appender(&self) -> &Appender {
        self
    }
    fn append(&mut self, body: Body, written_at: i64) -> io::Result<u64> {
        Appender::append(self, body, written_at).map_err(io::Error::other)
    }
    fn settle(&mut self, epoch: u64, written_at: i64) -> io::Result<()> {
        Appender::settle(self, epoch, written_at)
            .map(|_| ())
            .map_err(io::Error::other)
    }
    fn fault(&mut self, _: &Path, _: &io::Error) {}
}

/// What every segment's check in one step shares.
struct State {
    held: bool,
    expected_positions: u64,
    seed_through: Option<u64>,
}

/// See the module documentation.
pub(crate) struct Releaser {
    started: Started,
    rules: Rules,
    evidence: Evidence,
    reading: Option<(FileRef, [u8; 32], DeviceReadBack)>,
    written_at: BTreeMap<u64, i64>,
    stats: ReleaseStats,
    faulted: bool,
    mismatched: Vec<(FileRef, [u8; 32])>,
    /// The segments the next release record is to name, then those the last one of this process named: the hash the file
    /// had, not the manifest's when it is damaged, `None` where its header was another segment's, and its length.
    hashed: BTreeMap<(u32, u64), Hashed>,
    /// Bytes of segments hashed in one step, the last file read whole.
    pub(crate) hash_budget: u64,
}

impl Releaser {
    pub(crate) fn new(started: Monotonic, rules: Rules) -> Self {
        Self {
            started: Started(started),
            rules,
            evidence: Evidence::default(),
            reading: None,
            written_at: BTreeMap::new(),
            stats: ReleaseStats::default(),
            faulted: false,
            mismatched: Vec::new(),
            hashed: BTreeMap::new(),
            hash_budget: HASHED_PER_STEP,
        }
    }

    pub(crate) fn stats(&self) -> &ReleaseStats {
        &self.stats
    }

    /// Whether a removal's durability is unknown (Q-7101): set for the rest of the process run.
    pub(crate) fn faulted(&self) -> bool {
        self.faulted
    }

    /// Holders whose device read-back did not match, with the compared hash, since the last call (Q-7083).
    pub(crate) fn take_mismatches(&mut self) -> Vec<(FileRef, [u8; 32])> {
        std::mem::take(&mut self.mismatched)
    }

    #[cfg(test)]
    pub(crate) fn reading_for_test(&self) -> Option<FileRef> {
        self.reading.as_ref().map(|(f, _, _)| *f)
    }

    /// Drops what was read of `f`, whose file was replaced.
    pub(crate) fn forget(&mut self, f: FileRef) {
        self.reading.take_if(|(g, _, _)| *g == f);
        self.mismatched.retain(|(g, _)| *g != f);
        self.evidence.device.retain(|(g, _), _| *g != f);
    }

    /// One step: a piece of a read-back, or one check and the action it licenses. `leases` is the compactor's one
    /// table (Q-7095), scanned in the step that unlinks.
    pub(crate) fn step(
        &mut self,
        m: &mut impl Records,
        x: &Inputs,
        leases: &mut LeaseTable,
    ) -> io::Result<Did> {
        if self.faulted {
            return Ok(Did::Faulted);
        }
        let r = self.step_once(m, x, leases);
        if r.is_err() {
            self.stats.step_errors += 1;
        }
        r
    }

    fn step_once(
        &mut self,
        m: &mut impl Records,
        x: &Inputs,
        leases: &mut LeaseTable,
    ) -> io::Result<Did> {
        if let Some((r, hash, rb)) = &mut self.reading {
            let done = match rb.step(x.budget) {
                Ok(Some(done)) => done,
                Ok(None) => return Ok(Did::Read),
                Err(e) => {
                    self.reading = None;
                    self.stats.awaiting_why = Some(format!("read-back: {e}"));
                    return Err(e);
                }
            };
            if !done.matched {
                self.stats.read_back_mismatches += 1;
                self.mismatched.push((*r, *hash));
            } else if !done.cache_dropped {
                self.stats.read_back_cache_kept += 1;
            }
            self.evidence.device.insert((*r, *hash), done);
            self.reading = None;
            return Ok(Did::Read);
        }
        if self.keep_aside(m, x)? {
            return Ok(Did::KeptAside);
        }
        let a = m.appender();
        let local = local_sealed(
            x.fs,
            x.dir,
            x.store_id,
            a.catalogue(),
            a.catalogue().generation(),
        )?;
        let Some(&id) = local.first() else {
            self.stats.awaiting_bytes = 0;
            self.stats.awaiting_why = None;
            return Ok(Did::Nothing);
        };
        self.refresh(a, x)?;
        let a = m.appender();
        let g = a.catalogue().generation();
        let seg = FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: id,
        };
        let recorded = a.catalogue().released().get(&seg).copied();
        let st = self.state(a, x);
        let check = self.check(a.catalogue(), &st, x, &local, id);
        self.stats.awaiting_bytes = awaiting(a.catalogue(), x, &local, g);
        let release = match check {
            Ok(r) => r,
            Err(Held::NoDeviceReadBack(h)) if !self.unusable(a.catalogue(), h) => {
                // Q-12447: the reason holds from the start of the read-back, so awaiting bytes never go unexplained.
                self.stats.awaiting_why = Some(format!("{:?}", Held::NoDeviceReadBack(h)));
                return self.start_read_back(a.catalogue(), x, h);
            }
            Err(h) => {
                if recorded.is_some() {
                    self.stats.held_at_unlink += 1;
                }
                self.stats.awaiting_why = Some(format!("{h:?}"));
                return Ok(Did::Held(h));
            }
        };
        let Some(epoch) = recorded else {
            let segments = self.releasable(a.catalogue(), &st, x, local)?;
            let Some(segments) = self.hashed_first(x, segments)? else {
                return Ok(Did::Read);
            };
            let named: Vec<_> = segments.iter().map(|d| (d.generation, d.file_id)).collect();
            m.append(
                Residence {
                    segments,
                    // The check passed under the backup rows (3.3), so the copy is deep.
                    residence: if x.backup.is_some() {
                        RELEASED_DEEP
                    } else {
                        RELEASED_NO_COPY
                    },
                }
                .to_body(),
                x.now,
            )?;
            self.hashed.retain(|s, _| named.contains(s));
            for (&(g, id), &(_, len)) in &self.hashed {
                listing::take_for_released(segment_path(x.dir, g, id), x.store_id, len);
            }
            return Ok(Did::Recorded(release.segment()));
        };
        // 6.4 row 3: the record unlinks nothing by itself; it must be irreversible and no reader may predate it.
        if a.irreversible(epoch).is_err() {
            m.settle(epoch, x.now)?;
            if m.appender().irreversible(epoch).is_err() {
                self.stats.held_at_unlink += 1;
                self.stats.awaiting_why = Some(format!("{:?}", Held::Manifest));
                return Ok(Did::Held(Held::Manifest));
            }
        }
        let lease_now = Duration::from_nanos(x.monotonic.0);
        leases.scan(x.fs, &x.dir.join(LEASES_DIR), &x.store_id, lease_now)?;
        if !leases_clear(leases, lease_now, epoch) {
            self.stats.held_at_unlink += 1;
            self.stats.awaiting_why = Some("Leases".into());
            return Ok(Did::Held(Held::Order));
        }
        self.unlink(m, x, release)
    }

    fn state(&self, a: &Appender, x: &Inputs) -> State {
        let g = a.catalogue().generation();
        State {
            held: a.holds(),
            expected_positions: expected_positions(a.catalogue(), g),
            seed_through: seed_through(x, g),
        }
    }

    /// The segments one record may name, ascending from the lowest of `local`: each passes the check as if those
    /// below it were gone. The unlinks go in the same order, each on a check of its own (X-1).
    fn releasable(
        &self,
        c: &Catalogue,
        st: &State,
        x: &Inputs,
        mut local: BTreeSet<u64>,
    ) -> io::Result<Vec<FileDescription>> {
        let mut out = Vec::new();
        while let Some(&id) = local.first()
            && out.len() < MAX_RECORD_SEGMENTS
        {
            let seg = FileRef {
                kind: kind::LOG_SEGMENT,
                file_id: id,
            };
            if c.released().contains_key(&seg) || self.check(c, st, x, &local, id).is_err() {
                break;
            }
            let f = c
                .file(seg)
                .ok_or_else(|| io::Error::other("a checked segment left the catalogue"))?;
            out.push(f.description.clone());
            local.remove(&id);
        }
        Ok(out)
    }

    /// The hashes of the files of `segments` before a record names them, [`Self::hash_budget`] a step: `None` while some
    /// are left to read. The record ends below a file that cannot be read.
    fn hashed_first(
        &mut self,
        x: &Inputs,
        mut segments: Vec<FileDescription>,
    ) -> io::Result<Option<Vec<FileDescription>>> {
        let mut read = 0;
        for i in 0..segments.len() {
            let (generation, file_id) = (segments[i].generation, segments[i].file_id);
            if self.hashed.contains_key(&(generation, file_id)) {
                continue;
            }
            if read >= self.hash_budget {
                return Ok(None);
            }
            let path = segment_path(x.dir, generation, file_id);
            let name = SegmentName {
                generation,
                file_id,
                sealed: true,
            };
            let of = || {
                let hash =
                    kvik_log::sealed_check::hash_unless_another(x.fs, &x.store_id, &name, &path)?;
                Ok((hash, x.fs.open(&path, kvik_log::fs::OpenMode::Read)?.len()?))
            };
            match of() {
                Ok(h) => {
                    read += h.1;
                    self.hashed.insert((generation, file_id), h);
                }
                Err(e) if i == 0 => {
                    self.stats.awaiting_why = Some(format!("hash: {e}"));
                    return Err(e);
                }
                Err(_) => {
                    segments.truncate(i);
                    break;
                }
            }
        }
        Ok(Some(segments))
    }

    fn check(
        &self,
        c: &Catalogue,
        st: &State,
        x: &Inputs,
        local: &BTreeSet<u64>,
        id: u64,
    ) -> Result<Release, Held> {
        let g = c.generation();
        let seg = FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: id,
        };
        let range = c.file(seg).and_then(|f| f.description.range);
        let open_loss = range.and_then(|r| open_log_loss(c, id, r));
        let f = Facts {
            segment: (g, id),
            last_commit: last_commit(x, g, id),
            local,
            written_at: &self.written_at,
            expected_positions: st.expected_positions,
            damaged: x.damaged,
            manifest_held: st.held,
            open_loss,
            seed_through: st.seed_through,
            backup: x.backup,
            has_labels: has_labels(x, g, id),
            labels_through: None,
        };
        let clocks = Clocks {
            now: x.now,
            synchronised: x.synchronised,
            since_start: self.started.elapsed(x.monotonic),
        };
        release_check(c, &f, &self.evidence, clocks, self.rules)
    }

    /// Reads the record times the check needs and marks every live compacted file as read back at publish:
    /// a publish follows only a passed canonical read-back (step 4 of the run, Q-4460).
    fn refresh(&mut self, a: &Appender, x: &Inputs) -> io::Result<()> {
        let last = a.catalogue().last_epoch();
        if self.written_at.keys().next_back().is_none_or(|e| *e < last) {
            let bytes = kvik_log::manifest::read_open(&*x.fs.open(
                &x.dir.join(kvik_files::MANIFEST),
                kvik_log::fs::OpenMode::Read,
            )?)?;
            if let Ok(img) = kvik_files::image::read(&bytes, &x.store_id) {
                self.written_at = img.records().map(|r| (r.epoch, r.written_at)).collect();
            }
        }
        for f in a.catalogue().live() {
            if f.description.kind == kind::COMPACTED && f.published.is_some() {
                self.evidence
                    .at_publish
                    .insert((f.description.file_ref(), f.description.hash));
            }
        }
        Ok(())
    }

    /// Whether the holder's latest read-back of this process run cannot license a removal: a mismatch is held until
    /// a repair replaces the file (6.4), a kept cache until the next process run (Q-4531), never re-read at once.
    fn unusable(&self, c: &Catalogue, h: FileRef) -> bool {
        c.file(h).is_some_and(|f| {
            self.evidence
                .device
                .get(&(h, f.description.hash))
                .is_some_and(|b| !b.matched || !b.cache_dropped)
        })
    }

    fn start_read_back(&mut self, c: &Catalogue, x: &Inputs, h: FileRef) -> io::Result<Did> {
        let Some(f) = c.file(h) else {
            return Ok(Did::Held(Held::NoDeviceReadBack(h)));
        };
        let path = crate::durable::compact::final_path(x.dir, f.description.generation, h.file_id);
        let rb = DeviceReadBack::start(x.fs, &path, f.description.hash, x.now)?;
        self.reading = Some((h, f.description.hash, rb));
        Ok(Did::Read)
    }

    /// Moves aside a file that readers take for a released segment and that is not it, if one is there, before another
    /// release leaves a gap above it (Q-13690). One that cannot be moved holds every release.
    fn keep_aside(&mut self, m: &mut impl Records, x: &Inputs) -> io::Result<bool> {
        let log = x.dir.join(LOG_DIR);
        let entries = x.fs.read_dir(&log)?;
        let c = m.appender().catalogue();
        let strays = listing::taken_for_released(x.fs, x.dir, x.store_id, c, entries);
        let Some(path) = strays.first() else {
            return Ok(false);
        };
        self.stats.awaiting_why = Some("Stray".into());
        match keep_aside(x.fs, &log, path, &Halt::default()) {
            Ok(_) => Ok(true),
            Err(SealError::Fault(f)) => {
                let e = io::Error::new(f.kind, f.message);
                m.fault(&log, &e);
                self.faulted = true;
                self.stats.awaiting_why = Some("Fault".into());
                Err(e)
            }
            Err(SealError::Blocked(kind)) => Err(kind.into()),
            Err(SealError::Halted) => Err(io::ErrorKind::Interrupted.into()),
        }
    }

    fn unlink(&mut self, m: &mut impl Records, x: &Inputs, r: Release) -> io::Result<Did> {
        let under_file_loss = r.under_file_loss();
        let (generation, file_id) = r.segment();
        let log = x.dir.join(LOG_DIR);
        let path = segment_path(x.dir, generation, file_id);
        let name = SegmentName {
            generation,
            file_id,
            sealed: true,
        };
        // A.12: what lies under a released name may be a stray put there since the listing, never deleted.
        let known = self.hashed.get(&r.segment()).and_then(|h| h.0);
        let is_it = listing::is_released_now(x.fs, x.dir, x.store_id, &name, known)
            .inspect_err(|e| self.stats.awaiting_why = Some(format!("hash: {e}")))?;
        if !is_it {
            self.stats.awaiting_why = Some("Stray".into());
            return Err(io::Error::other(format!(
                "{name} is not the segment released"
            )));
        }
        let len = x.fs.open(&path, kvik_log::fs::OpenMode::Read)?.len()?;
        x.fs.remove_file(&path)?;
        listing::forget_released(path, x.store_id);
        self.hashed.remove(&r.segment());
        // A segment back after a crash is checked and unlinked again (Q-7102), but a failed sync is never retried
        // (spec §3 Sync primitive): the removal's durability is unknown, so it is the store's fault (Q-7101).
        if let Err(e) = x.fs.sync_dir(&log) {
            m.fault(&log, &e);
            self.faulted = true;
            self.stats.awaiting_why = Some("Fault".into());
            return Err(e);
        }
        self.stats.released_segments += 1;
        self.stats.released_bytes += len;
        self.stats.released_under_file_loss += u64::from(under_file_loss);
        Ok(Did::Unlinked(r.segment()))
    }
}

/// The log's sealed segments of generation `g` present in its directory, by `file_id`; no stray (format.md A.12).
pub(crate) fn local_sealed(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    c: &Catalogue,
    g: u32,
) -> io::Result<BTreeSet<u64>> {
    let entries = fs.read_dir(&dir.join(LOG_DIR))?;
    Ok(listing::sealed_by_catalogue(fs, dir, store_id, c, entries)
        .into_iter()
        .filter(|s| s.0 == g)
        .map(|s| s.1)
        .collect())
}

/// Bytes of the local sealed segments of `g` whose positions are all at or below C(g).
fn awaiting(c: &Catalogue, x: &Inputs, local: &BTreeSet<u64>, g: u32) -> u64 {
    let Some(&through) = compacted_through(c).get(&g) else {
        return 0;
    };
    local
        .iter()
        .filter(|id| {
            c.file(FileRef {
                kind: kind::LOG_SEGMENT,
                file_id: **id,
            })
            .and_then(|f| f.description.range)
            .is_some_and(|(_, b)| b.1 <= through)
        })
        .filter_map(|id| read_trailer(x.fs, &segment_path(x.dir, g, *id)).map(|(len, _)| len))
        .sum()
}

/// Whether the segment's A.8 index carries `has_labels`; an unreadable or absent index holds it (Q-10071).
fn has_labels(x: &Inputs, g: u32, id: u64) -> bool {
    kvik_log::directory::catalogue::read_index(x.fs, &segment_path(x.dir, g, id))
        .is_none_or(|i| i.flags & kvik_log::body::INDEX_HAS_LABELS != 0)
}

/// The segment's last commit time from its trailer; unreadable holds it (the hold never ends).
fn last_commit(x: &Inputs, g: u32, id: u64) -> i64 {
    read_trailer(x.fs, &segment_path(x.dir, g, id)).map_or(i64::MAX, |(_, t)| t.last_commit_time)
}

pub(crate) fn segment_path(dir: &Path, generation: u32, file_id: u64) -> std::path::PathBuf {
    dir.join(LOG_DIR).join(
        SegmentName {
            generation,
            file_id,
            sealed: true,
        }
        .to_string(),
    )
}

/// The last sequence of generation `g` the registry file covers: the seed precondition 8 reads.
fn seed_through(x: &Inputs, g: u32) -> Option<u64> {
    kvik_log::registry::read_latest(x.fs, x.dir, &x.store_id)
        .ok()
        .flatten()
        .map(|(_, f)| f)
        .filter(|f| f.generation == g)
        .map(|f| f.through)
}
