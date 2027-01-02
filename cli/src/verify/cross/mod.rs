//! Cross-file consistency checks for `kvik verify` (skipped by `--quick`).

use std::collections::{BTreeMap, BTreeSet};

use kvik_chunk::file::{Class as ChunkClass, Layout};
use kvik_files::catalogue::Tier;
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind as manifest_kind};
use kvik_files::layout::CompactedLayout;
use kvik_log::entries::Entry;
use kvik_log::writer::Position;

mod derived;

use derived::{check_chunk_indexes, check_derived, check_label_parts, check_tree_roots};

use super::checks::{Held, damaged_but_held};
use super::{CompactedInfo, LogSegmentInfo, ResultKind, StoreSummary, VerifyRow};

/// Adds to a failed row that live compacted `files` hold what no loss names, and what ends the failure (Q-13548).
fn held_by(row: &mut VerifyRow, files: &str) {
    row.add(&format!(
        "every fact of it that no recorded loss names is held elsewhere, in live compacted files: {files}; a sound copy of the \
         segment put back in its place repairs it"
    ));
}

const WRONG_HASH: &str = "SHA-256 disagrees with MANIFEST 0x22 record";

/// Judges each listed segment whose bytes are not those listed but that is released or whose positions are all held
/// elsewhere: a note where it is released or recorded losses name them all, else an error. Before the checks across
/// files, whose findings on the row stand: a gap before a segment is not in its listed range.
fn judge_held_segments(rows: &mut BTreeMap<String, VerifyRow>, summary: &StoreSummary) {
    for seg in &summary.log_segments {
        if let Some(held) = damaged_but_held(summary, seg)
            && let Some(row) = rows.get_mut(&seg.path)
        {
            match held {
                Held::In(files) => {
                    row.fail(ResultKind::Error, "A.14", WRONG_HASH);
                    held_by(row, &files);
                }
                Held::Lost => {
                    row.excuse("A.14", WRONG_HASH, "its positions are all recorded as lost");
                }
                Held::Released => row.excuse(
                    "A.14",
                    WRONG_HASH,
                    "the segment is released, and nothing reads it",
                ),
            }
        }
    }
}

/// Runs all cross-file consistency checks and updates rows in place.
pub(crate) fn verify(rows: &mut BTreeMap<String, VerifyRow>, summary: &StoreSummary) {
    judge_held_segments(rows, summary);
    check_log_continuity(rows, summary);
    check_mark_consistency(rows, summary);
    check_manifest_consistency(rows, summary);
    check_cursors(rows, summary);
    check_registries(rows, summary);
    check_derived(rows, summary);
    check_chunk_indexes(rows, summary);
    check_tree_roots(rows, summary);
    check_label_parts(rows, summary);
}

fn check_log_continuity(rows: &mut BTreeMap<String, VerifyRow>, summary: &StoreSummary) {
    let mut segs: Vec<&LogSegmentInfo> = summary.log_segments.iter().collect();
    segs.sort_by_key(|s| (s.generation, s.file_id));

    let merged = super::checks::merged_log_ranges(summary);

    let lost_ends: Vec<_> = summary
        .log_segments
        .iter()
        .filter_map(|s| super::checks::lost_end(s, summary).map(|r| (s.generation, r)))
        .collect();

    let is_gap_explained = |generation: u32, after_inclusive: u64, next_first: u64| -> bool {
        if after_inclusive >= next_first {
            return false;
        }
        // What lies past the restored end is set aside, whatever became of it (`docs/spec.md` §8 Restore step 1).
        let restored_end = super::checks::restored_end(summary, generation);
        if restored_end.is_some_and(|end| after_inclusive > end) {
            return true;
        }
        let gap_first = (generation, after_inclusive);
        let gap_last = (generation, next_first - 1);
        // Log-scoped parts only, merged (A.14; Q-11011, Q-11030).
        let loss_covers = merged
            .iter()
            .any(|(from, to)| *from <= gap_first && gap_last <= *to);
        if loss_covers {
            return true;
        }
        // format.md A.14 0x29: a position at or below C(g) is never a log gap, whatever
        // became of its segment.
        let compacted = super::checks::compacted_through(summary, generation);
        if compacted.is_some_and(|c| gap_last.1 <= c) {
            return true;
        }
        // Stated on the row of the segment damaged to its end (Q-13337).
        let unheld = compacted.map_or(after_inclusive, |c| {
            after_inclusive.max(c.saturating_add(1))
        });
        if lost_ends.iter().any(|&(g, (from, to))| {
            g == generation && from <= unheld && (next_first - 1 <= to || restored_end == Some(to))
        }) {
            return true;
        }
        summary.log_segments.iter().any(|s| {
            s.generation == generation
                && s.recovery_afters.iter().any(|(rec_seq, rec_after)| {
                    rec_after.checked_add(1) == Some(after_inclusive) && *rec_seq == next_first
                })
        })
    };

    let mut by_gen: BTreeMap<u32, Vec<&LogSegmentInfo>> = BTreeMap::new();
    for s in segs {
        by_gen.entry(s.generation).or_default().push(s);
    }

    for (generation, list) in by_gen {
        let mut expected_next: Option<u64> = None;
        for s in list {
            let (Some(first), Some(last)) = (s.first_sequence, s.last_sequence) else {
                continue;
            };
            if let Some(exp) = expected_next
                && first != exp
                && !is_gap_explained(generation, exp, first)
                && let Some(row) = rows.get_mut(&s.path)
            {
                row.fail(
                    ResultKind::Error,
                    "A.4",
                    format!(
                        "unexplained inter-segment sequence gap: starts at {first}, expected {exp}"
                    ),
                );
            }
            expected_next = last.checked_add(1);
        }
    }
}

fn check_mark_consistency(rows: &mut BTreeMap<String, VerifyRow>, summary: &StoreSummary) {
    let Some(mark) = &summary.mark else {
        return;
    };

    if let Some(seg) = summary
        .log_segments
        .iter()
        .find(|s| s.generation == mark.generation && s.file_id == mark.file_id)
    {
        // Q-11533: a recorded loss of the last batch leaves the mark past the last kept commit, inside the torn tail.
        let lost_tail = super::checks::torn_tail_covered(
            seg,
            summary,
            &super::checks::merged_log_ranges(summary),
        )
        .is_some();
        if !lost_tail
            && seg.torn_start.is_some_and(|start| start < mark.offset)
            && let Some(row) = rows.get_mut(&seg.path)
        {
            if let Some((clause, detail)) = &seg.torn_diagnosis {
                row.fail(ResultKind::Error, *clause, detail.clone());
            } else {
                row.fail(
                    ResultKind::Error,
                    "A.4",
                    format!(
                        "open segment has torn region before durable mark offset {}",
                        mark.offset
                    ),
                );
            }
        }
        if mark.offset > seg.byte_len {
            if let Some(row) = rows.get_mut("log/MARK") {
                row.fail(
                    ResultKind::Error,
                    "A.10",
                    format!(
                        "mark offset ({}) exceeds segment {} length ({})",
                        mark.offset, seg.path, seg.byte_len
                    ),
                );
            }
        } else if mark.last_sequence > 0
            && !lost_tail
            && !seg.batch_ends.contains(&(mark.last_sequence, mark.offset))
            && let Some(row) = rows.get_mut("log/MARK")
        {
            row.fail(
                ResultKind::Error,
                "A.10",
                format!(
                    "mark (last_sequence {}, offset {}) does not land on a commit boundary in {}",
                    mark.last_sequence, mark.offset, seg.path
                ),
            );
        }
    } else if mark.last_sequence > 0 {
        let max_local = summary
            .log_segments
            .iter()
            .filter(|s| s.generation == mark.generation)
            .filter_map(|s| s.last_sequence)
            .max()
            .unwrap_or(0);
        let max_compacted = summary
            .compacted
            .iter()
            .filter(|c| c.layout.range.1.0 == mark.generation)
            .map(|c| c.layout.range.1.1)
            .max()
            .unwrap_or(0);
        let max_manifest = summary
            .manifest
            .as_ref()
            .map(|m| {
                m.catalogue
                    .files()
                    .filter(|e| e.is_live() && e.description.generation == mark.generation)
                    .filter_map(|e| e.description.range.map(|(_, l)| l.1))
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        if mark.last_sequence > max_local.max(max_compacted).max(max_manifest)
            && let Some(row) = rows.get_mut("log/MARK")
        {
            row.fail(
                ResultKind::Error,
                "A.10",
                format!(
                    "mark last_sequence ({}) points past highest known sequence",
                    mark.last_sequence
                ),
            );
        }
    }
}

fn check_manifest_consistency(rows: &mut BTreeMap<String, VerifyRow>, summary: &StoreSummary) {
    let Some(man) = &summary.manifest else {
        return;
    };

    let mut local_kvl: BTreeMap<(u32, u64), &LogSegmentInfo> = BTreeMap::new();
    for s in &summary.log_segments {
        if s.sealed {
            local_kvl.insert((s.generation, s.file_id), s);
        }
    }
    let mut local_kvc: BTreeMap<(u32, u64), &CompactedInfo> = BTreeMap::new();
    for c in &summary.compacted {
        local_kvc.insert((c.generation, c.file_id), c);
    }

    let lost_in_bucket = super::checks::merged_bucket_losses(summary);
    let mut manifest_kvl: BTreeSet<(u32, u64)> = BTreeSet::new();
    let mut manifest_kvc: BTreeSet<(u32, u64)> = BTreeSet::new();

    for entry in man.catalogue.files() {
        let desc = &entry.description;
        let on_hot = entry.tier == Tier::Hot && entry.is_live();
        match desc.kind {
            manifest_kind::LOG_SEGMENT => {
                manifest_kvl.insert((desc.generation, desc.file_id));
                let rel = format!("log/{:08x}-{:016x}.kvl", desc.generation, desc.file_id);
                let holders = || super::checks::holders(&man.catalogue, desc);
                let released = man.catalogue.released().contains_key(&desc.file_ref());
                if let Some(seg) = local_kvl.get(&(desc.generation, desc.file_id)) {
                    if let Some(h) = seg.sha256
                        && h != desc.hash
                        && let Some(row) = rows.get_mut(&seg.path)
                    {
                        if !released && holders().is_none() {
                            row.fail(ResultKind::Error, "A.14", WRONG_HASH);
                        }
                    } else if let (Some(first), Some(last)) =
                        (seg.first_sequence, seg.last_sequence)
                        && desc.range != Some(((seg.generation, first), (seg.generation, last)))
                        && let Some(row) = rows.get_mut(&seg.path)
                    {
                        row.fail(
                            ResultKind::Error,
                            "A.14",
                            "segment sequence range disagrees with MANIFEST record",
                        );
                    }
                } else if on_hot && !released {
                    let mut r = VerifyRow::ok(rel.clone(), "log-segment");
                    let lost = desc.range.filter(|(first, last)| {
                        let mut of = lost_in_bucket.iter();
                        of.any(|(from, to)| from <= first && last <= to)
                    });
                    match lost {
                        Some((first, last)) => r.note(
                            "A.14",
                            format!(
                                "missing on disk and recorded as lost in the bucket: {}-{}",
                                first.1, last.1
                            ),
                        ),
                        // Losses alone do not say why the file is gone (Q-13548).
                        None => {
                            r.fail(
                                ResultKind::Error,
                                "A.14",
                                "listed as live on hot tier in MANIFEST but missing on disk",
                            );
                            if let Some(files) = holders().flatten() {
                                held_by(&mut r, &files);
                            }
                        }
                    }
                    rows.entry(rel).or_insert(r);
                }
            }
            manifest_kind::COMPACTED => {
                manifest_kvc.insert((desc.generation, desc.file_id));
                let rel = format!(
                    "{}/{}",
                    kvik_files::name::DATA_DIR,
                    kvik_files::name::compacted(desc.generation, desc.file_id)
                );
                if let Some(comp) = local_kvc.get(&(desc.generation, desc.file_id)) {
                    if let Some(h) = comp.sha256
                        && h != desc.hash
                        && let Some(row) = rows.get_mut(&comp.path)
                    {
                        row.fail(
                            ResultKind::Error,
                            "A.14",
                            "SHA-256 disagrees with MANIFEST FileDescription",
                        );
                    } else if !comp.per_file_error
                        && !description_matches_layout(desc, &comp.layout)
                        && let Some(row) = rows.get_mut(&comp.path)
                    {
                        row.fail(
                            ResultKind::Error,
                            "A.14",
                            "compacted description disagrees with MANIFEST FileDescription",
                        );
                    } else if !comp.per_file_error
                        && let Some(expected_layout) = man.catalogue.layout(desc.file_ref())
                        && to_compacted_layout(&comp.layout) != *expected_layout
                        && let Some(row) = rows.get_mut(&comp.path)
                    {
                        row.fail(
                            ResultKind::Error,
                            "A.14",
                            "compacted layout disagrees with MANIFEST publish record (0x21)",
                        );
                    }
                } else if on_hot {
                    let mut r = VerifyRow::ok(rel.clone(), "compacted");
                    r.fail(
                        ResultKind::Error,
                        "A.14",
                        "listed as live on hot tier in MANIFEST but missing on disk",
                    );
                    rows.entry(rel).or_insert(r);
                }
            }
            _ => {}
        }
    }

    // Any local sealed `.kvl` or `.kvc` not listed as live by MANIFEST is a warning (not error), except a clean
    // segment above every listed one of its generation: sealed but not yet recorded is a normal state (Q-7660).
    for (key, seg) in local_kvl {
        if !manifest_kvl.contains(&key)
            && let Some(row) = rows.get_mut(&seg.path)
            && !(row.result == ResultKind::Ok && is_above_every_listed(key, &manifest_kvl))
        {
            row.fail(
                ResultKind::Warning,
                "A.14",
                "sealed log segment is not listed in MANIFEST",
            );
        }
    }
    for (key, comp) in local_kvc {
        if !manifest_kvc.contains(&key)
            && let Some(row) = rows.get_mut(&comp.path)
        {
            row.fail(
                ResultKind::Warning,
                "A.14",
                "compacted segment is not listed in MANIFEST",
            );
        }
    }
}

fn is_above_every_listed(key: (u32, u64), listed: &BTreeSet<(u32, u64)>) -> bool {
    listed
        .range((key.0, 0)..=(key.0, u64::MAX))
        .next_back()
        .is_none_or(|&(_, id)| key.1 > id)
}

fn description_matches_layout(desc: &FileDescription, layout: &Layout) -> bool {
    let expected_class = match layout.class {
        ChunkClass::Current => FileClass::Current,
        ChunkClass::Revision => FileClass::Revision,
    };
    let expected_inputs: Vec<FileRef> = layout
        .inputs
        .iter()
        .map(|i| FileRef {
            kind: i.kind,
            file_id: i.file_id,
        })
        .collect();
    desc.class == expected_class
        && desc.generation == layout.generation
        && desc.file_id == layout.file_id
        && desc.range == Some(layout.range)
        && desc.inputs == expected_inputs
}

fn to_compacted_layout(l: &Layout) -> CompactedLayout {
    CompactedLayout {
        file_id: l.file_id,
        level: l.level as u8,
        period_start: l.period_start,
        period_len: l.period_len,
        run_id: l.run_id,
        run_count: l.run_count,
        min_t: l.min_t,
        max_reach: l.max_reach,
        first_commit_time: l.first_commit_time,
        last_commit_time: l.last_commit_time,
        fact_count: l.fact_count,
        positions: l.positions.clone(),
        has_entries: l.has_entries,
        has_set_aside: l.has_set_aside,
        complete: l.complete,
        name_range: l.name_range.clone(),
    }
}

fn mark_position(summary: &StoreSummary) -> Option<Position> {
    summary.mark.as_ref().map(|m| Position {
        generation: m.generation,
        sequence: m.last_sequence,
    })
}

fn check_cursors(rows: &mut BTreeMap<String, VerifyRow>, summary: &StoreSummary) {
    let Some(mark_pos) = mark_position(summary) else {
        return;
    };
    for c in &summary.cursors {
        let hi = c.file.highest();
        if hi > mark_pos
            && let Some(row) = rows.get_mut(&c.path)
        {
            row.fail(
                ResultKind::Error,
                "A.15",
                format!(
                    "cursor position ({}, {}) exceeds durable mark ({}, {})",
                    hi.generation, hi.sequence, mark_pos.generation, mark_pos.sequence
                ),
            );
        }
    }
}

fn check_registries(rows: &mut BTreeMap<String, VerifyRow>, summary: &StoreSummary) {
    let mark_pos = mark_position(summary);
    let mut local_entries_by_gen: BTreeMap<u32, BTreeMap<u64, Entry>> = BTreeMap::new();
    for seg in &summary.log_segments {
        for b in &seg.batches {
            for (seq, ent) in &b.entries {
                local_entries_by_gen
                    .entry(seg.generation)
                    .or_default()
                    .insert(*seq, ent.clone());
            }
        }
    }

    for r in &summary.registries {
        if let Some(mp) = mark_pos
            && (Position {
                generation: r.generation,
                sequence: r.file.through,
            }) > mp
            && let Some(row) = rows.get_mut(&r.path)
        {
            row.fail(
                ResultKind::Error,
                "A.16",
                format!(
                    "registry through ({}, {}) exceeds durable mark ({}, {})",
                    r.generation, r.file.through, mp.generation, mp.sequence
                ),
            );
            continue;
        }
        if r.file.floor() < r.file.max_series_id
            && let Some(row) = rows.get_mut(&r.path)
        {
            row.fail(
                ResultKind::Error,
                "A.16",
                format!(
                    "registry floor {} is below max_series_id {}",
                    r.file.floor(),
                    r.file.max_series_id
                ),
            );
            continue;
        }
        // When uncompacted logs with no losses cover `[1..=through]` in this generation, verify entries match.
        let has_compacted = summary
            .compacted
            .iter()
            .any(|c| c.generation == r.generation);
        let has_losses = summary
            .manifest
            .as_ref()
            .is_some_and(|m| m.catalogue.losses().any(|l| l.extent().0.0 == r.generation));
        if !has_compacted && !has_losses {
            let expected: Vec<(u64, &Entry)> = local_entries_by_gen
                .get(&r.generation)
                .map(|m| {
                    m.iter()
                        .filter(|&(&s, e)| {
                            s <= r.file.through && !matches!(e, Entry::Recovery(_)) && !e.is_label()
                        })
                        .map(|(&s, e)| (s, e))
                        .collect()
                })
                .unwrap_or_default();
            let actual: Vec<(u64, &Entry)> = r
                .file
                .entries
                .iter()
                .filter(|(_, _, e)| !matches!(e, Entry::Recovery(_)))
                .map(|(s, _, e)| (*s, e))
                .collect();
            if expected != actual
                && let Some(row) = rows.get_mut(&r.path)
            {
                row.fail(
                    ResultKind::Error,
                    "A.16",
                    "registry entries disagree with local log entries up to through",
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn q7660_unlisted_segment_is_expected_only_above_every_listed_one_of_its_generation() {
        let listed: BTreeSet<(u32, u64)> = [(0, 2), (0, 5), (1, 9)].into();
        assert!(is_above_every_listed((0, 6), &listed));
        assert!(!is_above_every_listed((0, 5), &listed));
        assert!(!is_above_every_listed((0, 3), &listed));
        assert!(!is_above_every_listed((0, 1), &listed));
        assert!(is_above_every_listed((1, 10), &listed));
        assert!(!is_above_every_listed((1, 8), &listed));
        assert!(is_above_every_listed((2, 1), &listed));
    }
}
