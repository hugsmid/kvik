//! Invalid regions and interior gaps of sealed segments against recorded losses (format.md A.4, A.9; Q-10931).

use std::collections::BTreeSet;

use super::{BTreeMap, ResultKind, StoreSummary, VerifyRow};

/// Fails each sealed segment's region or gap that no one recorded loss covers, and notes the covered ones.
pub(crate) fn resolve_loss_faults(rows: &mut BTreeMap<String, VerifyRow>, summary: &StoreSummary) {
    let extents: Vec<_> = summary
        .manifest
        .as_ref()
        .map(|m| m.catalogue.losses().map(|l| l.extent()).collect())
        .unwrap_or_default();
    for seg in &summary.log_segments {
        let Some(row) = rows.get_mut(&seg.path) else {
            continue;
        };
        let mut covered = BTreeSet::new();
        let mut ahead_taken = false;
        for fault in &seg.loss_faults {
            let by = fault.positions.and_then(|(first, last)| {
                let (first, last) = ((seg.generation, first), (seg.generation, last));
                extents
                    .iter()
                    .find(|(from, to)| *from <= first && last <= *to)
                    .map(|_| (first.1, last.1))
            });
            match by {
                Some(p) => {
                    covered.insert(p);
                }
                None if fault.ahead && !ahead_taken => {
                    row.fail_ahead(fault.clause, fault.detail.clone());
                    ahead_taken = true;
                }
                None => row.fail(ResultKind::Error, fault.clause, fault.detail.clone()),
            }
        }
        if !covered.is_empty() {
            let ranges: Vec<_> = covered.iter().map(|(f, l)| format!("{f}-{l}")).collect();
            row.note(
                "A.4",
                format!(
                    "{} lost range(s) inside the sealed segment covered by recorded losses: {}",
                    covered.len(),
                    ranges.join(", ")
                ),
            );
        }
    }
}
