//! Files whose header names another file of the store that holds the same bytes (format.md A.12, Q-4162, Q-13696).

use kvik_files::desc::{FileRef, kind};
use kvik_log::fs::{OpenMode, read_exact};
use kvik_log::name::SegmentName;
use kvik_log::sealed_check::{Stray, stray_of};
use kvik_log::store::LOG_DIR;

use super::*;

/// The detail of the segment file named `(generation, file_id, sealed)` when it is an identical copy of the sealed
/// segment its header names, present or released, or lies beside the unsealed segment of its name.
pub(super) fn segment(
    fs: &dyn Fs,
    store: &Path,
    bytes: &[u8],
    (generation, file_id, sealed): (u32, u64, bool),
    summary: &StoreSummary,
) -> Option<String> {
    let h = header_of(bytes, hdr_kind::LOG_SEGMENT, summary);
    if h.is_some_and(|h| (h.generation, h.file_id) == (generation, file_id)) {
        return None;
    }
    let name = |generation, file_id| SegmentName {
        generation,
        file_id,
        sealed: true,
    };
    let original = |h: FileHeader| format!("{LOG_DIR}/{}", name(h.generation, h.file_id));
    if !sealed {
        let original = original(h?);
        return read_file(fs, &store.join(&original), MAX_SEGMENT_FILE)
            .is_ok_and(|b| b == bytes)
            .then(|| format!("byte copy of {original} under an unsealed name"));
    }
    let store_id = summary.store_id.or(h.map(|h| h.store_id))?;
    match stray_of(
        fs,
        &store.join(LOG_DIR),
        &store_id,
        &name(generation, file_id),
    )? {
        Stray::Copy => {}
        Stray::Beside => {
            return Some(
                "stray file: not the segment of its name, which is not sealed yet; the store passes over it, and \
                 the seal keeps it under another name"
                    .to_owned(),
            );
        }
    }
    let h = h?;
    let original = original(h);
    let released = summary.manifest.as_ref().is_some_and(|m| {
        m.catalogue.released().contains_key(&FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: h.file_id,
        })
    });
    let state = if released { "released" } else { "present" };
    Some(format!(
        "stray file: an identical copy of {original} ({state}); the store passes over it and never deletes it"
    ))
}

/// The file `rel` is an identical copy of, beside it, when its header names another.
pub(super) fn sibling(
    fs: &dyn Fs,
    store: &Path,
    rel: &str,
    kind: &FileKind,
    summary: &StoreSummary,
) -> Option<String> {
    let (file_kind, dir, ext) = match kind {
        FileKind::Compacted(..) => (KIND_COMPACTED, "data", "kvc"),
        FileKind::ChunkIndex(..) => (KIND_INDEX, "data", "kvi"),
        FileKind::TreePart(..) => (KIND_TREE_PART, "tree", "kvt"),
        FileKind::TreeRoot(_) => (KIND_TREE_ROOT, "tree", "kvr"),
        FileKind::Registry(..) => (hdr_kind::REGISTRY, "registry", "reg"),
        _ => return None,
    };
    let mut head = [0u8; HEADER_LEN];
    let f = fs.open(&store.join(rel), OpenMode::Read).ok()?;
    if f.read_at(&mut head, 0).ok()? < HEADER_LEN {
        return None;
    }
    let h = header_of(&head, file_kind, summary)?;
    let original = if file_kind == KIND_TREE_ROOT {
        format!("{dir}/root-{:016x}.{ext}", h.file_id)
    } else {
        format!("{dir}/{:08x}-{:016x}.{ext}", h.generation, h.file_id)
    };
    if original == rel {
        return None;
    }
    same_bytes(fs, &store.join(&original), &store.join(rel))?.then_some(original)
}

/// Whether two files hold the same bytes, read a part at a time; `None` if a read fails.
fn same_bytes(fs: &dyn Fs, a: &Path, b: &Path) -> Option<bool> {
    const PART: u64 = 1 << 20;
    let open = |p| fs.open(p, OpenMode::Read).ok();
    let (a, b) = (open(a)?, open(b)?);
    let len = a.len().ok()?;
    if b.len().ok()? != len {
        return Some(false);
    }
    let mut at = 0;
    while at < len {
        let n = (len - at).min(PART);
        if read_exact(&*a, at, n).ok()? != read_exact(&*b, at, n).ok()? {
            return Some(false);
        }
        at += n;
    }
    Some(true)
}

/// The header `bytes` begin with, when it is one of this store and of kind `kind`.
fn header_of(bytes: &[u8], kind: u8, summary: &StoreSummary) -> Option<FileHeader> {
    let h = FileHeader::decode(bytes.get(..HEADER_LEN)?)?;
    (h.kind == kind && summary.store_id.is_none_or(|s| s == h.store_id)).then_some(h)
}
