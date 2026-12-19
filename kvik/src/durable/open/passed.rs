//! The facts of a prefix an unseeded start passed over, read from the compacted files (Q-11922).

use super::*;
use crate::durable::keys::LocalFacts;

/// Notes every fact the live compacted files hold at or below `through` in the duplicate rule's state: the start
/// read the log only past it, so a replay of one of them is otherwise recorded again. A series the files cannot be
/// read for leaves what the log shows forgotten, so the slow path decides.
pub(super) fn note_passed(
    decider: &mut crate::durable::ingest::Decider,
    env: &Env,
    dir: &Path,
    store_id: [u8; 16],
    latch: &Arc<Latch>,
    through: kvik_log::writer::Position,
) {
    let mut chunks =
        keys::chunks::ChunkFacts::new(env.fs.clone(), dir.to_path_buf(), store_id, latch.clone());
    let ids: Vec<u32> = decider.registry.iter().map(|s| s.def.id).collect();
    let mut facts = Vec::new();
    for id in ids {
        match chunks.between(id, i64::MIN, i64::MAX) {
            Some(found) => facts.extend(found.into_iter().filter(|f| f.position <= through)),
            None => {
                decider.history.forget_shown();
                return;
            }
        }
    }
    facts.sort_by_key(|f| f.position);
    for f in facts {
        let span = crate::durable::history::span_of(&decider.registry, f.row.series_id);
        decider.note_kept(&f.row, || span);
    }
}
