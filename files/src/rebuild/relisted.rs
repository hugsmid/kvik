//! A lost listing of a file once recorded lost, restated from its loss's closing record (Q-12876).

use crate::catalogue::Catalogue;
use crate::desc::FileDescription;
use crate::record::OUTCOME_RESTORED;

/// The files no valid record lists again though a closing record of outcome 1 over their loss says one did: it is
/// written after the listing. One merged since is left out, as its output holds its positions.
pub(super) fn unstated(old: &Catalogue) -> Vec<FileDescription> {
    let mut out: Vec<FileDescription> = old
        .lost_files()
        .filter(|f| {
            old.closings().any(|(_, c)| {
                c.outcome == OUTCOME_RESTORED
                    && !old.closing_void(c)
                    && c.epoch > f.latest_epoch
                    && c.first <= f.record.first
                    && f.record.last <= c.last
            })
        })
        .filter_map(|f| old.file(f.file))
        .map(|e| e.description.clone())
        .filter(|d| {
            let f = d.file_ref();
            !old.files().any(|e| e.description.inputs.contains(&f))
        })
        .collect();
    out.sort_by_key(FileDescription::file_ref);
    out
}
