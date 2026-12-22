//! Tree parts and roots.

use super::*;

pub(super) fn verify_tree_part(
    fs: &dyn Fs,
    store: &Path,
    rel: &str,
    generation: u32,
    id: u64,
    row: &mut VerifyRow,
    summary: &mut StoreSummary,
) {
    let bytes = match read_file(fs, &store.join(rel), NO_LIMIT) {
        Ok(b) => b,
        Err(e) => {
            row.fail(ResultKind::Error, "T.11", format!("cannot read {rel}: {e}"));
            return;
        }
    };
    if let Err((clause, detail)) = check_header(
        &bytes,
        KIND_TREE_PART,
        summary.store_id,
        Some(generation),
        Some(id),
    ) {
        row.fail(ResultKind::Error, clause, detail);
        return;
    }
    match TreePart::decode(&bytes) {
        Ok(part) => {
            let pref = part_ref(&part, &bytes);
            summary.tree_parts.push(TreePartInfo {
                generation,
                file_id: id,
                part_ref: pref,
            });
        }
        Err(e) => {
            let (clause, detail) = map_tree_error(e, "T.11");
            row.fail(ResultKind::Error, clause, detail);
        }
    }
}

pub(super) fn verify_tree_root(
    fs: &dyn Fs,
    store: &Path,
    rel: &str,
    seq: u64,
    row: &mut VerifyRow,
    summary: &mut StoreSummary,
) {
    let bytes = match read_file(fs, &store.join(rel), MAX_BLOCK_FILE) {
        Ok(b) => b,
        Err(e) => {
            row.fail(ResultKind::Error, "T.12", format!("cannot read {rel}: {e}"));
            return;
        }
    };
    if let Err((clause, detail)) =
        check_header(&bytes, KIND_TREE_ROOT, summary.store_id, None, Some(seq))
    {
        row.fail(ResultKind::Error, clause, detail);
        return;
    }
    match TreeRoot::decode(&bytes) {
        Ok(root) => {
            if root.seq != seq {
                row.fail(
                    ResultKind::Error,
                    "T.12",
                    format!("tree root seq {} disagrees with filename ({seq})", root.seq),
                );
            } else {
                summary.tree_roots.push((rel.to_owned(), root));
            }
        }
        Err(e) => {
            let (clause, detail) = map_tree_error(e, "T.12");
            row.fail(ResultKind::Error, clause, detail);
        }
    }
}

pub(super) fn map_tree_error(e: TreeFileError, default: &'static str) -> (&'static str, String) {
    match e.refusal {
        TreeRefusal::Header
        | TreeRefusal::Kind
        | TreeRefusal::NewerMajor
        | TreeRefusal::OlderMajor
        | TreeRefusal::HeaderReserved => ("A.1", format!("{e}")),
        TreeRefusal::BlockHeader
        | TreeRefusal::BlockReserved
        | TreeRefusal::BodyLength
        | TreeRefusal::BodyChecksum
        | TreeRefusal::Padding => ("A.2", format!("{e}")),
        TreeRefusal::UnknownBlock
        | TreeRefusal::RecordSize
        | TreeRefusal::UnknownClass
        | TreeRefusal::EntryFlag
        | TreeRefusal::NodeForm
        | TreeRefusal::FloorFlag => ("A.3", format!("{e}")),
        TreeRefusal::Node
        | TreeRefusal::NodeSpan
        | TreeRefusal::NodeEmpty
        | TreeRefusal::NodeKind => ("T.6", format!("{e}")),
        _ => (default, format!("{e}")),
    }
}
