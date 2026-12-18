//! The facts of losses the start passed over that live compacted files still serve (Q-10445, Q-10446).

use super::*;

/// Q-10446: the start built the decisions from the log alone, so the facts of a loss it passed over that a live
/// compacted file holds are noted too: a replay of one is a duplicate (Q-10445).
pub(super) fn note_served(
    decider: &mut crate::durable::ingest::Decider,
    env: &Env,
    dir: &Path,
    store_id: [u8; 16],
    latch: &Arc<Latch>,
    recorded: &[kvik_log::manifest::LostRange],
) {
    let found = latch.found();
    let lost = found
        .iter()
        .filter(|l| l.kind == LossKind::DataLost)
        .filter_map(|l| Some((index::log_pos(l.first?), index::log_pos(l.last?))));
    let at = |(generation, sequence)| kvik_log::writer::Position {
        generation,
        sequence,
    };
    let ranges: Vec<_> = lost
        .chain(recorded.iter().map(|r| (at(r.first), at(r.last))))
        .collect();
    if ranges.is_empty() {
        return;
    }
    let chunks =
        keys::chunks::ChunkFacts::new(env.fs.clone(), dir.to_path_buf(), store_id, latch.clone());
    let ids: Vec<u32> = decider.registry.iter().map(|s| s.def.id).collect();
    let mut facts = std::collections::BTreeMap::new();
    for (a, b) in ranges {
        for f in chunks.in_positions(&ids, a, b).unwrap_or_default() {
            facts.insert(f.position, f.row);
        }
    }
    for row in facts.into_values() {
        let span = crate::durable::history::span_of(&decider.registry, row.series_id);
        decider.note_kept(&row, || span);
    }
}
