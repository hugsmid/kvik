//! The compacted files' part in a start from the log (`spec.md` §3 Order of a start).

use super::*;

/// Restores the registry entries the live compacted files hold below the kept log and claims their keys for the
/// decider; returns the entries restored. Refuses a start whose compacted files cannot stand in for what the log
/// passed over.
#[allow(clippy::too_many_arguments)]
pub(super) fn compacted(
    env: &Env,
    dir: &Path,
    store_id: [u8; 16],
    skipped: &[(u32, u64)],
    passed_through: Option<kvik_log::writer::Position>,
    index: &mut super::super::index::Index,
    decider: &mut super::super::ingest::Decider,
    latch: &Arc<Latch>,
) -> Result<super::super::deliver::Below, OpenError> {
    let mut damaged_lasts = Vec::new();
    // Compacted files are the authority for entries the kept log no longer holds, released or torn (Q-4401); with
    // every segment present an unreadable one is left to the log.
    // An unreadable sealed segment is a torn prefix (Q-7645): the compacted files must stand in for it.
    let torn = !skipped.is_empty();
    let below = torn || released::released_prefix(&*env.fs, dir, &store_id);
    let restored = match released::compacted_entries(&*env.fs, dir, store_id) {
        Ok((rows, damaged)) => {
            for (file, last, error) in damaged {
                damaged_lasts.push(last);
                latch.mark_damaged(file, error);
            }
            rows
        }
        Err(e) if below => return Err(e),
        Err(_) => Vec::new(),
    };
    if index.restore_below(restored.iter().cloned()) {
        decider.registry = index.registry().clone();
    }
    // Q-11597: the kept log alone cannot say which keys the released or torn prefix held.
    let compacted = if below {
        let bound = index.first().unwrap_or(super::super::derived::END);
        let compacted = released::compacted_latest(&*env.fs, dir, store_id, bound)?;
        let span = |id| super::super::history::span_of(index.registry(), id);
        decider.history.claim(&compacted.latest, span);
        Some(compacted)
    } else {
        None
    };
    released::refuse_unseeded(&*env.fs, dir, store_id, |s| {
        index.registry().get(s).is_some()
    })?;
    // Q-7770: only compacted files covering every position passed over hold every registry entry it held.
    if let Some(through) = passed_through
        && !released::covers(&*env.fs, dir, store_id, through)
    {
        return Err(
            unopened(env, dir, skipped).unwrap_or(OpenError::RegistryMissing {
                file: match skipped.last() {
                    Some(&(g, f)) => super::super::release_executor::segment_path(dir, g, f),
                    None => dir.join(kvik_log::store::LOG_DIR),
                },
                series: 0,
            }),
        );
    }
    if let Some(through) = passed_through {
        super::passed::note_passed(decider, env, dir, store_id, latch, through);
    }
    if released::skipped_unaccounted(&*env.fs, dir, store_id, &damaged_lasts, torn, |through| {
        index.registry_file(through, 0)
    }) {
        return Err(OpenError::RegistryMissing {
            file: dir.join(kvik_log::registry::REGISTRY_DIR),
            series: 0,
        });
    }
    Ok(super::super::deliver::Below {
        rows: restored,
        compacted,
        arrivals: Default::default(),
    })
}

/// The error of the first segment passed over that is there but may not be opened: no regular file (Q-13040) or shut to
/// this account (Q-13157).
fn unopened(env: &Env, dir: &Path, skipped: &[(u32, u64)]) -> Option<OpenError> {
    skipped.iter().find_map(|&(generation, file_id)| {
        let name = kvik_log::name::SegmentName {
            generation,
            file_id,
            sealed: true,
        };
        let path = dir.join(kvik_log::store::LOG_DIR).join(name.to_string());
        let source = env.fs.open(&path, kvik_log::fs::OpenMode::Read).err()?;
        use std::io::ErrorKind::{InvalidInput, PermissionDenied};
        matches!(source.kind(), InvalidInput | PermissionDenied)
            .then_some(OpenError::Io { path, source })
    })
}
