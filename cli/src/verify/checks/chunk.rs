//! Compacted chunk files and the chunk index (format-compacted.md).

use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn verify_compacted(
    fs: &dyn Fs,
    store: &Path,
    rel: &str,
    generation: u32,
    id: u64,
    quick: bool,
    row: &mut VerifyRow,
    summary: &mut StoreSummary,
) {
    let bytes = match read_file_bytes(fs, &store.join(rel)) {
        Ok(b) => b,
        Err(e) => {
            row.fail(ResultKind::Error, "B.1", format!("cannot read {rel}: {e}"));
            return;
        }
    };
    let hdr = match check_header(
        &bytes,
        KIND_COMPACTED,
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
    let ident = Identity {
        store_id: hdr.store_id,
        file_id: id,
        generation,
    };
    let cf = match CompactedFile::open(bytes.as_slice(), &ident, None) {
        Ok(c) => c,
        Err(e) => {
            let (clause, detail) = map_chunk_file_error(e, "B.1");
            row.fail(ResultKind::Error, clause, detail);
            return;
        }
    };

    let t_off = cf.trailer_offset() as usize;
    if t_off <= bytes.len() && crc32c(&bytes[..t_off]) != cf.trailer().file_crc32c {
        row.fail(
            ResultKind::Error,
            "B.1",
            "compacted segment file_crc32c mismatch",
        );
    }

    match cf.index() {
        Ok(index_entries) => {
            for entry in &index_entries {
                let dir = match cf.directory(entry) {
                    Ok(d) => d,
                    Err(e) => {
                        let (clause, detail) = map_chunk_file_error(e, "B.1");
                        row.fail(ResultKind::Error, clause, detail);
                        break;
                    }
                };
                for bi in 0..dir.blocks.len() {
                    if let Err(e) = cf.read_block(entry, &dir, bi) {
                        let (clause, detail) = map_chunk_file_error(e, "C.11");
                        row.fail(ResultKind::Error, clause, detail);
                        break;
                    }
                }
                if row.result == ResultKind::Error {
                    break;
                }
            }
        }
        Err(e) => {
            let (clause, detail) = map_chunk_file_error(e, "B.1");
            row.fail(ResultKind::Error, clause, detail);
        }
    }

    if let Err(e) = cf.batches() {
        let (clause, detail) = map_chunk_file_error(e, "B.1");
        row.fail(ResultKind::Error, clause, detail);
    }
    if let Err(e) = cf.entries() {
        let (clause, detail) = map_chunk_file_error(e, "B.1");
        row.fail(ResultKind::Error, clause, detail);
    }

    summary.compacted.push(CompactedInfo {
        path: rel.to_owned(),
        generation,
        file_id: id,
        byte_len: bytes.len() as u64,
        sha256: if quick { None } else { Some(sha256(&bytes)) },
        layout: cf.layout(),
        trailer: *cf.trailer(),
        per_file_error: row.result == ResultKind::Error,
    });
}

pub(super) fn verify_chunk_index(
    fs: &dyn Fs,
    store: &Path,
    rel: &str,
    generation: u32,
    id: u64,
    row: &mut VerifyRow,
    summary: &mut StoreSummary,
) {
    let bytes = match read_file_bytes(fs, &store.join(rel)) {
        Ok(b) => b,
        Err(e) => {
            row.fail(ResultKind::Error, "B.2", format!("cannot read {rel}: {e}"));
            return;
        }
    };
    let hdr = match check_header(
        &bytes,
        KIND_INDEX,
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
    let ident = Identity {
        store_id: hdr.store_id,
        file_id: id,
        generation,
    };
    let idx = match IndexObject::open(bytes.as_slice(), &ident) {
        Ok(i) => i,
        Err(e) => {
            let (clause, detail) = map_chunk_file_error(e, "B.2");
            row.fail(ResultKind::Error, clause, detail);
            return;
        }
    };
    if let Err(e) = idx.index() {
        let (clause, detail) = map_chunk_file_error(e, "B.2");
        row.fail(ResultKind::Error, clause, detail);
        return;
    }

    summary.chunk_indexes.push(ChunkIndexInfo {
        path: rel.to_owned(),
        generation,
        file_id: id,
        compacted_hash: idx.sha256(),
        compacted_len: idx.segment_len(),
        trailer: *idx.segment_trailer(),
        layout: idx.layout().clone(),
    });
}

pub(super) fn map_chunk_file_error(
    e: ChunkFileError,
    default: &'static str,
) -> (&'static str, String) {
    match e {
        ChunkFileError::Invalid {
            fault: ChunkFault::Header,
            ..
        }
        | ChunkFileError::Refused(_) => ("A.1", format!("{e}")),
        ChunkFileError::Invalid {
            fault:
                ChunkFault::BlockHeader
                | ChunkFault::BlockLength
                | ChunkFault::BlockChecksum
                | ChunkFault::BlockType { .. },
            ..
        } => ("A.2", format!("{e}")),
        ChunkFileError::Unsupported {
            element: ChunkElement::FormatMajor(_),
            ..
        } => ("A.1", format!("{NEWER_VERSION} ({e})")),
        ChunkFileError::Unsupported { .. } => ("A.3", format!("{NEWER_VERSION} ({e})")),
        ChunkFileError::Invalid {
            fault: ChunkFault::Data(de),
            ..
        } => {
            if let ChunkDecodeError::Unsupported(_) = de {
                return ("A.3", format!("{NEWER_VERSION} ({de})"));
            }
            ("C.11", format!("{de}"))
        }
        ChunkFileError::Invalid {
            fault: ChunkFault::Entries(_),
            ..
        } => ("A.6", format!("{e}")),
        ChunkFileError::Invalid {
            fault:
                ChunkFault::Body(_)
                | ChunkFault::Mismatch(_)
                | ChunkFault::EndMarker
                | ChunkFault::FileChecksum
                | ChunkFault::NoBatch(_, _)
                | ChunkFault::Binding,
            ..
        } => (default, format!("{e}")),
        other => (default, format!("{other}")),
    }
}
