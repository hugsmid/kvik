//! A sealed segment's name, checked against its header at first use (`format.md` A.12, Q-12687): nothing is taken from
//! a segment, nor ruled out by its index, before its header agrees with its name.

use super::{LogReader, ReaderError};
use crate::header::{FileHeader, HEADER_LEN};
use crate::name::SegmentName;
use crate::sealed_check::{Named, is_own, judge, listed_on_disk, named_by};

/// Why nothing is taken from a sealed segment.
#[derive(Debug)]
pub(super) enum Refused {
    /// It does not read, or its header does not decode, or it is listed and its header disagrees with its name.
    Unreadable,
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
        let listed = |n: &SegmentName| {
            listed_on_disk(fs, &self.cfg.dir, &self.store_id).contains(&(n.generation, n.file_id))
        };
        let path = self.log_dir.join(n.to_string());
        let judged = judge(fs, &self.store_id, &n, &path, header.as_ref(), &listed);
        match (judged, header) {
            (Named::Refused(e), _) => Err(e.into()),
            (Named::Copy, Some(h)) => {
                self.verified.set_copy(n, named_by(&h));
                Ok(Named::Copy)
            }
            (judged, _) => Ok(judged),
        }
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
                None if self.caches.stood.contains(&name.file_id) => return Ok(Met::Unreadable),
                None => return Ok(Met::Copy),
            }
        }
        match got {
            Ok(t) => Ok(Met::Read(t)),
            Err(Refused::Error(e)) => Err(e),
            Err(Refused::Unreadable | Refused::Copy) => Ok(Met::Unreadable),
        }
    }

    /// Takes the copies already met out of a listing's `names`, as [`LogReader::meet`] does.
    pub(super) fn without_copies(&self, names: &mut Vec<SegmentName>, mark_file: u64) {
        if !self.verified.any_copy() {
            return;
        }
        names.retain_mut(|n| {
            if n.file_id == mark_file || self.verified.copy_of(*n).is_none() {
                return true;
            }
            self.hidden_by(*n).map(|original| *n = original).is_some()
        });
    }

    /// The original of the copy `n`, if both have one file id.
    fn hidden_by(&self, n: SegmentName) -> Option<SegmentName> {
        self.verified
            .copy_of(n)
            .filter(|original| original.file_id == n.file_id)
    }
}
