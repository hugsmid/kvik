//! The fold of `0x2B`, a log segment withdrawn (`format.md` A.14 `0x2B`; Q-11576).

use kvik_log::manifest::{LostRange, RecordPosition};

use super::loss::{inside, union};
use super::{Catalogue, CatalogueError, entry};
use crate::desc::{FileDescription, FileRef, kind};
use crate::quarantine::Quarantine;
use crate::record::Body;
use crate::residence::Residence;
use crate::restore::PartRecord;
use crate::tier::CopyVerified;
use crate::withdrawn::SegmentWithdrawn;

fn refused(file: FileRef, why: &'static str) -> CatalogueError {
    CatalogueError::Withdrawn { file, why }
}

/// The files `b` describes, those a publish names as inputs and the segments its field `0x8001` names. A lost range or
/// an acknowledgement of findings may still name a withdrawn segment, so neither is here.
fn named(b: &Body) -> Vec<FileRef> {
    let refs = |v: &[FileDescription]| v.iter().map(FileDescription::file_ref).collect();
    match b {
        Body::Publish(p) => {
            let left_out = p.left_out.iter().map(|e| FileRef {
                kind: kind::LOG_SEGMENT,
                file_id: e.file_id,
            });
            p.published
                .iter()
                .chain(&p.retired)
                .map(FileDescription::file_ref)
                .chain(p.published.iter().flat_map(|d| d.inputs.iter().copied()))
                .chain(left_out)
                .collect()
        }
        Body::Sealed(s) => refs(s),
        Body::Acknowledgement(a) => a
            .restated
            .iter()
            .map(|r| r.description.file_ref())
            .collect(),
        Body::Other { .. } => {
            if let Some(Ok(c)) = CopyVerified::from_body(b) {
                vec![c.file.file_ref()]
            } else if let Some(Ok(q)) = Quarantine::from_body(b) {
                vec![q.file.file_ref()]
            } else if let Some(Ok(v)) = Residence::from_body(b) {
                refs(&v.segments)
            } else if let Some(Ok(p)) = PartRecord::from_body(b) {
                p.record
                    .files
                    .iter()
                    .map(|f| f.description.file_ref())
                    .collect()
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

impl Catalogue {
    /// Whether a record withdrew `f`.
    pub fn is_withdrawn(&self, f: FileRef) -> bool {
        self.files.get(&f).is_some_and(|e| e.withdrawn.is_some())
    }

    /// Whether recorded log-scoped losses, each record's own range and all taken as a union, hold every position of
    /// `d`'s range, one generation's. A record closed as restored in full under its identity holds nothing (Q-13093).
    /// [`super::Loss::log`] is no measure of it: it spans the gap between two records of one identity.
    pub fn losses_hold(&self, d: &FileDescription) -> bool {
        d.range.is_some_and(|(first, last)| {
            let open = self
                .losses
                .iter()
                .flat_map(|(id, l)| l.log_records_open(self.restored_under(*id)))
                .collect();
            first.0 == last.0 && inside(&union(open), first, last)
        })
    }

    /// The runs of `first..=last` that neither a recorded log-scoped loss, closed or not (Q-13093), nor a range of
    /// `more` holds; the whole of a range of two generations.
    pub(crate) fn not_recorded_lost(
        &self,
        first: RecordPosition,
        last: RecordPosition,
        more: &[LostRange],
    ) -> Vec<(RecordPosition, RecordPosition)> {
        if first.0 != last.0 {
            return vec![(first, last)];
        }
        let held = union(
            self.losses
                .values()
                .flat_map(super::Loss::log_records)
                .chain(more.iter().map(|l| (l.first, l.last)))
                .collect(),
        );
        if inside(&held, first, last) {
            return Vec::new();
        }
        let g = first.0;
        let mut out = Vec::new();
        let mut next = first;
        for (a, b) in held {
            if b < next || a > last {
                continue;
            }
            if a > next {
                out.push((next, (g, a.1 - 1)));
            }
            if b >= last {
                return out;
            }
            next = (g, b.1 + 1);
        }
        out.push((next, last));
        out
    }

    /// A withdrawn file ref stays taken: no fresh record lists the file, says more of it or counts it.
    pub(super) fn check_none_withdrawn(&self, b: &Body) -> Result<(), CatalogueError> {
        match named(b).into_iter().find(|f| self.is_withdrawn(*f)) {
            Some(f) => Err(refused(f, "a record naming a withdrawn segment")),
            None => Ok(()),
        }
    }

    /// A `trusted` record, carried by a rebuild or among a damaged image's valid ones, was checked when it was first
    /// written, and the records that show the rest may be lost (Q-13089).
    pub(super) fn check_withdrawn(
        &self,
        w: &SegmentWithdrawn,
        trusted: bool,
    ) -> Result<(), CatalogueError> {
        let f = w.file.file_ref();
        self.check_described(&w.file)?;
        if trusted || self.is_withdrawn(f) {
            return Ok(());
        }
        if !self.files.get(&f).is_some_and(|e| e.is_live()) {
            return Err(refused(f, "not a listed, live file"));
        }
        if self.released.contains_key(&f) {
            return Err(refused(f, "a released segment"));
        }
        // Q-13086: a retired compacted file still counts its inputs.
        if self
            .files
            .values()
            .any(|c| c.description.kind == kind::COMPACTED && c.description.inputs.contains(&f))
        {
            return Err(refused(f, "a segment a compacted file counts"));
        }
        if !self.losses_hold(&w.file) {
            return Err(refused(f, "positions no recorded loss holds"));
        }
        Ok(())
    }

    /// The finding is cleared, not seen: it stays for an operator to see. A repeat changes nothing.
    pub(super) fn apply_withdrawn(&mut self, epoch: u64, w: &SegmentWithdrawn) {
        let f = w.file.file_ref();
        if self.is_withdrawn(f) {
            return;
        }
        let t = self.placed_tier(f);
        self.files
            .entry(f)
            .or_insert_with(|| entry(&w.file, None, t))
            .withdrawn = Some(epoch);
        self.cleared.extend(w.finding);
        self.strip_withdrawn(f);
    }

    /// After a trusted record: the withdrawn files it names keep no copy, verified mark or open finding.
    pub(super) fn strip_named(&mut self, b: &Body) {
        self.strip_files(named(b));
    }

    /// [`Catalogue::strip_named`] over `files`.
    pub(super) fn strip_files(&mut self, files: Vec<FileRef>) {
        for f in files {
            if self.is_withdrawn(f) {
                self.strip_withdrawn(f);
            }
        }
    }

    fn strip_withdrawn(&mut self, f: FileRef) {
        if let Some(e) = self.files.get_mut(&f) {
            e.verified.clear();
            e.deep = None;
            e.deep_verified_at = None;
        }
        self.refresh_quarantined(f);
    }
}
