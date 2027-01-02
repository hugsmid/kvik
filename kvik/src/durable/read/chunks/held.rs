//! The view a reader keeps from cut to cut with the catalogue it is of. A new cut applies the records added since to
//! both and reads no other bytes of the manifest (Q-13480, Q-13481); where it cannot, it reads the manifest whole,
//! as [`Chunks::at_cut`] does.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use kvik_files::compaction::{Change, JudgedCatalogue, Judgement};
use kvik_files::desc::{FileRef, kind};
use kvik_files::image::read_tail;
use kvik_files::record::{Body, Record};
use kvik_log::fs::{FileIdentity, Fs, FsFile};
use kvik_log::reader::ManifestWitness;

use super::back_of;
use super::{Chunks, ChunksError, Unreadable, live_file, open_manifest, withheld_of};
use crate::durable::manifest::segment_findings;

/// See the module documentation.
#[derive(Debug)]
pub(crate) struct HeldChunks {
    /// The catalogue of all the records the view's witness covers; `None` where the view is not to be extended.
    judged: Option<JudgedCatalogue>,
    /// Whether the view passes over a live compacted file for want of a layout or range (Q-7440): a later C(g) may
    /// make it unreadable.
    passes_over: bool,
    view: Arc<Chunks>,
}

impl HeldChunks {
    /// `view`, given again at the same cut and never extended.
    pub(crate) fn of_view(view: Arc<Chunks>) -> Self {
        HeldChunks {
            judged: None,
            passes_over: false,
            view,
        }
    }

    /// What [`Chunks::at_cut`] gives, from what is `held` as far as that goes, and kept in `held`; an error leaves
    /// nothing held.
    pub(crate) fn cut(
        held: &mut Option<HeldChunks>,
        fs: &dyn Fs,
        dir: &Path,
        store_id: &[u8; 16],
        epoch: u64,
        witness: &ManifestWitness,
    ) -> Result<Arc<Chunks>, ChunksError> {
        let old = held.take();
        let now = match old {
            Some(h) if h.view.epoch() == epoch && h.view.witness() == Some(witness) => h,
            // One open for both ways, so that they judge the same file.
            old => match open_manifest(fs, dir, witness)? {
                None => Self::of_view(Arc::new(Chunks::origin(epoch).under(witness))),
                Some((f, id)) => match old.and_then(|h| h.extended(&*f, id, epoch, witness)) {
                    Some(h) => h,
                    None => Self::read(&*f, id, store_id, epoch, witness)?,
                },
            },
        };
        Ok(held.insert(now).view.clone())
    }

    fn read(
        f: &dyn FsFile,
        identity: Option<FileIdentity>,
        store_id: &[u8; 16],
        epoch: u64,
        witness: &ManifestWitness,
    ) -> Result<Self, ChunksError> {
        let Some(c) = Chunks::catalogue_at(f, identity, store_id, epoch, witness)? else {
            let origin = Chunks::origin(epoch).under(witness);
            return Ok(Self::of_view(Arc::new(origin)));
        };
        let mut h = Self::of(JudgedCatalogue::new(c), epoch, witness)
            .map_err(|_| ChunksError::Unreadable)?;
        if epoch < witness.epoch {
            h.judged = None;
        }
        Ok(h)
    }

    fn of(
        judged: JudgedCatalogue,
        epoch: u64,
        witness: &ManifestWitness,
    ) -> Result<Self, Unreadable> {
        let c = judged.catalogue();
        let through = holds(&judged).then(|| judged.compacted_through());
        let passes_over = through.is_some()
            && c.live().any(|e| {
                let f = e.description.file_ref();
                f.kind == kind::COMPACTED
                    && (e.description.range.is_none() || c.layout(f).is_none())
            });
        let view = Chunks::of_judged(c, epoch, through)?.under(witness);
        Ok(HeldChunks {
            judged: Some(judged),
            passes_over,
            view: Arc::new(view),
        })
    }

    /// The same at a later cut; `None` where the manifest is to be read whole.
    fn extended(
        self,
        f: &dyn FsFile,
        identity: Option<FileIdentity>,
        epoch: u64,
        witness: &ManifestWitness,
    ) -> Option<Self> {
        let mut judged = self.judged?;
        if epoch < witness.epoch {
            return None;
        }
        let before = self.view.witness()?;
        let bytes = witness.added_since(before, f, identity).ok()??;
        let records = read_tail(&bytes, before.epoch).ok()??;
        let held = holds(&judged);
        let changes = judged.apply_all(&records).ok()?;
        // A file recorded lost leaves the view without a change the rule reads, and an acknowledgement that clears its
        // finding can bring it back (Q-13684).
        let lost = records
            .iter()
            .any(|r| matches!(r.body, Body::LostRange(_) | Body::Acknowledgement(_)));
        if let Some(changes) = changes.filter(|_| held && !lost && !self.passes_over) {
            let mut view = Arc::unwrap_or_clone(self.view);
            if apply(&mut view, &judged, &changes, &records) {
                view.epoch = epoch;
                view.findings = segment_findings(judged.catalogue()).into();
                return Some(HeldChunks {
                    judged: Some(judged),
                    passes_over: false,
                    view: Arc::new(view.under(witness)),
                });
            }
        }
        Self::of(judged, epoch, witness).ok()
    }
}

fn holds(j: &JudgedCatalogue) -> bool {
    matches!(j.verdict(), Judgement::Holds)
}

/// Applies to `view` what `records` changed under a rule that held throughout, none of them a loss; `false` where a
/// live file has no layout or range, so that the whole catalogue decides (Q-7440).
fn apply(
    view: &mut Chunks,
    judged: &JudgedCatalogue,
    changes: &[Change],
    records: &[Record],
) -> bool {
    let c = judged.catalogue();
    let mut touched: BTreeSet<FileRef> = BTreeSet::new();
    for change in changes {
        let Change::StillHolds {
            covered,
            entered,
            retired,
        } = change
        else {
            continue;
        };
        for f in covered {
            if let Some(e) = c.file(*f) {
                view.below.insert(f.file_id, e.description.generation);
            }
        }
        let files = entered.iter().chain(retired);
        touched.extend(files.filter(|f| f.kind == kind::COMPACTED));
    }
    let mut withheld = records
        .iter()
        .any(|r| matches!(&r.body, Body::Publish(p) if !p.left_out.is_empty()));
    if !touched.is_empty() {
        view.back = back_of(c);
        let lost: BTreeSet<FileRef> = c.lost_files().map(|l| l.file).collect();
        for f in touched {
            // A loss recorded before its file was listed takes the file's range from here on.
            let gone = lost.contains(&f);
            withheld |= gone;
            let live = c.file(f).filter(|e| e.is_live() && !gone);
            let Some(e) = live else {
                view.files.remove(f.file_id);
                continue;
            };
            let Some(file) = live_file(c, e) else {
                return false;
            };
            view.files.insert(file);
        }
    }
    if withheld {
        view.withheld = withheld_of(c);
    }
    view.through = judged.compacted_through();
    true
}

#[cfg(test)]
mod tests;
