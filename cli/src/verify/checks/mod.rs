//! Per-file verification of every store file kind against `docs/format*.md`.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use kvik_chunk::file::{
    CompactedFile, Fault as ChunkFault, FileElement as ChunkElement, FileError as ChunkFileError,
    Identity, IndexObject, KIND_COMPACTED, KIND_INDEX,
};
use kvik_files::catalogue::Catalogue;
use kvik_files::image::{ReadError as ManifestReadError, read as read_manifest};
use kvik_files::quarantine::Quarantine;
use kvik_files::record::{RecordError, record_type};
use kvik_files::restore::PartRecord;
use kvik_files::tier::CopyVerified;
use kvik_log::batch::SegmentIdentity;
use kvik_log::block::{
    BLOCK_HEADER_LEN, BlockHeader, FLAG_SKIPPABLE, MAX_BLOCK_FILE, MAX_BODY_LEN, block_type,
};
use kvik_log::body::{
    COMMIT_LEN, Commit, INDEX_HAS_ENTRIES, INDEX_HAS_LABELS, SegmentIndex, undefined_commit_flags,
};
use kvik_log::content::BatchContent;
use kvik_log::crc::crc32c;
use kvik_log::cursor::{CursorError, MAX_CURSOR_FILE, decode as decode_cursor};
use kvik_log::directory::{
    DerivedError, Family, logdir::Group as LogDirGroup, logdir::Root as LogDirRoot,
    series::SeriesDirectory, status::StatusFile,
};
use kvik_log::entries::{EntriesBlock, Entry};
use kvik_log::facts::FactsBlock;
use kvik_log::fs::{Fs, NO_LIMIT, OpenMode, read_file, read_span};
use kvik_log::header::{FileHeader, HEADER_LEN, kind as hdr_kind};
use kvik_log::lease::{LEASE_LEN, LeaseSlot};
use kvik_log::mark::{MARK_LEN, MarkSlot, SLOT_LEN, SLOT_OFFSETS, SlotRead};
use kvik_log::reader::MAX_SEGMENT_FILE;
use kvik_log::registry::{MAX_REGISTRY_FILE, RegistryError, decode as decode_registry};
use kvik_log::scan::{HeaderState, ScanLimit, Seal, SealState, Tail, scan};
use kvik_log::series_batches::{BatchRef, SeriesBatches};
use kvik_log::store::{StoreDescriptor, StoreError};
use kvik_log::{BodyError, ContentError, Element, FormatError};
use kvik_log::{FORMAT_MAJOR, NEWER_VERSION};
use kvik_tree::part::{KIND as KIND_TREE_PART, Part as TreePart};
use kvik_tree::root::{KIND as KIND_TREE_ROOT, Root as TreeRoot};
use kvik_tree::set::part_ref;
use kvik_tree::{FileError as TreeFileError, Refusal as TreeRefusal};

use super::labels::{segment_labels, verify_label_part};
use super::{
    ChunkIndexInfo, CompactedInfo, CursorInfo, FileKind, LogSegmentInfo, LossFault, ManifestInfo,
    RegistryInfo, ResultKind, ScannedBatchInfo, SeriesFactStats, StoreSummary, TreePartInfo,
    VerifyRow, hex16, sha256,
};

mod chunk;
mod control;
mod derived;
mod loss;
mod segment;
mod stray;
#[cfg(test)]
mod tests;
mod tree;

use chunk::*;
use control::*;
use derived::*;
pub(crate) use loss::{
    Held, compacted_through, damaged_but_held, holders, lost_end, merged_bucket_losses,
    merged_log_ranges, resolve_loss_faults, restored_end, state_missing_ends, torn_tail_covered,
};
use segment::*;
use tree::*;

const KNOWN_INDEX_FLAGS: u16 = 0x03;

/// Reads and verifies `STORE` first to extract `store_id`.
pub(crate) fn verify_store(fs: &dyn Fs, store: &Path, summary: &mut StoreSummary) -> VerifyRow {
    let mut row = VerifyRow::ok("STORE", "store");
    let bytes = match read_file(fs, &store.join("STORE"), MAX_BLOCK_FILE) {
        Ok(b) => b,
        Err(e) => {
            row.fail(ResultKind::Error, "A.12", format!("cannot read STORE: {e}"));
            return row;
        }
    };
    let hdr = match check_header(&bytes, hdr_kind::STORE, None, Some(0), Some(0)) {
        Ok(h) => h,
        Err((clause, detail)) => {
            row.fail(ResultKind::Error, clause, detail);
            return row;
        }
    };
    if hdr.base_sequence != 0 {
        row.fail(
            ResultKind::Error,
            "A.12",
            format!("STORE base_sequence is {} (expected 0)", hdr.base_sequence),
        );
        return row;
    }
    if let Err((clause, detail)) = check_raw_block(&bytes, HEADER_LEN as u64) {
        row.fail(ResultKind::Error, clause, detail);
        return row;
    }
    match StoreDescriptor::decode(&bytes) {
        Ok(desc) => {
            if desc.store_id != hdr.store_id {
                row.fail(
                    ResultKind::Error,
                    "A.12",
                    "STORE body store_id disagrees with A.1 header",
                );
                return row;
            }
            summary.store_id = Some(desc.store_id);
        }
        Err(StoreError::Unsupported { error: e, .. }) => {
            let (clause, detail) = map_format_error(e, "A.12");
            row.fail(ResultKind::Error, clause, detail);
        }
        Err(e) => {
            row.fail(ResultKind::Error, "A.12", format!("invalid STORE: {e}"));
        }
    }
    row
}

pub(crate) fn verify_label_part_file(
    fs: &dyn Fs,
    store: &Path,
    rel: &str,
    parts: (u32, u64, u64, u64),
    summary: &mut StoreSummary,
) -> VerifyRow {
    let mut row = VerifyRow::ok(rel, "label-part");
    let bytes = match read_file(fs, &store.join(rel), NO_LIMIT) {
        Ok(b) => b,
        Err(e) => {
            row.fail(ResultKind::Error, "A.19", format!("cannot read {rel}: {e}"));
            return row;
        }
    };
    match verify_label_part(rel, &bytes, summary.store_id, parts) {
        Ok(data) => summary.label_parts.push(data),
        Err(fault) => row.fail(ResultKind::Error, fault.clause, fault.detail),
    }
    row
}

pub(crate) fn verify_file(
    fs: &dyn Fs,
    store: &Path,
    rel: &str,
    kind: FileKind,
    quick: bool,
    summary: &mut StoreSummary,
) -> VerifyRow {
    let mut row = VerifyRow::ok(rel, kind.label());
    if let Some(orig) = stray::sibling(fs, store, rel, &kind, summary) {
        row.fail(
            ResultKind::Warning,
            "A.12",
            format!("stray file: an identical copy of {orig}"),
        );
        return row;
    }
    match kind {
        FileKind::Store => unreachable!(),
        FileKind::Lock
        | FileKind::RebuildMarker
        | FileKind::DiskSamples
        | FileKind::ScrubState
        | FileKind::BucketCheckState => {}
        FileKind::Temp => {
            row.fail(
                ResultKind::Warning,
                "A.12",
                "leftover temporary file in store directory",
            );
        }
        FileKind::Quarantine => {
            row.fail(ResultKind::Warning, "A.12", "quarantined file present");
        }
        FileKind::Copy => {}
        FileKind::Kept => {
            row.fail(
                ResultKind::Warning,
                "A.12",
                "damaged file kept as evidence until its corruption is acknowledged",
            );
        }
        FileKind::Aside => {
            row.fail(
                ResultKind::Warning,
                "A.12",
                "stray file: found under the name of a segment that was sealed or released there; kept, and never \
                 deleted by the store",
            );
        }
        FileKind::BadName { clause, .. } => {
            row.fail(
                ResultKind::Error,
                clause,
                format!("malformed store file name {rel:?}"),
            );
        }
        FileKind::Unknown => {
            row.fail(
                ResultKind::Warning,
                "A.12",
                format!("unrecognised file in store directory: {rel:?}"),
            );
        }
        FileKind::Mark => verify_mark(fs, store, rel, &mut row, summary),
        FileKind::LogSegment(sn) => {
            verify_log_segment(
                fs,
                store,
                rel,
                sn.generation,
                sn.file_id,
                true,
                quick,
                &mut row,
                summary,
            );
        }
        FileKind::LogOpen(sn) => {
            verify_log_segment(
                fs,
                store,
                rel,
                sn.generation,
                sn.file_id,
                false,
                quick,
                &mut row,
                summary,
            );
        }
        FileKind::Manifest => verify_manifest(fs, store, rel, &mut row, summary),
        FileKind::Cursor(name) => verify_cursor(fs, store, rel, &name, &mut row, summary),
        FileKind::Lease => verify_lease(fs, store, rel, &mut row, summary),
        FileKind::Slot(n) => verify_slot(fs, store, rel, n, &mut row, summary),
        FileKind::Registry(generation, id) => {
            verify_registry(fs, store, rel, generation, id, &mut row, summary);
        }
        FileKind::Derived(fam, id) => {
            verify_derived(fs, store, rel, fam, id, &mut row, summary);
        }
        FileKind::Compacted(generation, id) => {
            verify_compacted(fs, store, rel, generation, id, quick, &mut row, summary);
        }
        FileKind::ChunkIndex(generation, id) => {
            verify_chunk_index(fs, store, rel, generation, id, &mut row, summary);
        }
        FileKind::TreePart(generation, id) => {
            verify_tree_part(fs, store, rel, generation, id, &mut row, summary);
        }
        FileKind::TreeRoot(seq) => {
            verify_tree_root(fs, store, rel, seq, &mut row, summary);
        }
        FileKind::LabelPart(_, _, _, _) => unreachable!(),
    }
    row
}

pub(crate) fn check_header(
    bytes: &[u8],
    expected_kind: u8,
    expected_store_id: Option<[u8; 16]>,
    expected_generation: Option<u32>,
    expected_file_id: Option<u64>,
) -> Result<FileHeader, (&'static str, String)> {
    if bytes.len() < HEADER_LEN {
        return Err((
            "A.1",
            format!(
                "file shorter than {HEADER_LEN}-byte A.1 header ({} bytes)",
                bytes.len()
            ),
        ));
    }
    let Some(h) = FileHeader::decode(&bytes[..HEADER_LEN]) else {
        return Err((
            "A.1",
            "invalid A.1 file header (magic or header CRC32C)".to_owned(),
        ));
    };
    // format.md A.1: a format_major of 0 reads as supported (Q-4150).
    if h.format_major != FORMAT_MAJOR && h.format_major != 0 {
        return Err((
            "A.1",
            format!(
                "{NEWER_VERSION} (format major version {}, supported: {FORMAT_MAJOR})",
                h.format_major
            ),
        ));
    }
    if h.kind != expected_kind {
        return Err((
            "A.1",
            format!("file header kind {} (expected {expected_kind})", h.kind),
        ));
    }
    if let Some(sid) = expected_store_id
        && h.store_id != sid
    {
        return Err((
            "A.1",
            format!(
                "header store_id {} disagrees with STORE {}",
                hex16(&h.store_id),
                hex16(&sid)
            ),
        ));
    }
    if let Some(generation) = expected_generation
        && h.generation != generation
    {
        return Err((
            "A.1",
            format!(
                "header generation {} disagrees with name ({generation})",
                h.generation
            ),
        ));
    }
    if let Some(fid) = expected_file_id
        && h.file_id != fid
    {
        return Err((
            "A.1",
            format!("header file_id {} disagrees with name ({fid})", h.file_id),
        ));
    }
    Ok(h)
}
