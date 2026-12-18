//! Invalid regions and interior gaps of sealed segments against recorded losses (format.md A.4, A.9; Q-10931).

use std::collections::BTreeSet;

use kvik_log::manifest::RecordPosition;

use super::{BTreeMap, ResultKind, StoreSummary, VerifyRow};

/// Fails each sealed segment's region or gap that the recorded log-scoped losses do not cover, and notes the
/// covered ones.
pub(crate) fn resolve_loss_faults(rows: &mut BTreeMap<String, VerifyRow>, summary: &StoreSummary) {
    let extents = merged_log_ranges(summary);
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

/// The log-scoped parts of every recorded loss, merged where they touch or overlap within a generation (Q-11010).
pub(crate) fn merged_log_ranges(summary: &StoreSummary) -> Vec<(RecordPosition, RecordPosition)> {
    let mut ranges: Vec<_> = summary
        .manifest
        .as_ref()
        .map(|m| {
            m.catalogue
                .losses()
                .filter_map(|l| l.log.as_ref().map(|r| (r.first, r.last)))
                .collect()
        })
        .unwrap_or_default();
    ranges.sort();
    let mut merged: Vec<(RecordPosition, RecordPosition)> = Vec::new();
    for (first, last) in ranges {
        match merged.last_mut() {
            Some((_, to)) if to.0 == first.0 && first.1 <= to.1.saturating_add(1) => {
                *to = (*to).max(last);
            }
            _ => merged.push((first, last)),
        }
    }
    merged
}
