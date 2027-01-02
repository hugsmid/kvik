//! What a checkpoint writes of each series.

use std::collections::BTreeSet;

use kvik_model::summary::Params;
use kvik_tree::Level;
use kvik_tree::set::{QUARTER, cover_levels};
use kvik_tree::write::folded_levels;

use super::Key;
use crate::durable::read::view::View;
use crate::durable::windows;

/// The levels a series stores among the folded ones (spec §5.1 density rule, §5.4 for interval series).
pub(super) fn stored(p: &Params, levels: &[Level]) -> Vec<Level> {
    folded_levels(levels)
        .into_iter()
        .filter(|l| match l.width {
            w if w == kvik_tree::MINUTE => p.stores(0),
            w if w == QUARTER => p.stores(1),
            _ => false,
        })
        .collect()
}

/// A series a checkpoint writes: its dirty quarter-hours, the levels it stores, and whether one is the finest cover
/// level (its roll-ups are then recomputed).
pub(super) struct Writes {
    pub(super) id: u32,
    pub(super) quarters: Vec<i64>,
    pub(super) levels: Vec<Level>,
    pub(super) base: bool,
}

/// The series of `keys` that store a level and are not in `skip`, in ascending id.
pub(super) fn writes(
    v: &View,
    keys: &[Key],
    skip: &BTreeSet<u64>,
    levels: &[Level],
) -> Vec<Writes> {
    let registry = v.latest().registry();
    let finest = cover_levels(levels).last().map(|l| l.id);
    let mut out = Vec::new();
    for group in keys.chunk_by(|a, b| a.0 == b.0) {
        let id = group[0].0;
        let Some(series) = registry.get(id) else {
            continue;
        };
        let stores = stored(&windows::params(&series.def), levels);
        if stores.is_empty() || skip.contains(&u64::from(id)) {
            continue;
        }
        out.push(Writes {
            id,
            quarters: group.iter().map(|k| k.1).collect(),
            base: stores.iter().any(|l| Some(l.id) == finest),
            levels: stores,
        });
    }
    out
}
