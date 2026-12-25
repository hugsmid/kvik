//! What a start from the log tells the series directory's fold of the released facts it did not read (`format.md`
//! A.18, Q-13609): no fact it folds can say what is live at or below their greatest `t`.

use std::collections::BTreeMap;
use std::path::Path;

use kvik_log::entries::Entry;
use kvik_log::writer::Position as LogPos;

use crate::durable::derived::{self, Hook, state::State};
use crate::durable::index::Index;
use crate::durable::loss::Latch;
use crate::durable::read::chunk_source::{Carried, ChunkSource};
use crate::durable::read::chunks::Chunks;
use crate::env::Env;

/// Marks each series with a fact below the first kept position unsure up to its greatest `t` there, before the fold
/// takes a batch. An index that cannot be read leaves the run without a series directory.
#[allow(clippy::too_many_arguments)]
pub(super) fn mark(
    hook: &Hook,
    env: &Env,
    dir: &Path,
    store_id: [u8; 16],
    index: &Index,
    restored: &crate::durable::deliver::Below,
    latch: &Latch,
    now: i64,
) {
    if restored.latest.is_none() || hook.fold.continued() || hook.fold.broken() {
        return;
    }
    let released = |p: LogPos| index.first().is_none_or(|first| p < first);
    let mut entries: Vec<(LogPos, &Entry)> = restored
        .rows
        .iter()
        .filter(|(p, _, _)| released(*p))
        .map(|(p, _, e)| (*p, e))
        .collect();
    entries.sort_by_key(|(p, _)| *p);
    hook.fold.seed_entries(entries);
    let Ok(chunks) = Chunks::try_read(&*env.fs, dir, &store_id, u64::MAX) else {
        return derived::passed_over(hook);
    };
    let mut source = ChunkSource {
        fs: &*env.fs,
        dir,
        store_id,
        chunks: &chunks,
        history: true,
        latch,
        blocks: 0,
        carried: &Carried::default(),
    };
    let mut states: BTreeMap<u32, State> = BTreeMap::new();
    for f in chunks.files() {
        if f.layout.fact_count == 0 || !released(f.range.0) {
            continue;
        }
        let Ok(newest) = source.newest(f, |first, _| released(first)) else {
            return derived::passed_over(hook);
        };
        for (id, t) in newest {
            states.entry(id).or_default().unread_to(t, now);
        }
    }
    hook.fold.below(states);
}
