//! The node version (design 7.1b A1.2, Q-2060): a pair that changes whenever a node's bytes change.

use kvik_log::writer::Position;

use super::{Seen, Tile};
use crate::part::Entry;
use crate::root::Root;

/// A node version, ordered by `floor` then `as_of`. Within one generation and reset stamp, equal versions of a key
/// mean equal bytes; `as_of` alone is what a rebuild reproduces, as the floor counts this tree's own discards.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    /// The higher of the root's global floor and the series' floor `seq`.
    pub floor: u64,
    /// The highest position among the span's current facts.
    pub as_of: Position,
}

/// The floor every version of `series` under `root` carries.
pub fn floor_of(root: &Root, series: u64) -> u64 {
    let own = root
        .floors
        .binary_search_by_key(&series, |f| f.series)
        .map_or(0, |i| root.floors[i].seq);
    root.floor.max(own)
}

/// The version of the entry `e` of `series` under `root`.
pub fn version(root: &Root, series: u64, e: &Entry) -> Version {
    Version {
        floor: floor_of(root, series),
        as_of: e.as_of,
    }
}

/// The version of a cover: the highest `as_of` of its node tiles under the series' floor. Fact tiles carry no
/// version; a reader that takes facts versions them itself.
pub fn version_of<S: AsRef<Seen>>(root: &Root, series: u64, tiles: &[Tile<'_, S>]) -> Version {
    let as_of = tiles
        .iter()
        .filter_map(|t| match t {
            Tile::Node { seen: Some(s), .. } => Some(s.as_ref().as_of),
            _ => None,
        })
        .max()
        .unwrap_or_default();
    Version {
        floor: floor_of(root, series),
        as_of,
    }
}

impl AsRef<Seen> for Seen {
    fn as_ref(&self) -> &Seen {
        self
    }
}
