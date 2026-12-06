//! Quarantine and repair of damaged compacted files (chunk track design 7.1 C4c2; `spec.md` §8 Corrupt block).

use std::collections::BTreeSet;

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileRef, kind};
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};

use super::super::super::loss::Latch;
use super::super::super::manifest::StoreManifest;
use super::Compactor;

impl Compactor {
    /// Makes the damage marks durable both ways: a live file the latch marks and no quarantine record names gets
    /// one (each record is one corruption, so a mark the manifest gave back writes none), and a live file a record
    /// names is marked for this run.
    pub(super) fn quarantine(&self, m: &mut StoreManifest) {
        let marked = damaged(&self.latch);
        let todo: Vec<Quarantine> = {
            let c = m.appender().catalogue();
            for (f, epoch) in c.quarantined() {
                if let Some(e) = c.file(*f).filter(|e| e.is_live())
                    && !marked.contains(f)
                {
                    self.latch.mark_damaged(
                        (e.description.generation, f.file_id),
                        format!("quarantined by manifest record {epoch}"),
                    );
                }
            }
            marked
                .iter()
                .filter(|f| !c.quarantined().contains_key(f))
                .filter_map(|f| c.file(*f).filter(|e| e.is_live()))
                .map(|e| Quarantine {
                    file: e.description.clone(),
                    reason: Reason::DamagedOnHot,
                    copy_tried: CopyTried::None,
                })
                .collect()
        };
        for q in todo {
            if m.append(q.to_body(), self.clock.wall()).is_err() {
                return;
            }
        }
    }
}

/// The compacted files the latch marks damaged.
pub(super) fn damaged(latch: &Latch) -> BTreeSet<FileRef> {
    latch
        .damaged()
        .into_iter()
        .map(|((_, file_id), _)| FileRef {
            kind: kind::COMPACTED,
            file_id,
        })
        .collect()
}

/// The files a retirement takes as damaged: marked in this run or named by a quarantine record.
pub(super) fn damaged_or_quarantined(latch: &Latch, c: &Catalogue) -> BTreeSet<FileRef> {
    let mut d = damaged(latch);
    d.extend(c.quarantined().keys().copied());
    d
}
