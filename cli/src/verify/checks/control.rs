//! Marks, cursors, leases and the registry.

use super::*;

pub(super) fn verify_mark(
    fs: &dyn Fs,
    store: &Path,
    rel: &str,
    row: &mut VerifyRow,
    summary: &mut StoreSummary,
) {
    let read = fs.open(&store.join(rel), OpenMode::Read).and_then(|f| {
        let len = f.len()?;
        Ok((len, read_span(&*f, 0, len.min(MARK_LEN as u64))?))
    });
    let (len, bytes) = match read {
        Ok(r) => r,
        Err(e) => {
            row.fail(
                ResultKind::Error,
                "A.10",
                format!("cannot read log/MARK: {e}"),
            );
            return;
        }
    };
    if len != MARK_LEN as u64 {
        row.fail(
            ResultKind::Warning,
            "A.10",
            format!("log/MARK size is {len} bytes (expected {MARK_LEN}); read slot by slot"),
        );
    }

    let mut best: Option<MarkSlot> = None;
    let mut corrupt_slots = 0usize;
    let mut store_mismatch = false;
    let mut unknown_ver: Option<u32> = None;

    for at in SLOT_OFFSETS {
        let Some(slot_bytes) = bytes.get(at..at + SLOT_LEN) else {
            corrupt_slots += 1;
            continue;
        };
        if slot_bytes.iter().all(|&b| b == 0) {
            continue;
        }
        let check_sid: [u8; 16] = match summary.store_id {
            Some(sid) => sid,
            None => slot_bytes[16..32].try_into().expect("16 bytes"),
        };
        match kvik_log::mark::MarkSlot::decode(slot_bytes, &check_sid) {
            SlotRead::Valid(slot) => {
                if best.as_ref().is_none_or(|cur| slot.counter > cur.counter) {
                    best = Some(slot);
                }
            }
            SlotRead::UnknownVersion(v) => {
                unknown_ver = Some(v);
            }
            SlotRead::Invalid => {
                let raw_sid: [u8; 16] = slot_bytes[16..32].try_into().expect("16 bytes");
                if summary.store_id.is_some()
                    && matches!(MarkSlot::decode(slot_bytes, &raw_sid), SlotRead::Valid(_))
                {
                    store_mismatch = true;
                } else {
                    corrupt_slots += 1;
                }
            }
        }
    }

    if let Some(v) = unknown_ver
        && best.is_none()
    {
        row.fail(
            ResultKind::Error,
            "A.10",
            format!("unsupported MARK slot version {v}"),
        );
        return;
    }

    match best {
        None => {
            if store_mismatch {
                row.fail(
                    ResultKind::Error,
                    "A.10",
                    "log/MARK slot store_id disagrees with STORE",
                );
            } else {
                row.fail(
                    ResultKind::Error,
                    "A.10",
                    "neither slot of log/MARK is valid",
                );
            }
        }
        Some(slot) => {
            if store_mismatch {
                row.fail(
                    ResultKind::Error,
                    "A.10",
                    "log/MARK slot store_id disagrees with STORE",
                );
            } else if corrupt_slots > 0 || unknown_ver.is_some() {
                row.fail(
                    ResultKind::Warning,
                    "A.10",
                    "one log/MARK slot is invalid; the other valid slot survived",
                );
            }
            summary.mark = Some(slot);
        }
    }
}

pub(super) fn verify_cursor(
    fs: &dyn Fs,
    store: &Path,
    rel: &str,
    expected_name: &str,
    row: &mut VerifyRow,
    summary: &mut StoreSummary,
) {
    let bytes = match read_file(fs, &store.join(rel), MAX_CURSOR_FILE) {
        Ok(b) => b,
        Err(e) => {
            row.fail(ResultKind::Error, "A.15", format!("cannot read {rel}: {e}"));
            return;
        }
    };
    let hdr = match check_header(&bytes, hdr_kind::CURSOR, summary.store_id, None, Some(0)) {
        Ok(h) => h,
        Err((clause, detail)) => {
            row.fail(ResultKind::Error, clause, detail);
            return;
        }
    };
    match decode_cursor(&bytes, &hdr.store_id) {
        Ok(cf) => {
            if cf.state.consumer != expected_name {
                row.fail(
                    ResultKind::Error,
                    "A.15",
                    format!(
                        "cursor consumer {:?} disagrees with filename {:?}",
                        cf.state.consumer, expected_name
                    ),
                );
            } else if let Err((clause, detail)) = check_raw_block(&bytes, HEADER_LEN as u64) {
                row.fail(ResultKind::Error, clause, detail);
            } else if cf.end < bytes.len() as u64 {
                row.fail(
                    ResultKind::Warning,
                    "A.15",
                    format!("cursor file has torn trailing bytes at offset {}", cf.end),
                );
            }
            summary.cursors.push(CursorInfo {
                path: rel.to_owned(),
                file: cf,
            });
        }
        Err(CursorError::Unsupported(e)) => {
            let (clause, detail) = map_format_error(e, "A.15");
            row.fail(ResultKind::Error, clause, detail);
        }
        Err(CursorError::Unreadable) => {
            let (clause, detail) = diagnose_raw_block(&bytes, HEADER_LEN as u64, "A.15");
            row.fail(ResultKind::Error, clause, detail);
        }
        Err(e) => {
            row.fail(ResultKind::Error, "A.15", format!("invalid cursor: {e}"));
        }
    }
}

/// A query slot file (A.12): empty; one at or above the status file's count is a note, since the writer's next open
/// removes it (Q-8338).
pub(super) fn verify_slot(
    fs: &dyn Fs,
    store: &Path,
    rel: &str,
    n: u32,
    row: &mut VerifyRow,
    summary: &mut StoreSummary,
) {
    match fs
        .open(&store.join(rel), kvik_log::fs::OpenMode::Read)
        .and_then(|f| f.len())
    {
        Ok(0) => {}
        Ok(len) => {
            row.fail(
                ResultKind::Warning,
                "A.12",
                format!("slot file of {len} bytes; slot files are empty"),
            );
            return;
        }
        Err(e) => {
            row.fail(
                ResultKind::Warning,
                "A.12",
                format!("cannot open {rel}: {e}"),
            );
            return;
        }
    }
    let id = summary.store_id;
    let count = *summary.slot_count.get_or_insert_with(|| {
        id.and_then(|id| crate::files::status(fs, store, &id).ok().flatten())
            .map(|(_, s)| s.slot_count)
            .filter(|&c| c > 0)
    });
    if let Some(c) = count.filter(|&c| n >= c) {
        row.clause = "A.12".into();
        row.detail = format!(
            "slot {n} is at or above the store's {c} slots; the writer's next open removes it"
        );
    }
}

pub(super) fn verify_lease(
    fs: &dyn Fs,
    store: &Path,
    rel: &str,
    row: &mut VerifyRow,
    summary: &mut StoreSummary,
) {
    let bytes = match read_file(fs, &store.join(rel), MAX_BLOCK_FILE) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            row.gone = true;
            return;
        }
        Err(e) => {
            row.fail(ResultKind::Error, "A.15", format!("cannot read {rel}: {e}"));
            return;
        }
    };
    if bytes.len() != LEASE_LEN {
        row.fail(
            ResultKind::Error,
            "A.15",
            format!("lease file length {} (expected {LEASE_LEN})", bytes.len()),
        );
        return;
    }
    let hdr = match check_header(&bytes, hdr_kind::LEASE, summary.store_id, None, Some(0)) {
        Ok(h) => h,
        Err((clause, detail)) => {
            row.fail(ResultKind::Error, clause, detail);
            return;
        }
    };
    if LeaseSlot::decode_file(&bytes, &hdr.store_id).is_none() {
        row.fail(
            ResultKind::Error,
            "A.15",
            "invalid lease slot CRC32C or header",
        );
    }
}

pub(super) fn verify_registry(
    fs: &dyn Fs,
    store: &Path,
    rel: &str,
    generation: u32,
    id: u64,
    row: &mut VerifyRow,
    summary: &mut StoreSummary,
) {
    let bytes = match read_file(fs, &store.join(rel), MAX_REGISTRY_FILE) {
        Ok(b) => b,
        Err(e) => {
            row.fail(ResultKind::Error, "A.16", format!("cannot read {rel}: {e}"));
            return;
        }
    };
    let hdr = match check_header(
        &bytes,
        hdr_kind::REGISTRY,
        summary.store_id,
        Some(generation),
        Some(id),
    ) {
        Ok(h) => h,
        Err((clause, detail)) => {
            row.fail(ResultKind::Error, clause, detail);
            return;
        }
    };
    match decode_registry(&bytes, &hdr.store_id) {
        Ok(reg) => {
            summary.registries.push(RegistryInfo {
                path: rel.to_owned(),
                generation,
                file: reg,
            });
        }
        Err(RegistryError::Unsupported(e)) => {
            let (clause, detail) = map_format_error(e, "A.16");
            row.fail(ResultKind::Error, clause, detail);
        }
        Err(RegistryError::Invalid(at)) => {
            let (clause, detail) = diagnose_raw_block(&bytes, at, "A.16");
            row.fail(ResultKind::Error, clause, detail);
        }
        Err(e) => {
            row.fail(ResultKind::Error, "A.16", format!("invalid registry: {e}"));
        }
    }
}
