//! Invalid regions and interior gaps of segments against recorded losses (format.md A.4, A.9; Q-10931, Q-11533).

use std::collections::BTreeSet;

use kvik_files::bucket_loss::{held_elsewhere, lost_with};
use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileDescription, FileRef, kind};
use kvik_files::release::live_meeting;
use kvik_log::manifest::{LossCause, LostRange, RecordPosition};

use super::{BTreeMap, LogSegmentInfo, ResultKind, StoreSummary, VerifyRow};

/// What holds the positions of the listed segment `d` when they are safe without its bytes ([`held_elsewhere`]): the
/// live compacted files that meet it, or `None` for the files where recorded losses alone name every position.
pub(crate) fn holders(c: &Catalogue, d: &FileDescription) -> Option<Option<String>> {
    let f = d.file_ref();
    if d.kind != kind::LOG_SEGMENT || !held_elsewhere(c, f) {
        return None;
    }
    if lost_with(c, f, |_| false).is_empty() {
        return Some(None);
    }
    let files: Vec<String> = live_meeting(c, d.range?)
        .map(|e| &e.description)
        .filter(|h| h.kind == kind::COMPACTED)
        .map(|h| kvik_files::name::compacted(h.generation, h.file_id))
        .collect();
    Some(Some(files.join(", ")))
}

/// Why a listed segment whose bytes are not those listed is no loss of facts.
pub(crate) enum Held {
    /// It is released: nothing reads it, and what is left of it goes with the next release (A.12).
    Released,
    /// Recorded losses name every position of it.
    Lost,
    /// These live compacted files hold what no loss names.
    In(String),
}

/// How the facts of the sealed segment `seg` are [`Held`] where its bytes are no longer those the manifest lists.
pub(crate) fn damaged_but_held(summary: &StoreSummary, seg: &LogSegmentInfo) -> Option<Held> {
    let c = &summary.manifest.as_ref()?.catalogue;
    let f = FileRef {
        kind: kind::LOG_SEGMENT,
        file_id: seg.file_id,
    };
    let d = &c.file(f)?.description;
    let changed = seg.sealed && d.generation == seg.generation && seg.sha256? != d.hash;
    if !changed {
        return None;
    }
    if c.released().contains_key(&f) {
        return Some(Held::Released);
    }
    holders(c, d).map(|files| files.map_or(Held::Lost, Held::In))
}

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
        // The segment has failed already: it has no seal.
        if let Some((first, last)) = lost_end(seg, summary) {
            let g = seg.generation;
            let recorded = extents
                .iter()
                .any(|(from, to)| *from <= (g, first) && (g, last) <= *to);
            let by = if recorded {
                ", covered by recorded losses"
            } else {
                ""
            };
            row.add(&format!(
                "positions {first}-{last} of generation {g} are lost{by}"
            ));
        }
    }
}

/// The positions a sealed segment of a generation before a restore lost with its trailer: from its last batch to the
/// next segment, a recorded loss of a later file or the restored end, whichever is first (`spec.md` §3 Recovery rule
/// 2, Q-13337, Q-13628), less those compacted files hold.
pub(crate) fn lost_end(seg: &LogSegmentInfo, summary: &StoreSummary) -> Option<(u64, u64)> {
    let catalogue = &summary.manifest.as_ref()?.catalogue;
    let restore = catalogue.restores().last()?;
    let g = seg.generation;
    if !seg.sealed || seg.file_crc32c.is_some() || g >= restore.generation {
        return None;
    }
    let held = seg
        .last_sequence
        .unwrap_or(seg.base_sequence.saturating_sub(1));
    // A later segment that is missing, or whose header does not read, is bounded by its entry in the manifest.
    let listed = catalogue.files().filter_map(|e| {
        let d = &e.description;
        let (first, _) = d.range?;
        (d.kind == kind::LOG_SEGMENT).then_some((first, d.file_id))
    });
    let recorded = catalogue
        .losses()
        .filter_map(|l| l.log.as_ref())
        .map(|r| (r.first, r.file_id));
    let next = summary
        .log_segments
        .iter()
        .map(|s| ((s.generation, s.base_sequence), s.file_id))
        .chain(listed)
        .chain(recorded)
        .filter(|&(first, file_id)| first.0 == g && file_id > seg.file_id && first.1 > held)
        .map(|(first, _)| first.1 - 1);
    let last = next.chain(restored_end(summary, g)).min()?;
    let first = held
        .max(compacted_through(summary, g).unwrap_or(0))
        .checked_add(1)?;
    (first <= last).then_some((first, last))
}

/// States the positions each generation before a restore lost with its last segments, gone whole, on the row of its last
/// segment present, or the manifest's with none: up to the restored end or, with none known, a recorded loss of a later
/// file, less those compacted files hold (`spec.md` §3 Recovery rule 2, Q-13639). Nothing where a later segment is
/// present that cannot be read: its own row fails, and a reader may still read batches of it.
pub(crate) fn state_missing_ends(rows: &mut BTreeMap<String, VerifyRow>, summary: &StoreSummary) {
    let Some(catalogue) = summary.manifest.as_ref().map(|m| &m.catalogue) else {
        return;
    };
    let Some(restore) = catalogue.restores().last() else {
        return;
    };
    let ends = restore.set_aside();
    let recorded = |g: u32, file: u64| {
        let logs = catalogue.losses().filter_map(|l| l.log.as_ref());
        logs.filter(|r| r.first.0 == g && r.file_id > file)
            .map(|r| r.first.1.saturating_sub(1))
            .max()
    };
    let extents = merged_log_ranges(summary);
    let segments = || summary.log_segments.iter();
    let generations: BTreeSet<u32> = segments()
        .map(|s| s.generation)
        .chain(ends.ends().iter().map(|e| e.end.0))
        .filter(|&g| g < restore.generation)
        .collect();
    for g in generations {
        let last = segments()
            .filter(|s| s.generation == g)
            .max_by_key(|s| s.file_id);
        let file = last.map_or(0, |s| s.file_id);
        if summary
            .unread_segments
            .iter()
            .any(|&(of, id)| of == g && id > file)
        {
            continue;
        }
        let held = last.map_or(0, |s| {
            let read = s.last_sequence.unwrap_or(s.base_sequence.saturating_sub(1));
            // Its own lost end is stated already.
            lost_end(s, summary).map_or(read, |(_, to)| to)
        });
        let above = held.max(compacted_through(summary, g).unwrap_or(0));
        let Some(end) = restored_end(summary, g).or_else(|| recorded(g, file)) else {
            continue;
        };
        if end <= above {
            continue;
        }
        let row = last.map_or("MANIFEST", |s| s.path.as_str());
        let Some(row) = rows.get_mut(row) else {
            continue;
        };
        let parts = unrecorded(&extents, g, above, end);
        if parts.is_empty() {
            let first = above + 1;
            row.note(
                "A.4",
                format!(
                    "positions {first}-{end} of generation {g} are lost, covered by recorded losses"
                ),
            );
            continue;
        }
        let parts: Vec<_> = parts.iter().map(|(a, z)| format!("{a}-{z}")).collect();
        let detail = format!(
            "positions {} of generation {g} are lost: no segment holds them",
            parts.join(", ")
        );
        if row.result == ResultKind::Error {
            row.add(&detail);
        } else {
            row.fail(ResultKind::Error, "A.4", detail);
        }
    }
}

/// The parts of `above + 1..=end` of generation `g` that no range of `extents` covers.
fn unrecorded(
    extents: &[(RecordPosition, RecordPosition)],
    g: u32,
    mut above: u64,
    end: u64,
) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for (from, to) in extents.iter().filter(|(a, z)| a.0 <= g && g <= z.0) {
        let first = if from.0 < g { 0 } else { from.1 };
        let last = if to.0 > g { u64::MAX } else { to.1 };
        let before = first.saturating_sub(1).min(end);
        if before > above {
            out.push((above + 1, before));
        }
        above = above.max(last);
        if above >= end {
            return out;
        }
    }
    out.push((above + 1, end));
    out
}

/// The last position in force of `generation`, if a restore bounds it: what lies past it is set aside.
pub(crate) fn restored_end(summary: &StoreSummary, generation: u32) -> Option<u64> {
    let restore = summary.manifest.as_ref()?.catalogue.restores().last()?;
    restore.set_aside().through_of(generation)
}

/// C(g): the highest sequence of `generation` that compaction covers (format.md A.14 0x29); `u64::MAX` for all of it.
pub(crate) fn compacted_through(summary: &StoreSummary, generation: u32) -> Option<u64> {
    let released = summary.manifest.iter().flat_map(|m| {
        let c = &m.catalogue;
        c.released()
            .keys()
            .filter_map(|f| c.file(*f)?.description.range)
    });
    let compacted = summary.compacted.iter().map(|c| c.layout.range);
    highest(released.chain(compacted), generation)
}

fn highest(
    ranges: impl Iterator<Item = (RecordPosition, RecordPosition)>,
    generation: u32,
) -> Option<u64> {
    ranges
        .filter(|(first, last)| first.0 <= generation && generation <= last.0)
        // A run that goes on into a later generation holds the rest of this one: it takes the segments in log order.
        .map(|(_, last)| {
            if last.0 == generation {
                last.1
            } else {
                u64::MAX
            }
        })
        .max()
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

#[cfg(test)]
mod tests {
    use super::{highest, unrecorded};

    #[test]
    fn the_unrecorded_parts_of_a_range_are_those_between_the_recorded_ones() {
        let extents = [((0, 3), (0, 4)), ((0, 7), (0, 9)), ((1, 1), (1, 5))];
        assert_eq!(unrecorded(&extents, 0, 0, 12), [(1, 2), (5, 6), (10, 12)]);
        assert_eq!(unrecorded(&extents, 0, 3, 8), [(5, 6)]);
        assert_eq!(unrecorded(&extents, 0, 6, 9), []);
        assert_eq!(unrecorded(&extents, 1, 0, 6), [(6, 6)]);
        assert_eq!(unrecorded(&[((0, 7), (2, 3))], 1, 0, 6), []);
    }

    #[test]
    fn compacted_through_of_a_generation_ignores_compaction_of_other_generations() {
        let ranges = [((1, 31), (1, 40)), ((2, 1), (2, 90)), ((1, 1), (1, 30))];
        assert_eq!(highest(ranges.into_iter(), 1), Some(40));
        assert_eq!(highest(ranges.into_iter(), 0), None);
    }

    #[test]
    fn a_run_that_goes_on_into_a_later_generation_holds_the_rest_of_the_earlier_one() {
        let ranges = [((0, 6), (1, 5))];
        assert_eq!(highest(ranges.into_iter(), 0), Some(u64::MAX));
        assert_eq!(highest(ranges.into_iter(), 1), Some(5));
        assert_eq!(highest(ranges.into_iter(), 2), None);
    }
}
