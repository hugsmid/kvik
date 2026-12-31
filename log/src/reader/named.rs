//! A sealed segment's name, checked against its header at first use (`format.md` A.12, Q-12687): nothing is taken from
//! a segment, nor ruled out by its index, before its header agrees with its name.

use std::collections::HashSet;

use super::files::read_at_full;
use super::{LogReader, ReaderError};
use crate::fs::{FsFile, OpenMode};
use crate::header::{FileHeader, HEADER_LEN};
use crate::name::SegmentName;
use crate::sealed_check::{Named, OnDisk, is_own, judge, named_by};

/// Why nothing is taken from a sealed segment.
#[derive(Debug)]
pub(super) enum Refused {
    /// It does not read, or it is listed and its header disagrees with its name.
    Unreadable,
    /// Its header does not decode.
    Undecodable,
    /// It is an identical copy of another segment.
    Copy,
    /// Its header refuses the call.
    Error(ReaderError),
}

/// A segment as a call over a listing meets it.
#[derive(Debug)]
pub(super) enum Met<T> {
    /// What was read of it, its header agreeing with its name.
    Read(T),
    /// Left to its own checks.
    Unreadable,
    /// A copy below the mark: left out.
    Copy,
}

impl LogReader {
    /// Judges segment `n` by `head`, its first bytes: [`Named::Refused`] is the error. An unsealed segment is judged
    /// by its scan alone. The manifest is read only when they disagree.
    pub(super) fn named(&self, n: SegmentName, head: &[u8]) -> Result<Named, ReaderError> {
        if !n.sealed {
            return Ok(Named::Own);
        }
        let header = head.get(..HEADER_LEN).and_then(FileHeader::decode);
        if let Some(h) = &header {
            if is_own(&self.store_id, &n, h) {
                return Ok(Named::Own);
            }
            if h.store_id == self.store_id && self.verified.copy_of(n) == Some(named_by(h)) {
                return Ok(Named::Copy);
            }
        }
        let fs = &*self.cfg.fs;
        let manifest = OnDisk::beside(fs, &self.log_dir, &self.store_id);
        let path = self.log_dir.join(n.to_string());
        let judged = judge(fs, &self.store_id, &n, &path, header.as_ref(), &manifest);
        match (judged, header) {
            (Named::Refused(e), _) => Err(e.into()),
            (Named::Copy, Some(h)) => {
                self.verified.set_copy(n, named_by(&h));
                Ok(Named::Copy)
            }
            // Not remembered: it is judged by the unsealed file beside it, which the next seal takes away.
            (Named::Beside(_), _) => Ok(Named::Copy),
            (judged, _) => Ok(judged),
        }
    }

    /// Whether what stands under the name of segment `file_id` is that segment, readable or not: something is there,
    /// and it is no copy of another.
    pub(super) fn stands(&self, file_id: u64, generation: u32) -> Result<bool, ReaderError> {
        let Some((n, f)) = self.probe(file_id, generation)? else {
            return Ok(false);
        };
        Ok(!self.holds_copy(n, &*f))
    }

    /// Whether `f`, open under the name `n`, is known to be a copy of another segment.
    fn holds_copy(&self, n: SegmentName, f: &dyn FsFile) -> bool {
        let mut head = [0u8; HEADER_LEN];
        n.sealed
            && read_at_full(f, &mut head, 0)
                .is_ok_and(|got| matches!(self.named(n, &head[..got]), Ok(Named::Copy)))
    }

    /// Leaves one name a file id in `names`, sorted by it: the first that is no copy, as an id is never used twice
    /// (A.12), so one of several is astray. No file is read where each id has one name.
    pub(super) fn one_name_an_id(&self, names: Vec<SegmentName>) -> Vec<SegmentName> {
        let mut out: Vec<SegmentName> = Vec::with_capacity(names.len());
        for of_id in names.chunk_by(|a, b| a.file_id == b.file_id) {
            let own = match of_id {
                [_] => None,
                _ => of_id.iter().find(|n| {
                    let path = self.log_dir.join(n.to_string());
                    let open = || self.cfg.fs.open(&path, OpenMode::Read);
                    !n.sealed || !open().is_ok_and(|f| self.holds_copy(**n, &*f))
                }),
            };
            out.push(*own.unwrap_or(&of_id[0]));
        }
        out
    }

    /// `read` of the segment a listing names `name`. A copy of a segment with the same file id in another generation
    /// hides it, as a listing keeps one name a file id: `name` becomes the original's. A copy under the mark's name,
    /// or one of a segment a lookup took a fact from, is unreadable: what stood there is gone.
    pub(super) fn meet<T>(
        &self,
        name: &mut SegmentName,
        mark_file: u64,
        read: impl Fn(SegmentName) -> Result<T, Refused>,
    ) -> Result<Met<T>, ReaderError> {
        let mut got = read(*name);
        if matches!(got, Err(Refused::Copy)) {
            if name.file_id == mark_file {
                return Ok(Met::Unreadable);
            }
            match self.hidden_by(*name) {
                Some(original) => {
                    *name = original;
                    got = read(original);
                }
                None if self.caches.stood.contains_key(&name.file_id) => {
                    return Ok(Met::Unreadable);
                }
                None => return Ok(Met::Copy),
            }
        }
        match got {
            Ok(t) => Ok(Met::Read(t)),
            Err(Refused::Error(e)) => Err(e),
            Err(Refused::Unreadable | Refused::Undecodable | Refused::Copy) => Ok(Met::Unreadable),
        }
    }

    /// Takes the copies already met out of a listing's `names`, as [`LogReader::meet`] does. One whose header no
    /// longer names its original is forgotten, with what is cached under its file id, and stays (Q-12820).
    pub(super) fn without_copies(&mut self, names: &mut Vec<SegmentName>, mark_file: u64) {
        if !self.verified.any_copy() {
            return;
        }
        let mut put_right = HashSet::new();
        names.retain_mut(|n| {
            let Some(original) = self.verified.copy_of(*n) else {
                return true;
            };
            if n.file_id == mark_file {
                return true;
            }
            if !self.still_names(*n, original) {
                self.verified.forget_copy(*n);
                put_right.insert(n.file_id);
                return true;
            }
            self.hidden_by(*n).map(|original| *n = original).is_some()
        });
        if !put_right.is_empty() {
            let mut keep: HashSet<u64> = names.iter().map(|n| n.file_id).collect();
            keep.retain(|id| !put_right.contains(id));
            self.caches.keep_listed(&keep);
        }
    }

    /// Forgets the copies met below segment `upto`, but for one under the mark's name, whose header no longer names
    /// their original, as [`LogReader::without_copies`] does; whether there were any (Q-12820).
    pub(super) fn copies_put_right(&mut self, upto: u64, mark_file: u64) -> bool {
        let mut any = false;
        for (n, original) in self.verified.copies_met() {
            if n.file_id <= upto && n.file_id != mark_file && !self.still_names(n, original) {
                self.verified.forget_copy(n);
                self.caches.drop_segment(n.file_id);
                any = true;
            }
        }
        any
    }

    /// Whether the header under the name `n` names `original`.
    fn still_names(&self, n: SegmentName, original: SegmentName) -> bool {
        let mut head = [0u8; HEADER_LEN];
        self.cfg
            .fs
            .open(&self.log_dir.join(n.to_string()), OpenMode::Read)
            .and_then(|f| read_at_full(&*f, &mut head, 0))
            .is_ok_and(|got| got == HEADER_LEN)
            && FileHeader::decode(&head)
                .is_some_and(|h| h.store_id == self.store_id && named_by(&h) == original)
    }

    /// The original of the copy `n`, if both have one file id; not one the held manifest names released and that is
    /// gone, which a listing without the copy would not name either.
    fn hidden_by(&self, n: SegmentName) -> Option<SegmentName> {
        let released = |o: &SegmentName| {
            let p = self.manifest.released.as_ref();
            p.is_some_and(|p| p.segments.contains(&(o.generation, o.file_id)))
                && matches!(self.stands(o.file_id, o.generation), Ok(false))
        };
        self.verified
            .copy_of(n)
            .filter(|original| original.file_id == n.file_id && !released(original))
    }
}
