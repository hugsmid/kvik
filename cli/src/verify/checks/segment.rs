//! Log segments and seals (format.md A.4–A.9).

use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn verify_log_segment(
    fs: &dyn Fs,
    store: &Path,
    rel: &str,
    generation: u32,
    file_id: u64,
    sealed: bool,
    quick: bool,
    row: &mut VerifyRow,
    summary: &mut StoreSummary,
) {
    let bytes = match read_file(fs, &store.join(rel), MAX_SEGMENT_FILE) {
        Ok(b) => b,
        Err(e) => {
            row.fail(ResultKind::Error, "A.1", format!("cannot read {rel}: {e}"));
            summary.unread_segments.push((generation, file_id));
            return;
        }
    };
    if let Some(orig) = copy_of_sealed_segment(fs, store, &bytes, generation, file_id) {
        row.fail(
            ResultKind::Warning,
            "A.12",
            format!("byte copy of {orig}; a writer sets it aside, a reader reads the original"),
        );
        return;
    }
    let hdr = match check_header(
        &bytes,
        hdr_kind::LOG_SEGMENT,
        summary.store_id,
        Some(generation),
        Some(file_id),
    ) {
        Ok(h) => h,
        Err((clause, detail)) => {
            row.fail(ResultKind::Error, clause, detail);
            summary.unread_segments.push((generation, file_id));
            return;
        }
    };

    let seg_id = SegmentIdentity {
        store_id: hdr.store_id,
        file_id,
        generation,
    };
    let rep = match scan(&bytes, &seg_id, ScanLimit::End) {
        Ok(r) => r,
        Err(e) => {
            let (clause, detail) = map_format_error(e, "A.2");
            row.fail(ResultKind::Error, clause, detail);
            summary.unread_segments.push((generation, file_id));
            return;
        }
    };
    if matches!(rep.header, HeaderState::Invalid) {
        row.fail(ResultKind::Error, "A.1", "invalid segment header");
        return;
    }

    // Q-10931, Q-11533: an open segment's regions are judged as a sealed one's, below the mark only.
    let mut loss_faults = Vec::new();
    for reg in &rep.regions {
        let (clause, detail) = diagnose_log_fault(&bytes, reg.start);
        let first = match reg.last_sequence_before {
            Some(before) => before.checked_add(1),
            None => (hdr.base_sequence >= 1).then_some(hdr.base_sequence),
        };
        let last = reg.first_sequence_after.and_then(|a| a.checked_sub(1));
        loss_faults.push(LossFault {
            positions: first.zip(last).filter(|(f, l)| f <= l),
            clause,
            detail,
            ahead: row.result != ResultKind::Error,
        });
    }

    let mut batches_info = Vec::with_capacity(rep.batches.len());
    let mut batch_ends = Vec::with_capacity(rep.batches.len());
    let mut recovery_afters = Vec::new();
    let mut seg_first_seq: Option<u64> = None;
    let mut seg_last_seq: Option<u64> = None;
    let mut seg_first_time: Option<i64> = None;
    let mut seg_last_time: Option<i64> = None;
    let mut seg_fact_count = 0u64;
    let mut any_entries = false;
    let mut expected_next_seq: Option<u64> = None;

    for b in &rep.batches {
        let mut blk_off = b.offset;
        let mut batch_entries = Vec::new();
        let mut batch_fact_series: BTreeMap<u32, SeriesFactStats> = BTreeMap::new();
        let mut expected_block_seq = b.commit.first_sequence;

        for blk in &b.blocks {
            if let Err((clause, detail)) = check_raw_block(&bytes, blk_off) {
                row.fail(ResultKind::Error, clause, detail);
            }
            if (blk.block.header.flags & !FLAG_SKIPPABLE) != 0 {
                row.fail(
                    ResultKind::Error,
                    "A.2",
                    format!(
                        "block at offset {blk_off} has reserved header flag bits 0x{:02x}",
                        blk.block.header.flags
                    ),
                );
            }
            match blk.block.header.block_type {
                block_type::FACTS => match FactsBlock::decode(blk.block.body) {
                    Ok(fb) => {
                        if fb.first_sequence != expected_block_seq {
                            row.fail(
                                ResultKind::Error,
                                "A.4",
                                format!(
                                    "FACTS first_sequence {} disagrees with batch progression {expected_block_seq}",
                                    fb.first_sequence
                                ),
                            );
                        }
                        expected_block_seq =
                            expected_block_seq.saturating_add(fb.rows.len() as u64);
                        for r in &fb.rows {
                            seg_fact_count += 1;
                            batch_fact_series
                                .entry(r.series_id)
                                .and_modify(|st| {
                                    st.count += 1;
                                    st.min_t = st.min_t.min(r.t);
                                    st.max_t = st.max_t.max(r.t);
                                })
                                .or_insert(SeriesFactStats {
                                    count: 1,
                                    min_t: r.t,
                                    max_t: r.t,
                                });
                        }
                    }
                    Err(e) => {
                        let (clause, detail) = map_body_error(e, "A.5");
                        row.fail(ResultKind::Error, clause, detail);
                    }
                },
                block_type::ENTRIES => {
                    any_entries = true;
                    match EntriesBlock::decode(blk.block.body) {
                        Ok(eb) => {
                            if eb.first_sequence != expected_block_seq {
                                row.fail(
                                    ResultKind::Error,
                                    "A.4",
                                    format!(
                                        "ENTRIES first_sequence {} disagrees with batch progression {expected_block_seq}",
                                        eb.first_sequence
                                    ),
                                );
                            }
                            let mut seq = eb.first_sequence;
                            for ent in eb.entries {
                                let seq_span = ent.sequences();
                                if let Entry::Recovery(ref rec) = ent {
                                    recovery_afters.push((seq, rec.after));
                                }
                                batch_entries.push((seq, ent));
                                seq = seq.saturating_add(seq_span);
                            }
                            expected_block_seq = seq;
                        }
                        Err(e) => {
                            let (clause, detail) = map_body_error(e, "A.6");
                            row.fail(ResultKind::Error, clause, detail);
                        }
                    }
                }
                other => {
                    if !blk.block.header.skippable() {
                        row.fail(
                            ResultKind::Error,
                            "A.2",
                            format!("unsupported critical block type 0x{other:02x}"),
                        );
                    }
                }
            }
            blk_off += blk.block.header.block_len();
        }

        if blk_off != b.commit_offset() {
            row.fail(
                ResultKind::Error,
                "A.7",
                format!(
                    "batch data ends at {blk_off}, commit header says {}",
                    b.commit_offset()
                ),
            );
        }
        if let Err((clause, detail)) = check_raw_block(&bytes, b.commit_offset()) {
            row.fail(ResultKind::Error, clause, detail);
        } else if let Some(ch) = bytes
            .get(b.commit_offset() as usize..b.commit_offset() as usize + BLOCK_HEADER_LEN)
            .and_then(|s| BlockHeader::decode(s.try_into().ok()?))
            && (ch.flags & !FLAG_SKIPPABLE) != 0
        {
            row.fail(
                ResultKind::Error,
                "A.7",
                format!("commit block at {} has reserved flags", b.commit_offset()),
            );
        }

        if let Err(e) = BatchContent::decode(b) {
            let (clause, detail) = map_body_error(e, "A.4");
            row.fail(ResultKind::Error, clause, detail);
        }

        if seg_first_seq.is_none() {
            seg_first_seq = Some(b.commit.first_sequence);
            seg_first_time = Some(b.commit.commit_time);
        }
        seg_last_seq = Some(b.commit.last_sequence);
        seg_last_time = Some(b.commit.commit_time);
        batch_ends.push((b.commit.last_sequence, b.end()));

        if let Some(exp) = expected_next_seq
            && b.commit.first_sequence != exp
        {
            let explained = batch_entries.iter().any(
                |(_, e)| matches!(e, Entry::Recovery(r) if r.after.checked_add(1) == Some(exp)),
            );
            if !explained {
                let detail = format!(
                    "intra-segment sequence gap/overlap: got {}, expected {exp}",
                    b.commit.first_sequence
                );
                loss_faults.push(LossFault {
                    positions: (b.commit.first_sequence > exp)
                        .then(|| (exp, b.commit.first_sequence - 1)),
                    clause: "A.4",
                    detail,
                    ahead: row.result != ResultKind::Error,
                });
            }
        }
        expected_next_seq = b.commit.last_sequence.checked_add(1);

        batches_info.push(ScannedBatchInfo {
            first_sequence: b.commit.first_sequence,
            last_sequence: b.commit.last_sequence,
            entries: batch_entries,
            fact_series: batch_fact_series,
        });
    }

    let mut file_crc32c = None;
    let mut index_has_labels = false;
    let mut torn_start = None;
    let mut torn_diagnosis = None;

    if let Some(seal) = &rep.seal {
        if !sealed {
            row.fail(
                ResultKind::Warning,
                "A.9",
                "open segment already contains a seal (rename to .kvl incomplete)",
            );
        } else if seal.state != SealState::Sealed || seal.end != bytes.len() as u64 {
            row.fail(
                ResultKind::Error,
                "A.9",
                "sealed .kvl segment does not end cleanly at end marker",
            );
        }
        verify_seal(&bytes, seal, &rep.batches, &batches_info, any_entries, row);
        file_crc32c = Some(seal.trailer.file_crc32c);
        index_has_labels = seal
            .index
            .as_ref()
            .and_then(Option::as_ref)
            .is_some_and(|i| i.flags & INDEX_HAS_LABELS != 0);
    } else if sealed {
        if let Some(Tail::Torn { start, .. }) = rep.tail {
            let (clause, detail) = diagnose_log_fault(&bytes, start);
            row.fail(ResultKind::Error, clause, detail);
        } else {
            row.fail(
                ResultKind::Error,
                "A.9",
                "sealed .kvl segment lacks trailer and end marker",
            );
        }
    } else if let Some(Tail::Torn { start, .. }) = rep.tail {
        torn_start = Some(start);
        torn_diagnosis = Some(diagnose_log_fault(&bytes, start));
    }

    summary.log_segments.push(LogSegmentInfo {
        path: rel.to_owned(),
        generation: hdr.generation,
        file_id: hdr.file_id,
        sealed,
        base_sequence: hdr.base_sequence,
        first_sequence: seg_first_seq,
        last_sequence: seg_last_seq,
        first_commit_time: seg_first_time,
        last_commit_time: seg_last_time,
        has_entries: any_entries,
        index_has_labels,
        fact_count: seg_fact_count,
        file_crc32c,
        batch_ends,
        torn_start,
        torn_diagnosis,
        batches: batches_info,
        recovery_afters,
        loss_faults,
        byte_len: bytes.len() as u64,
        sha256: if quick { None } else { Some(sha256(&bytes)) },
    });
}

pub(super) fn verify_seal(
    bytes: &[u8],
    seal: &Seal,
    raw_batches: &[kvik_log::batch::Batch<'_>],
    batches: &[ScannedBatchInfo],
    any_entries: bool,
    row: &mut VerifyRow,
) {
    if let Err((clause, detail)) = check_raw_block(bytes, seal.trailer_offset) {
        row.fail(ResultKind::Error, clause, detail);
        return;
    }
    if !seal.file_crc_matches(bytes) {
        row.fail(
            ResultKind::Error,
            "A.9",
            "sealed segment file_crc32c mismatch",
        );
    }

    let tr = &seal.trailer;
    if tr.index_offset != 0 {
        if let Err((clause, detail)) = check_raw_block(bytes, tr.index_offset) {
            row.fail(ResultKind::Error, clause, detail);
            return;
        }
        let Some((_, idx_body, next_off)) =
            read_verified_block(bytes, tr.index_offset as usize, block_type::SEGMENT_INDEX)
        else {
            row.fail(
                ResultKind::Error,
                "A.8",
                "cannot read SEGMENT_INDEX block at trailer index_offset",
            );
            return;
        };
        match SegmentIndex::decode(idx_body) {
            Ok(idx) => {
                // Q-11536: reserved bits are written zero and ignored on read.
                if (idx.flags & !KNOWN_INDEX_FLAGS) != 0 {
                    row.fail(
                        ResultKind::Warning,
                        "A.8",
                        format!(
                            "segment index sets reserved flag bits 0x{:x}, ignored",
                            idx.flags
                        ),
                    );
                }
                if (idx.flags & 0x02) != 0 && (idx.flags & 0x01) == 0 {
                    row.fail(
                        ResultKind::Error,
                        "A.8",
                        "segment index sets has_labels without has_entries",
                    );
                }
                let found = segment_labels(
                    raw_batches
                        .iter()
                        .flat_map(|b| &b.blocks)
                        .filter(|blk| blk.block.header.block_type == block_type::ENTRIES)
                        .map(|blk| blk.block.body),
                );
                let index_says_labels = (idx.flags & INDEX_HAS_LABELS) != 0;
                if let Some(holds_label) = found
                    && holds_label != index_says_labels
                {
                    row.fail(
                        ResultKind::Error,
                        "A.8",
                        format!(
                            "segment index has_labels is {index_says_labels} but the segment {} a label change",
                            if holds_label { "holds" } else { "holds no" }
                        ),
                    );
                }
                let index_says_entries = (idx.flags & INDEX_HAS_ENTRIES) != 0;
                if any_entries && !index_says_entries {
                    row.fail(
                        ResultKind::Error,
                        "A.8",
                        "segment index omits has_entries despite ENTRIES blocks",
                    );
                }
                if !idx
                    .records
                    .windows(2)
                    .all(|w| w[0].series_id < w[1].series_id)
                {
                    row.fail(
                        ResultKind::Error,
                        "A.8",
                        "segment index series records not strictly ascending",
                    );
                }
                let mut actual_series: BTreeMap<u32, (u32, i64, i64)> = BTreeMap::new();
                for b in batches {
                    for (&sid, st) in &b.fact_series {
                        actual_series
                            .entry(sid)
                            .and_modify(|e| {
                                e.0 += st.count as u32;
                                e.1 = e.1.min(st.min_t);
                                e.2 = e.2.max(st.max_t);
                            })
                            .or_insert((st.count as u32, st.min_t, st.max_t));
                    }
                }
                if idx.records.len() != actual_series.len() {
                    row.fail(
                        ResultKind::Error,
                        "A.8",
                        format!(
                            "segment index lists {} series, facts contain {}",
                            idx.records.len(),
                            actual_series.len()
                        ),
                    );
                } else {
                    for ir in &idx.records {
                        let Some(&(cnt, min_t, max_t)) = actual_series.get(&ir.series_id) else {
                            row.fail(
                                ResultKind::Error,
                                "A.8",
                                format!("segment index lists missing series {}", ir.series_id),
                            );
                            break;
                        };
                        // A.8: both bounds are one-sided. `max_t` is a reach, at or above the greatest `t`; the
                        // index is a skipping hint, so a `min_t` below the least `t` hides nothing.
                        if ir.fact_count != cnt
                            || ir.min_t > ir.max_t
                            || ir.min_t > min_t
                            || ir.max_t < max_t
                        {
                            row.fail(
                                ResultKind::Error,
                                "A.8",
                                format!(
                                    "segment index record for series {} disagrees with segment facts",
                                    ir.series_id
                                ),
                            );
                            break;
                        }
                    }
                }
            }
            Err(_) => {
                row.fail(ResultKind::Error, "A.8", "invalid SEGMENT_INDEX block body");
            }
        }

        // Check optional A.8a SERIES_BATCHES block following SEGMENT_INDEX.
        let next_u64 = next_off as u64;
        if next_u64 < seal.trailer_offset {
            if let Err((clause, detail)) = check_raw_block(bytes, next_u64) {
                row.fail(ResultKind::Error, clause, detail);
            } else if let Some((_, sb_body, _)) =
                read_verified_block(bytes, next_off, block_type::SERIES_BATCHES)
            {
                match SeriesBatches::decode(sb_body, tr.index_offset) {
                    Some(sb) => {
                        let mut pairs = Vec::new();
                        for (rb, b) in raw_batches.iter().zip(batches.iter()) {
                            let bref = BatchRef {
                                offset: rb.offset as u32,
                                length: (rb.end() - rb.offset) as u32,
                            };
                            for &sid in b.fact_series.keys() {
                                pairs.push((sid, bref));
                            }
                        }
                        let expected = SeriesBatches::from_pairs(pairs);
                        if sb != expected {
                            row.fail(
                                ResultKind::Error,
                                "A.8a",
                                "SERIES_BATCHES does not match series batches in segment",
                            );
                        }
                    }
                    None => {
                        row.fail(ResultKind::Error, "A.8a", "invalid SERIES_BATCHES body");
                    }
                }
            }
        }
    }

    if tr.batch_count != raw_batches.len() as u64 {
        row.fail(
            ResultKind::Error,
            "A.9",
            format!(
                "trailer batch_count {} disagrees with commits ({})",
                tr.batch_count,
                raw_batches.len()
            ),
        );
    }
    let expected_first = raw_batches.first().map_or(0, |b| b.commit.first_sequence);
    let expected_last = raw_batches.last().map_or(0, |b| b.commit.last_sequence);
    let expected_entries: u64 = raw_batches.iter().map(|b| b.entry_count()).sum();
    if tr.first_sequence != expected_first
        || tr.last_sequence != expected_last
        || tr.entry_count != expected_entries
    {
        row.fail(
            ResultKind::Error,
            "A.9",
            "trailer sequence or entry counts disagree with scanned batches",
        );
    }
}

pub(super) fn diagnose_raw_block(
    bytes: &[u8],
    offset: u64,
    default: &'static str,
) -> (&'static str, String) {
    match check_raw_block(bytes, offset) {
        Err(e) => e,
        Ok(()) => (default, format!("invalid content at offset {offset}")),
    }
}

pub(super) fn diagnose_log_fault(bytes: &[u8], offset: u64) -> (&'static str, String) {
    // Walk raw blocks at `offset` to classify block framing vs FACTS/ENTRIES/COMMIT/seal errors.
    let mut off = offset;
    let mut blocks = Vec::new();
    let mut saw_seal = false;
    loop {
        if let Err((clause, detail)) = check_raw_block(bytes, off) {
            return (clause, detail);
        }
        let u = off as usize;
        // check_raw_block above proved the header is in bounds and decodes.
        let raw_hdr: [u8; BLOCK_HEADER_LEN] = bytes[u..u + BLOCK_HEADER_LEN]
            .try_into()
            .expect("fixed slice length");
        let bh = BlockHeader::decode(&raw_hdr).expect("checked by check_raw_block");
        let body = &bytes[u + BLOCK_HEADER_LEN..u + BLOCK_HEADER_LEN + bh.body_len as usize];
        match bh.block_type {
            block_type::FACTS => {
                if let Err(e) = FactsBlock::decode(body) {
                    return map_body_error(e, "A.5");
                }
                blocks.push(off);
            }
            block_type::ENTRIES => {
                if let Err(e) = EntriesBlock::decode(body) {
                    return map_body_error(e, "A.6");
                }
                blocks.push(off);
            }
            block_type::COMMIT => {
                if Commit::decode(body).is_err() {
                    return (
                        "A.7",
                        format!(
                            "invalid commit block body at offset {off} (expected {COMMIT_LEN} bytes)"
                        ),
                    );
                }
                if let Some(flags) = undefined_commit_flags(body) {
                    let element = Element::CommitFlags(flags);
                    return (
                        "A.3",
                        format!("unsupported critical element: {element} at offset {off}"),
                    );
                }
                if blocks.is_empty() {
                    return (
                        "A.7",
                        format!("commit block at offset {off} with no preceding data blocks"),
                    );
                }
                return (
                    "A.7",
                    format!(
                        "commit block mismatch (batch_crc32c, sequence or generation) at offset {off}"
                    ),
                );
            }
            block_type::TRAILER => {
                let next = off + bh.block_len();
                return (
                    "A.9",
                    format!("sealed segment missing or invalid end marker at offset {next}"),
                );
            }
            block_type::SEGMENT_INDEX | block_type::SERIES_BATCHES => {
                saw_seal = true;
            }
            other => {
                if !bh.skippable() {
                    return (
                        "A.2",
                        format!("unsupported critical block type 0x{other:02x} at offset {off}"),
                    );
                }
            }
        }
        let next = off + bh.block_len();
        if next >= bytes.len() as u64 {
            if saw_seal {
                return (
                    "A.9",
                    format!("incomplete seal sequence at offset {next} without trailer/end marker"),
                );
            }
            return (
                "A.2",
                format!("unclosed blocks without COMMIT starting at offset {offset}"),
            );
        }
        off = next;
    }
}

pub(super) fn check_raw_block(bytes: &[u8], offset: u64) -> Result<(), (&'static str, String)> {
    let off = usize::try_from(offset)
        .map_err(|_| ("A.2", "block offset exceeds address space".to_owned()))?;
    if !off.is_multiple_of(8) {
        return Err((
            "A.2",
            format!("block at offset {offset} is not 8-byte aligned"),
        ));
    }
    let Some(hdr_slice) = bytes.get(off..off + BLOCK_HEADER_LEN) else {
        return Err(("A.2", format!("truncated block header at offset {offset}")));
    };
    let raw_hdr: [u8; BLOCK_HEADER_LEN] = hdr_slice.try_into().expect("fixed slice length");
    let Some(bh) = BlockHeader::decode(&raw_hdr) else {
        return Err(("A.2", format!("invalid block header at offset {offset}")));
    };
    if bh.block_type == 0 {
        return Err((
            "A.2",
            format!("block header has block_type 0 at offset {offset}"),
        ));
    }
    if bh.body_len > MAX_BODY_LEN {
        return Err((
            "A.2",
            format!(
                "block body_len {} exceeds MAX_BODY_LEN at offset {offset}",
                bh.body_len
            ),
        ));
    }
    let body_start = off + BLOCK_HEADER_LEN;
    let body_end = body_start
        .checked_add(bh.body_len as usize)
        .ok_or(("A.2", "block length overflow".to_owned()))?;
    let next = body_end.div_ceil(8) * 8;
    let Some(body) = bytes.get(body_start..body_end) else {
        return Err(("A.2", format!("truncated block body at offset {offset}")));
    };
    let Some(pad) = bytes.get(body_end..next) else {
        return Err(("A.2", format!("truncated block padding at offset {offset}")));
    };
    if pad.iter().any(|&b| b != 0) {
        return Err(("A.2", format!("non-zero block padding at offset {offset}")));
    }
    if crc32c(body) != bh.body_crc32c {
        return Err(("A.2", format!("block CRC32C mismatch at offset {offset}")));
    }
    Ok(())
}

pub(super) fn read_verified_block(
    bytes: &[u8],
    offset: usize,
    expected_type: u8,
) -> Option<(BlockHeader, &[u8], usize)> {
    if !offset.is_multiple_of(8) {
        return None;
    }
    let raw: [u8; BLOCK_HEADER_LEN] = bytes
        .get(offset..offset + BLOCK_HEADER_LEN)?
        .try_into()
        .ok()?;
    let bh = BlockHeader::decode(&raw)?;
    if bh.block_type != expected_type {
        return None;
    }
    let body_start = offset + BLOCK_HEADER_LEN;
    let body_end = body_start.checked_add(bh.body_len as usize)?;
    let next = body_end.div_ceil(8) * 8;
    let body = bytes.get(body_start..body_end)?;
    if bytes.get(body_end..next)?.iter().any(|&b| b != 0) {
        return None;
    }
    if crc32c(body) != bh.body_crc32c {
        return None;
    }
    Some((bh, body, next))
}

pub(super) fn map_format_error(e: FormatError, default: &'static str) -> (&'static str, String) {
    match e {
        FormatError::Unsupported { element, .. } => match element {
            Element::FormatMajor(_) => ("A.1", format!("{e}")),
            Element::BlockType(_) => ("A.2", format!("{e}")),
            Element::MarkVersion(_) => ("A.10", format!("{e}")),
            Element::LayoutFlags(_) => ("A.14", format!("{e}")),
            Element::Column(_)
            | Element::FactFlags(_)
            | Element::FactEncoding { .. }
            | Element::FactCode { .. }
            | Element::EntryType(_)
            | Element::Field { .. }
            | Element::FieldValue { .. }
            | Element::CommitFlags(_) => ("A.3", format!("{e}")),
        },
        FormatError::WrongKind { .. }
        | FormatError::StoreIdMismatch
        | FormatError::HeaderMismatch { .. } => ("A.1", format!("{e}")),
        _ => (default, format!("{e}")),
    }
}

pub(super) fn map_body_error(e: BodyError, default: &'static str) -> (&'static str, String) {
    match e {
        BodyError::Unsupported(element) => ("A.3", format!("{NEWER_VERSION} ({element})")),
        BodyError::Invalid(ContentError::RecoveryNotAlone) => {
            ("A.4", "recovery entry not alone in batch".to_owned())
        }
        BodyError::Invalid(
            ContentError::FieldOrder { entry, field }
            | ContentError::FieldNotAllowed { entry, field },
        ) => (
            "A.3",
            format!("entry {entry} field {field} out of order or not allowed"),
        ),
        BodyError::Invalid(c) => (default, format!("invalid content: {c:?}")),
        BodyError::NonCanonical => (default, "non-canonical block content".to_owned()),
    }
}

/// format.md A.12 (Q-4162): a segment whose header names another sealed segment, with equal
/// bytes and a header that agrees with its own name, is a copy, not a refusal.
fn copy_of_sealed_segment(
    fs: &dyn Fs,
    store: &Path,
    bytes: &[u8],
    generation: u32,
    file_id: u64,
) -> Option<String> {
    let h = FileHeader::decode(bytes.get(..HEADER_LEN)?)?;
    if h.kind != hdr_kind::LOG_SEGMENT || (h.generation, h.file_id) == (generation, file_id) {
        return None;
    }
    let orig = format!("log/{:08x}-{:016x}.kvl", h.generation, h.file_id);
    let other = read_file(fs, &store.join(&orig), MAX_SEGMENT_FILE).ok()?;
    (other == bytes).then_some(orig)
}
