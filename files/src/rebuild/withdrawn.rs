//! Outputs over a withdrawn segment, in a rebuild (`format.md` A.14 `0x2B`).

use std::collections::{BTreeMap, BTreeSet};

use super::LocalFile;
use crate::catalogue::Catalogue;
use crate::desc::FileRef;

/// The outputs of every run that names a withdrawn segment, or an output of such a run, as an input.
pub(super) fn outputs_over(
    old: &Catalogue,
    runs: &[Vec<FileRef>],
    local: &BTreeMap<FileRef, &LocalFile>,
) -> BTreeSet<FileRef> {
    let mut out: BTreeSet<FileRef> = BTreeSet::new();
    loop {
        let before = out.len();
        for run in runs {
            let over = run
                .iter()
                .flat_map(|r| &local[r].description.inputs)
                .any(|i| old.is_withdrawn(*i) || out.contains(i));
            if over {
                out.extend(run);
            }
        }
        if out.len() == before {
            return out;
        }
    }
}
