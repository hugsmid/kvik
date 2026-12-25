//! Cross-file checks of derived files, chunk indexes, tree roots and label parts against their sources.

use std::collections::BTreeMap;

use kvik_log::writer::Position;

use super::super::{CompactedInfo, ResultKind, StoreSummary, VerifyRow};
use super::mark_position;

pub(super) fn check_derived(rows: &mut BTreeMap<String, VerifyRow>, summary: &StoreSummary) {
    let mark_pos = mark_position(summary);
    let mut group_by_crc: BTreeMap<(u32, u32), &kvik_log::directory::logdir::Group> =
        BTreeMap::new();

    // 1. Check derived logdir group files against local sealed `.kvl` segments.
    for (path, _frame, group, body_crc) in &summary.derived_logdir_groups {
        group_by_crc.insert((group.number, *body_crc), group);
        for sr in &group.segments {
            if let Some(seg) = summary
                .log_segments
                .iter()
                .find(|s| s.generation == sr.generation && s.file_id == sr.file_id && s.sealed)
                // Damaged, and noted as that: the record is of what was sealed.
                .filter(|s| crate::verify::checks::damaged_but_held(summary, s).is_none())
            {
                let seq_match = seg.first_sequence == Some(sr.first_sequence)
                    && seg.last_sequence == Some(sr.last_sequence);
                let time_match = seg.first_commit_time == Some(sr.first_commit_time)
                    && seg.last_commit_time == Some(sr.last_commit_time);
                let crc_match = seg.file_crc32c == Some(sr.file_crc32c);
                let sha_match = seg.sha256.is_none_or(|h| h == sr.sha256);
                // Bit 2 is a hint (Q-9983): set over an unflagged index is wrong; clear proves nothing (Q-10325).
                if sr.has_labels
                    && !seg.index_has_labels
                    && let Some(row) = rows.get_mut(path)
                {
                    row.fail(
                        ResultKind::Error,
                        "A.18",
                        format!(
                            "logdir group record for {:08x}-{:016x} sets has_labels over a segment index without it or one that cannot be read",
                            sr.generation, sr.file_id
                        ),
                    );
                }
                if !seq_match
                    || !time_match
                    || seg.has_entries != sr.has_entries
                    || seg.fact_count != sr.fact_count
                    || seg.byte_len != sr.len
                    || !crc_match
                    || !sha_match
                {
                    if let Some(row) = rows.get_mut(path) {
                        row.fail(
                            ResultKind::Error,
                            "A.18",
                            format!(
                                "logdir group record for {:08x}-{:016x} disagrees with segment",
                                sr.generation, sr.file_id
                            ),
                        );
                    }
                    break;
                }
            }
        }
    }

    // 2. Check derived logdir root files against mark, MANIFEST, and groups.
    for (path, _frame, root) in &summary.derived_logdir_roots {
        if let Some(mp) = mark_pos
            && root.through > mp
        {
            if let Some(row) = rows.get_mut(path) {
                row.fail(
                    ResultKind::Error,
                    "A.18",
                    format!(
                        "logdir root through ({}, {}) exceeds durable mark",
                        root.through.generation, root.through.sequence
                    ),
                );
            }
            continue;
        }
        if let Some(man) = &summary.manifest
            && root.manifest_end > man.byte_len
        {
            if let Some(row) = rows.get_mut(path) {
                row.fail(
                    ResultKind::Error,
                    "A.18",
                    "logdir root manifest_end exceeds MANIFEST file length",
                );
            }
            continue;
        }
        if root.epoch > 0
            && let Some(man) = &summary.manifest
            && let Some(&(end_off, block_crc)) = man.record_blocks.get(&root.epoch)
            && (end_off != root.manifest_end || block_crc != root.manifest_crc32c)
        {
            if let Some(row) = rows.get_mut(path) {
                row.fail(
                    ResultKind::Error,
                    "A.18",
                    "logdir root manifest epoch/offset/CRC disagrees with MANIFEST",
                );
            }
            continue;
        }
        for ge in &root.groups {
            if let Some(grp) = group_by_crc.get(&(ge.number, ge.body_crc32c))
                && grp.entry() != *ge
            {
                if let Some(row) = rows.get_mut(path) {
                    row.fail(
                        ResultKind::Error,
                        "A.18",
                        format!(
                            "logdir root group {} entry disagrees with group file",
                            ge.number
                        ),
                    );
                }
                break;
            }
        }
    }

    // 3. Check derived series directories against mark and local logs.
    for (path, _frame, sd) in &summary.derived_series {
        if let Some(mp) = mark_pos
            && sd.through > mp
        {
            if let Some(row) = rows.get_mut(path) {
                row.fail(
                    ResultKind::Error,
                    "A.18",
                    format!(
                        "series directory through ({}, {}) exceeds durable mark",
                        sd.through.generation, sd.through.sequence
                    ),
                );
            }
            continue;
        }
        let gen_id = sd.through.generation;
        let has_compacted = summary.compacted.iter().any(|c| c.generation == gen_id);
        let has_losses = summary
            .manifest
            .as_ref()
            .is_some_and(|m| m.catalogue.losses().any(|l| l.extent().0.0 == gen_id));
        let has_all_local = !has_compacted
            && !has_losses
            && summary.log_segments.iter().all(|s| s.generation == gen_id);
        if has_all_local {
            let mut counts: BTreeMap<u32, u64> = BTreeMap::new();
            for seg in summary
                .log_segments
                .iter()
                .filter(|s| s.generation == gen_id)
            {
                for b in &seg.batches {
                    if b.first_sequence > sd.through.sequence {
                        continue;
                    }
                    if b.last_sequence <= sd.through.sequence {
                        for (&sid, st) in &b.fact_series {
                            *counts.entry(sid).or_default() += st.count;
                        }
                    }
                }
            }
            for e in &sd.entries {
                if let Some(&cnt) = counts.get(&e.series_id)
                    && cnt != e.fact_count
                {
                    if let Some(row) = rows.get_mut(path) {
                        row.fail(
                            ResultKind::Error,
                            "A.18",
                            format!(
                                "series {} fact_count {} disagrees with log ({cnt})",
                                e.series_id, e.fact_count
                            ),
                        );
                    }
                    break;
                }
            }
        }
    }

    // 4. Check derived status file `mark_synced`.
    for (path, _frame, st) in &summary.derived_status {
        if let Some(mp) = mark_pos
            && st.mark_synced > mp
            && let Some(row) = rows.get_mut(path)
        {
            row.fail(
                ResultKind::Error,
                "A.18",
                format!(
                    "status mark_synced ({}, {}) exceeds durable mark ({}, {})",
                    st.mark_synced.generation, st.mark_synced.sequence, mp.generation, mp.sequence
                ),
            );
        }
    }
}

pub(super) fn check_chunk_indexes(rows: &mut BTreeMap<String, VerifyRow>, summary: &StoreSummary) {
    let comp_by_key: BTreeMap<(u32, u64), &CompactedInfo> = summary
        .compacted
        .iter()
        .map(|c| ((c.generation, c.file_id), c))
        .collect();

    for idx in &summary.chunk_indexes {
        let Some(comp) = comp_by_key.get(&(idx.generation, idx.file_id)) else {
            continue;
        };
        if comp.byte_len != idx.compacted_len {
            if let Some(row) = rows.get_mut(&idx.path) {
                row.fail(
                    ResultKind::Error,
                    "B.2",
                    format!(
                        "chunk index compacted length {} disagrees with .kvc ({})",
                        idx.compacted_len, comp.byte_len
                    ),
                );
            }
        } else if let Some(h) = comp.sha256
            && h != idx.compacted_hash
        {
            if let Some(row) = rows.get_mut(&idx.path) {
                row.fail(
                    ResultKind::Error,
                    "B.2",
                    "chunk index compacted SHA-256 disagrees with .kvc file",
                );
            }
        } else if !comp.per_file_error
            && (idx.trailer != comp.trailer || idx.layout != comp.layout)
            && let Some(row) = rows.get_mut(&idx.path)
        {
            row.fail(
                ResultKind::Error,
                "B.2",
                "chunk index trailer/layout disagrees with .kvc segment",
            );
        }
    }
}

pub(super) fn check_tree_roots(rows: &mut BTreeMap<String, VerifyRow>, summary: &StoreSummary) {
    let mark_pos = mark_position(summary);
    let parts_by_id: BTreeMap<(u32, u64), _> = summary
        .tree_parts
        .iter()
        .map(|p| ((p.generation, p.file_id), p))
        .collect();

    for (path, root) in &summary.tree_roots {
        if let Some(mp) = mark_pos
            && root.checkpoint > mp
        {
            if let Some(row) = rows.get_mut(path) {
                row.fail(
                    ResultKind::Error,
                    "T.12",
                    format!(
                        "tree root checkpoint ({}, {}) exceeds durable mark ({}, {})",
                        root.checkpoint.generation,
                        root.checkpoint.sequence,
                        mp.generation,
                        mp.sequence
                    ),
                );
            }
            continue;
        }
        for pref in &root.parts {
            let Some(part) = parts_by_id.get(&(root.header.generation, pref.file_id)) else {
                if let Some(row) = rows.get_mut(path) {
                    row.fail(
                        ResultKind::Error,
                        "T.12",
                        format!(
                            "tree root references missing part {:08x}-{:016x}.kvt",
                            root.header.generation, pref.file_id
                        ),
                    );
                }
                break;
            };
            if part.part_ref != *pref {
                if let Some(row) = rows.get_mut(path) {
                    row.fail(
                        ResultKind::Error,
                        "T.12",
                        format!(
                            "tree root part {:08x}-{:016x} record disagrees with .kvt file",
                            root.header.generation, pref.file_id
                        ),
                    );
                }
                break;
            }
        }
    }
}

pub(super) fn check_label_parts(rows: &mut BTreeMap<String, VerifyRow>, summary: &StoreSummary) {
    let losses: Vec<_> = summary
        .manifest
        .as_ref()
        .map(|m| m.catalogue.losses().collect())
        .unwrap_or_default();

    for part in &summary.label_parts {
        if let Some(mark_pos) = mark_position(summary)
            && (Position {
                generation: part.generation,
                sequence: part.through,
            }) > mark_pos
        {
            if let Some(row) = rows.get_mut(&part.path) {
                row.fail(
                    ResultKind::Error,
                    "A.19",
                    format!(
                        "label part through ({}, {}) exceeds durable mark ({}, {})",
                        part.generation, part.through, mark_pos.generation, mark_pos.sequence
                    ),
                );
            }
            continue;
        }
        let overlaps_loss = part.after < part.through
            && losses.iter().any(|l| {
                let p_first = (part.generation, part.after + 1);
                let p_last = (part.generation, part.through);
                p_first <= l.extent().1 && l.extent().0 <= p_last
            });
        if overlaps_loss && let Some(row) = rows.get_mut(&part.path) {
            row.note(
                "A.19",
                "label part range overlaps recorded lost range in MANIFEST",
            );
        }
    }
}
