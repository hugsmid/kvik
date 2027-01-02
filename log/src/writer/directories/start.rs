//! The start's work for the derived files, in bounded steps (`format.md` A.18 Crash and rebuild). Each call of
//! [`Directories::start_step`] does one of: the listing of `derived/` with the manifest, the root and the series
//! directory read; at most [`GROUPS_PER_STEP`] group files read; the listing of `log/`; at most
//! [`TRAILERS_PER_STEP`] trailers read; at most [`REUSED_PER_STEP`] group records reused, or at most
//! [`DESCRIBE_STEP`] bytes hashed of one segment no valid group lists. So `kvik-maint` creates and seals segments
//! between steps and a shutdown never waits for the rest. The whole costs two small reads per sealed segment and one
//! read of each segment that must be described again; the groups and root are written as they fill and at the end.
//! The same steps run again in a run once a sealed segment changed or left ([`Directories::reread`]).

use std::collections::BTreeMap;

use super::{Directories, Position, Work, kept_series, lost_entries};
use crate::batch::SegmentIdentity;
use crate::block::MAX_BLOCK_FILE;
use crate::directory::catalogue::{Catalogue, DESCRIBE_STEP, Describe, read_trailer};
use crate::directory::logdir::{Group, Root, SegmentRecord};
use crate::directory::{self, DerivedError, Family};
use crate::fs::read_file;
use crate::manifest::read_manifest;
use crate::name::SegmentName;
use crate::sealed_check::holds_own;
use crate::store::{LOG_DIR, MANIFEST};

/// Group files read per step.
pub const GROUPS_PER_STEP: usize = 8;
/// Trailers read per step.
pub const TRAILERS_PER_STEP: usize = 8;
/// Group records reused per step.
pub const REUSED_PER_STEP: usize = 256;

#[derive(Debug, Default)]
enum Stage {
    #[default]
    Begin,
    Groups,
    Listing,
    Trailers,
    Describe,
}

/// A sealed segment as its trailer gives it.
#[derive(Clone, Copy, Debug)]
struct Seen {
    file_id: u64,
    generation: u32,
    last_sequence: u64,
    len: u64,
    file_crc32c: u32,
}

impl Seen {
    /// Whether `r` still describes the segment.
    fn is(&self, r: &SegmentRecord) -> bool {
        r.file_id == self.file_id
            && r.generation == self.generation
            && r.last_sequence == self.last_sequence
            && r.len == self.len
            && r.file_crc32c == self.file_crc32c
    }
}

/// A record that may be reused, and the group files that hold it, by their place in [`Start`]'s `files`.
#[derive(Debug)]
pub(super) struct Known {
    pub(super) record: SegmentRecord,
    pub(super) files: Vec<usize>,
}

/// See the module documentation.
#[derive(Debug, Default)]
pub(super) struct Start {
    /// The steps run again in a run ([`Directories::reread`]), not the start's own.
    pub(super) again: bool,
    stage: Stage,
    groups: Vec<(u32, u64, std::path::PathBuf)>,
    names: Vec<(u64, u32)>,
    next: usize,
    seen: Vec<Seen>,
    /// By `file_id`; more than one where generations of a group describe different files under one name.
    pub(super) known: BTreeMap<u64, Vec<Known>>,
    /// The valid group files read: the group's number and the path.
    files: Vec<(u32, std::path::PathBuf)>,
    describing: Option<Describe>,
    unlisted: u64,
}

impl Start {
    /// Whether no step has read anything yet.
    pub(super) fn not_begun(&self) -> bool {
        matches!(self.stage, Stage::Begin)
    }
}

impl Directories {
    /// One step of the start's work; `true` once it is done.
    pub(super) fn start_step(&mut self, now: std::time::Duration) -> bool {
        let Some(mut s) = self.starting.take() else {
            return true;
        };
        let done = match s.stage {
            Stage::Begin => {
                if self.backing_off(Work::Start, now) {
                    false
                } else if self.begin(&mut s).is_err() {
                    self.failed(Work::Start, now);
                    false
                } else {
                    self.backoff.remove(&Work::Start);
                    s.stage = Stage::Groups;
                    false
                }
            }
            Stage::Groups => {
                self.groups(&mut s);
                false
            }
            Stage::Listing => {
                if !self.backing_off(Work::Start, now) {
                    match self.listing(&mut s) {
                        Ok(()) => {
                            self.backoff.remove(&Work::Start);
                            s.stage = Stage::Trailers;
                        }
                        Err(_) => self.failed(Work::Start, now),
                    }
                }
                false
            }
            Stage::Trailers => {
                self.trailers(&mut s);
                false
            }
            Stage::Describe => self.describe(&mut s),
        };
        if done {
            self.built = true;
            self.stats.unlisted = s.unlisted;
            // Q-13150: held until now, or a seal whose losses cover all below it would hide what the steps still find.
            self.pending.append(&mut self.handed);
        } else {
            self.starting = Some(s);
        }
        done
    }

    /// Whether the first start's first step, which finds the kept series directory, has run.
    pub(super) fn series_read(&self) -> bool {
        self.starting
            .as_ref()
            .is_none_or(|s| s.again || !s.not_begun())
    }

    /// Whether the start's first step has listed the derived files.
    pub(super) fn listed(&self) -> bool {
        self.starting
            .as_ref()
            .is_none_or(|s| !matches!(s.stage, Stage::Begin))
    }

    /// Runs the start's first step now if it has not run, whatever the backoff; `false` if it fails.
    pub(super) fn begun(&mut self) -> bool {
        let Some(mut s) = self.starting.take() else {
            return true;
        };
        let ok = !s.not_begun() || self.begin(&mut s).is_ok();
        if ok && s.not_begun() {
            s.stage = Stage::Groups;
        }
        self.starting = Some(s);
        ok
    }

    fn begin(&mut self, s: &mut Start) -> std::io::Result<()> {
        let fs = self.fs.clone();
        let fs = &*fs;
        directory::remove_temporaries(fs, &self.dir)?;
        let manifest = crate::manifest::read_path(fs, &self.dir.join(MANIFEST)).and_then(|b| {
            let m = read_manifest(&b, &self.store_id).map_err(std::io::Error::other)?;
            Ok((m, b))
        });
        // A start goes on without the lost list; in a run the root on disk, written with one, stands instead.
        let manifest = match manifest {
            Err(e) if s.again => return Err(e),
            m => m.ok(),
        };
        // Q-2870: a void the last run could not finish; failing again keeps the marker for the next start.
        if !s.again && directory::series_voided(fs, &self.dir) {
            let _ = directory::void_series(fs, &self.dir);
        }
        for (family, id, path) in directory::list(fs, &self.dir)? {
            let next = self.next_id.entry(family).or_insert(1);
            *next = (*next).max(id.saturating_add(1));
            if let Family::Group(number) = family {
                s.groups.push((number, id, path));
            }
        }
        let mut cat = Catalogue {
            generation: self.start.generation,
            ..Catalogue::default()
        };
        if let Some((m, b)) = &manifest {
            cat = cat.with_manifest(m, b);
            if let Some(r) = m.records.last() {
                self.epoch = r.epoch;
                self.manifest_end = r.end;
                self.manifest_crc32c = cat.records.get(&r.end).map_or(0, |x| x.1);
            }
            self.lost = lost_entries(m.lost_ranges());
            if !s.again {
                self.start_lost = self.lost.clone();
            }
        }
        // A root still naming a manifest record bounds what a root written during the start may say.
        let root = directory::read_latest(fs, &self.dir, Family::Root, |b| {
            let (f, r) = Root::decode(b, &self.store_id)?;
            if cat.root_matches(f.generation, &r) {
                Ok((f, r))
            } else {
                Err(DerivedError::Invalid("root does not match the manifest"))
            }
        });
        match root {
            Ok(r) => self.floor = r.map_or(Position::default(), |(_, r)| r.through),
            Err(_) => {
                self.refused.insert(Family::Root);
            }
        }
        if s.again {
            return Ok(());
        }
        match kept_series(fs, &self.dir, &self.store_id, &self.start) {
            Some((f, d)) => {
                self.series_through = Some(d.through);
                self.series_entries = d.entries.len() as u64;
                self.kept = (d.stamp != self.start.stamp).then_some((f.written_at, d));
            }
            None => {
                let refused = directory::read_latest(fs, &self.dir, Family::Series, |b| {
                    crate::directory::series::SeriesDirectory::decode(b, &self.store_id)
                })
                .is_err();
                if refused {
                    self.refused.insert(Family::Series);
                }
            }
        }
        Ok(())
    }

    /// Reads the next group files: their records are reused where they still describe a segment, and a file with one
    /// that no longer does is removed after the root is written (Q-13148).
    fn groups(&mut self, s: &mut Start) {
        let fs = self.fs.clone();
        let n = GROUPS_PER_STEP.min(s.groups.len());
        let next: Vec<_> = s.groups.drain(..n).collect();
        for (number, id, path) in next {
            let Ok(b) = read_file(&*fs, &path, MAX_BLOCK_FILE) else {
                continue;
            };
            match Group::decode(&b, &self.store_id) {
                // A group of an earlier store generation (before a restore) is never named again.
                Ok((f, _)) if f.generation != self.start.generation => {
                    let _ = fs.remove_file(&path);
                }
                Ok((f, (g, crc))) if f.file_id == id => {
                    self.on_disk
                        .entry(number)
                        .or_default()
                        .entry(crc)
                        .or_insert(id);
                    let file = s.files.len();
                    s.files.push((number, path));
                    for r in g.segments {
                        s.know(r, Some(file));
                    }
                }
                Ok(_) | Err(DerivedError::Invalid(_)) => {}
                Err(DerivedError::Unsupported(_)) => {
                    self.refused.insert(Family::Group(number));
                }
            }
        }
        if s.groups.is_empty() {
            s.stage = Stage::Listing;
        }
    }

    fn listing(&mut self, s: &mut Start) -> std::io::Result<()> {
        let fs = self.fs.clone();
        // The start may have sealed a segment over a stray's name since: a stray is left out while it is still there.
        let stray = |n: &(u64, u32)| {
            self.strays.contains(n) && {
                let name = SegmentName {
                    generation: n.1,
                    file_id: n.0,
                    sealed: true,
                };
                !holds_own(&*fs, &self.store_id, &name, &self.path_of(n.0, n.1))
            }
        };
        let mut names: Vec<(u64, u32)> = fs
            .read_dir(&self.dir.join(LOG_DIR))?
            .into_iter()
            .filter_map(|e| SegmentName::parse(&e.name).filter(|n| n.sealed))
            .map(|n| (n.file_id, n.generation))
            .filter(|n| !stray(n))
            .collect();
        names.sort_unstable();
        s.names = names;
        Ok(())
    }

    fn path_of(&self, file_id: u64, generation: u32) -> std::path::PathBuf {
        let name = SegmentName {
            generation,
            file_id,
            sealed: true,
        };
        self.dir.join(LOG_DIR).join(name.to_string())
    }

    fn trailers(&mut self, s: &mut Start) {
        let end = (s.next + TRAILERS_PER_STEP).min(s.names.len());
        for i in s.next..end {
            let (file_id, generation) = s.names[i];
            match read_trailer(&*self.fs, &self.path_of(file_id, generation)) {
                Some((len, t)) if t.batch_count > 0 => s.seen.push(Seen {
                    file_id,
                    generation,
                    last_sequence: t.last_sequence,
                    len,
                    file_crc32c: t.file_crc32c,
                }),
                // The gap an unreadable segment leaves holds back every later one (A.18 Contiguity).
                _ => s.unlisted += 1,
            }
        }
        s.next = end;
        if s.next == s.names.len() {
            s.seen.sort_by_key(|x| (x.generation, x.last_sequence));
            s.next = 0;
            s.stage = Stage::Describe;
        }
    }

    /// Reuses the group records that still describe the segments, and describes one other segment a part at a
    /// time; `true` once every segment is done.
    fn describe(&mut self, s: &mut Start) -> bool {
        let mut reused = 0;
        while s.next < s.seen.len() {
            let x = s.seen[s.next];
            if s.describing.is_none() {
                let known = s.known.get(&x.file_id).map_or(&[][..], Vec::as_slice);
                let other = |r: &SegmentRecord| r.generation == x.generation && !x.is(r);
                for k in known.iter().filter(|k| other(&k.record)) {
                    self.stale
                        .extend(k.files.iter().map(|&i| s.files[i].clone()));
                }
                let same = known
                    .iter()
                    .map(|k| &k.record)
                    .chain(&self.handed)
                    .find(|r| x.is(r));
                if let Some(r) = same.cloned() {
                    self.found(r);
                    s.next += 1;
                    reused += 1;
                    if reused == super::start::REUSED_PER_STEP {
                        return false;
                    }
                    continue;
                }
                let id = SegmentIdentity {
                    store_id: self.store_id,
                    file_id: x.file_id,
                    generation: x.generation,
                };
                match Describe::open(&*self.fs, &self.path_of(x.file_id, x.generation), &id) {
                    Some(d) => s.describing = Some(d),
                    None => {
                        s.unlisted += 1;
                        s.next += 1;
                        continue;
                    }
                }
            }
            let d = s.describing.as_mut().expect("set above");
            match d.step(DESCRIBE_STEP) {
                Some(None) => return false,
                Some(Some(r)) => {
                    self.stats.described += 1;
                    self.found(r);
                }
                None => s.unlisted += 1,
            }
            s.describing = None;
            s.next += 1;
            return false;
        }
        // The root is written at the end of the start, also with nothing sealed, so that it names the manifest.
        self.root_dirty = true;
        true
    }
}
