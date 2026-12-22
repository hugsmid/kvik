//! Invalid regions and interior gaps of segments against recorded losses (format.md A.4, A.9; Q-10931, Q-11533).

use std::collections::BTreeSet;

use kvik_log::manifest::{LossCause, LostRange, RecordPosition};

use super::{BTreeMap, LogSegmentInfo, ResultKind, StoreSummary, VerifyRow};

/// Fails each segment's region or gap that the recorded log-scoped losses do not cover, and notes the covered
/// ones; an open segment's are covered only below the mark, and so is its torn tail (Q-11533).
pub(crate) fn resolve_loss_faults(rows: &mut BTreeMap<String, VerifyRow>, summary: &StoreSummary) {
    let extents = merged_log_ranges(summary);
    let mark = summary
        .mark
        .as_ref()
        .map(|m| (m.generation, m.last_sequence));
    for seg in &summary.log_segments {
        let Some(row) = rows.get_mut(&seg.path) else {
            continue;
        };
        let mut covered = BTreeSet::new();
        let mut ahead_taken = false;
        for fault in &seg.loss_faults {
            let by = fault.positions.and_then(|(first, last)| {
                let (first, last) = ((seg.generation, first), (seg.generation, last));
                let durable = seg.sealed || mark.is_some_and(|m| last <= m);
                extents
                    .iter()
                    .find(|(from, to)| durable && *from <= first && last <= *to)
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
        if let Some(start) = seg.torn_start {
            match torn_tail_covered(seg, summary, &extents) {
                Some(p) => {
                    covered.insert(p);
                }
                None => row.fail(
                    ResultKind::Warning,
                    "A.4",
                    format!("open segment has uncommitted or torn tail at offset {start}"),
                ),
            }
        }
        if !covered.is_empty() {
            let ranges: Vec<_> = covered.iter().map(|(f, l)| format!("{f}-{l}")).collect();
            let which = if seg.sealed { "sealed" } else { "open" };
            row.note(
                "A.4",
                format!(
                    "{} lost range(s) inside the {which} segment covered by recorded losses: {}",
                    covered.len(),
                    ranges.join(", ")
                ),
            );
        }
    }
}

/// The positions of an open segment's torn tail when it lies below the mark in that segment and recorded
/// log-scoped losses cover them: a loss of the last batch before the mark (Q-11533, format.md A.10).
pub(crate) fn torn_tail_covered(
    seg: &LogSegmentInfo,
    summary: &StoreSummary,
    extents: &[(RecordPosition, RecordPosition)],
) -> Option<(u64, u64)> {
    let mark = summary.mark.as_ref()?;
    let start = seg.torn_start?;
    if seg.sealed
        || (mark.generation, mark.file_id) != (seg.generation, seg.file_id)
        || start >= mark.offset
    {
        return None;
    }
    let first = match seg.last_sequence {
        Some(l) => l.checked_add(1)?,
        None => seg.base_sequence,
    };
    let (from, to) = (
        (seg.generation, first),
        (seg.generation, mark.last_sequence),
    );
    (first <= mark.last_sequence && extents.iter().any(|(a, b)| *a <= from && to <= *b))
        .then_some((first, mark.last_sequence))
}

/// The log-scoped parts of every recorded loss, merged where they touch or overlap within a generation (Q-11010).
pub(crate) fn merged_log_ranges(summary: &StoreSummary) -> Vec<(RecordPosition, RecordPosition)> {
    merged_where(summary, |_| true)
}

/// As [`merged_log_ranges`], of the losses of cause 3 alone: a file on no local disk that the bucket lost too, so a
/// segment they cover whole is rightly gone (`docs/spec.md` §8 Self-repair, Q-13548).
pub(crate) fn merged_bucket_losses(
    summary: &StoreSummary,
) -> Vec<(RecordPosition, RecordPosition)> {
    merged_where(summary, |l| l.cause == LossCause::LostInBucket)
}

fn merged_where(
    summary: &StoreSummary,
    of: impl Fn(&LostRange) -> bool,
) -> Vec<(RecordPosition, RecordPosition)> {
    let mut ranges: Vec<_> = summary
        .manifest
        .as_ref()
        .map(|m| {
            m.catalogue
                .losses()
                .filter_map(|l| l.log.as_ref().filter(|r| of(r)))
                .map(|r| (r.first, r.last))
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
