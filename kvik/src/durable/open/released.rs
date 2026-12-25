//! An unseeded start over a released prefix (chunk track design §6.2 C3c1, C3e2; Q-4340, Q-4375).

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use kvik_log::entries::Entry;
use kvik_log::fs::Fs;
use kvik_log::registry::RegistryFile;
use kvik_log::writer::Position as LogPos;

use crate::durable::read;
use crate::error::OpenError;

/// Refuses an unseeded start over a released prefix when the registry it rebuilt from the kept log lacks a series
/// that a live compacted file names or the registry file defines: the rewrite of the registry file would lose it.
pub(crate) fn refuse_unseeded(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    defined: impl Fn(u32) -> bool,
) -> Result<(), OpenError> {
    if !released_prefix(fs, dir, &store_id) {
        return Ok(());
    }
    if let Ok(Some((_, file))) = kvik_log::registry::read_latest(fs, dir, &store_id)
        && let Some(series) = file.entries.iter().find_map(|(_, _, e)| match e {
            Entry::Definition(d) if !defined(d.id) => Some(d.id),
            _ => None,
        })
    {
        return Err(OpenError::RegistryMissing {
            file: dir.join(kvik_log::registry::REGISTRY_DIR),
            series,
        });
    }
    let chunks = read::chunks::Chunks::try_read(fs, dir, &store_id, u64::MAX)
        .map_err(|_| unreadable_manifest(dir))?;
    match read::chunk_source::undefined_series(fs, dir, store_id, &chunks, defined) {
        Ok(None) => Ok(()),
        Ok(Some((file, series))) => Err(OpenError::RegistryMissing { file, series }),
        Err((file, e)) => Err(read::chunk_source::open_error(dir, file, &e)),
    }
}

/// Whether a start that skipped damaged compacted files, ending at `skipped`, over a released or torn prefix cannot show
/// that no registry entry went with them (Q-7855, Q-7951): the registry file must read, cover each skipped file and
/// hold no entry, bar recovery entries, that the rebuilt registry `rebuilt` up to its `through` lacks.
pub(crate) fn skipped_unaccounted(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    skipped: &[LogPos],
    torn: bool,
    rebuilt: impl FnOnce(LogPos) -> RegistryFile,
) -> bool {
    if skipped.is_empty() || !(torn || released_prefix(fs, dir, &store_id)) {
        return false;
    }
    let Ok(Some((_, file))) = kvik_log::registry::read_latest(fs, dir, &store_id) else {
        return true;
    };
    // Q-7965: a registry file of another generation is not taken as covering a skipped file.
    if !skipped
        .iter()
        .all(|last| last.generation == file.generation && last.sequence <= file.through)
    {
        return true;
    }
    let held: BTreeMap<u64, Entry> = rebuilt(LogPos {
        generation: file.generation,
        sequence: file.through,
    })
    .entries
    .into_iter()
    .map(|(s, _, e)| (s, e))
    .collect();
    file.entries
        .iter()
        .any(|(s, _, e)| !matches!(e, Entry::Recovery(_)) && held.get(s) != Some(e))
}

/// Whether a log segment the manifest lists is gone from the log directory, released by a residence record or not;
/// a manifest or log directory that exists and cannot be read may hide one, so it answers `true` (Q-4532).
pub(crate) fn released_prefix(fs: &dyn kvik_log::fs::Fs, dir: &Path, store_id: &[u8; 16]) -> bool {
    let bytes = match fs
        .open(
            &dir.join(kvik_log::store::MANIFEST),
            kvik_log::fs::OpenMode::Read,
        )
        .and_then(|f| kvik_log::manifest::read_open(&*f))
    {
        Ok(b) => b,
        Err(e) => return e.kind() != io::ErrorKind::NotFound,
    };
    let Ok(read) = kvik_log::manifest::read_manifest(&bytes, store_id) else {
        return true;
    };
    let Ok(entries) = fs.read_dir(&dir.join(kvik_log::store::LOG_DIR)) else {
        return true;
    };
    let present: std::collections::BTreeSet<(u32, u64)> = entries
        .into_iter()
        .filter_map(|e| kvik_log::name::SegmentName::parse(&e.name))
        .map(|n| (n.generation, n.file_id))
        .collect();
    let released = kvik_log::manifest::released_segments(&bytes, &read);
    kvik_log::manifest::listed_segments(&bytes, &read)
        .iter()
        .any(|s| !present.contains(s) || released.contains(s) && !is_own(fs, dir, *s))
}

/// Whether what lies under a released segment's name may still be that segment, and no stray (format.md A.12).
fn is_own(fs: &dyn Fs, dir: &Path, (generation, file_id): (u32, u64)) -> bool {
    let n = kvik_log::name::SegmentName {
        generation,
        file_id,
        sealed: true,
    };
    let path = dir.join(kvik_log::store::LOG_DIR).join(n.to_string());
    !kvik_log::sealed_check::names_another(fs, &path, &n)
}

/// The registry entries live compacted files hold (Q-4401), each at its log position with its batch's receive time,
/// and the damaged files skipped (Q-7750).
pub(crate) fn compacted_entries(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
) -> Result<read::chunk_source::EntryRows, OpenError> {
    let chunks = read::chunks::Chunks::try_read(fs, dir, &store_id, u64::MAX)
        .map_err(|_| unreadable_manifest(dir))?;
    read::chunk_source::entry_rows(fs, dir, store_id, &chunks)
        .map_err(|(file, e)| read::chunk_source::open_error(dir, file, &e))
}

/// The greatest `t` of each series the live compacted files hold (Q-11597); a damaged one is passed over (Q-7750).
pub(crate) fn compacted_latest(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
) -> Result<std::collections::BTreeMap<u32, i64>, OpenError> {
    let chunks = read::chunks::Chunks::try_read(fs, dir, &store_id, u64::MAX)
        .map_err(|_| unreadable_manifest(dir))?;
    read::chunk_source::latest_by_series(fs, dir, store_id, &chunks, |_, e| {
        read::chunk_source::damaged(e)
    })
    .map_err(|(file, e)| read::chunk_source::open_error(dir, file, &e))
}

/// Whether the live compacted files cover every position up to `through` (C(g), spec §3).
pub(crate) fn covers(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    through: kvik_log::writer::Position,
) -> bool {
    read::chunks::Chunks::try_read(fs, dir, &store_id, u64::MAX).is_ok_and(|c| c.compacted(through))
}

fn unreadable_manifest(dir: &Path) -> OpenError {
    OpenError::Io {
        path: dir.to_path_buf(),
        source: io::Error::other("the manifest could not be read at the start"),
    }
}
