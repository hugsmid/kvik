//! The start's own steps run again in a run (`format.md` A.18 Crash and rebuild): what a sealed segment changed under
//! its name, or taken away, asks for. The records held in memory are kept to be reused, the lost list comes from
//! `MANIFEST` again, and no root goes below the one on disk until the steps end.

use std::path::PathBuf;

use super::start::{Known, Start};
use super::{Directories, Group, Position};
use crate::directory::logdir::SegmentRecord;
use crate::directory::{self, Family};

impl Directories {
    /// Reads the group files, the sealed segments and `MANIFEST` again, as a start does, step by step in the next
    /// runs. A call while the steps run begins them again.
    #[doc(hidden)]
    pub fn reread(&mut self) {
        let mut old = match &mut self.starting {
            // Nothing is read yet: the steps to come see the change.
            Some(s) if s.not_begun() => return,
            s => s.take().unwrap_or_default(),
        };
        let mut s = Start::again(std::mem::take(&mut old.known));
        for r in self
            .pending
            .drain(..)
            .chain(self.open.segments.drain(..))
            .chain(self.unwritten.drain(..).flat_map(|g| g.segments))
            .chain(self.handed.drain(..))
        {
            s.know(r, None);
        }
        self.open = Group {
            number: 0,
            segments: Vec::new(),
        };
        self.open_written = None;
        self.full.clear();
        self.on_disk.clear();
        self.stale.clear();
        self.starting = Some(s);
    }

    /// A segment found by the steps, to be listed.
    pub(super) fn found(&mut self, r: SegmentRecord) {
        if r.last() > self.seen {
            self.uncounted.insert(r.last(), r.len);
        }
        self.pending.push(r);
    }

    /// Counts the sealed segments at or below `synced` that the series directory does not cover, each once and in
    /// position order. Not before the first start's steps end: they find the segments below those handed over.
    pub(super) fn count_uncovered(&mut self, synced: Position) {
        if !self.built {
            return;
        }
        while let Some(e) = self.uncounted.first_entry().filter(|e| *e.key() <= synced) {
            let (last, len) = e.remove_entry();
            if last > self.seen {
                self.seen = last;
                if self.series_through.is_none_or(|t| last > t) {
                    self.uncovered.sealed(last, len);
                }
            }
        }
    }

    /// Removes every generation of the full group `number` but the one that holds `crc`: no root will name them
    /// again.
    pub(super) fn keep_only(&self, number: u32, crc: u32) {
        let family = Family::Group(number);
        if self.refused.contains(&family) {
            return;
        }
        let found = self.on_disk.get(&number).and_then(|m| m.get(&crc)).copied();
        let gens = directory::generations(&*self.fs, &self.dir, family);
        let keep = found.or(gens.first().map(|g| g.0));
        for (_, p) in gens.into_iter().filter(|g| Some(g.0) != keep) {
            let _ = self.fs.remove_file(&p);
        }
    }

    /// Removes the group files that describe a sealed segment as it no longer is (Q-13148); `false` while a removal
    /// failed.
    pub(super) fn remove_stale(&mut self) -> bool {
        let (fs, refused) = (&self.fs, &self.refused);
        self.stale.retain(|(number, path): &(u32, PathBuf)| {
            !refused.contains(&Family::Group(*number))
                && fs
                    .remove_file(path)
                    .is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound)
        });
        self.stale.is_empty()
    }
}

impl Start {
    /// The steps run again, with the records an earlier run of them had not used up.
    fn again(known: std::collections::BTreeMap<u64, Vec<Known>>) -> Self {
        let mut s = Start::default();
        s.again = true;
        for k in known.into_values().flatten() {
            s.know(k.record, None);
        }
        s
    }

    /// Keeps `r` to be reused; `file`: the group file that holds it, by its place in `files`.
    pub(super) fn know(&mut self, r: SegmentRecord, file: Option<usize>) {
        let of = self.known.entry(r.file_id).or_default();
        let i = of.iter().position(|k| k.record == r).unwrap_or_else(|| {
            of.push(Known {
                record: r,
                files: Vec::new(),
            });
            of.len() - 1
        });
        of[i].files.extend(file);
    }
}
