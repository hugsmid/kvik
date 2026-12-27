//! The series definitions a run or a rebuilt segment reads.

use std::collections::BTreeMap;
use std::path::Path;

use kvik_log::entries::{Definition, Entry};
use kvik_log::fs::Fs;

/// The definitions found, by series, and how far the registry file they come from reads.
#[derive(Debug, Default)]
pub(crate) struct Definitions {
    pub(crate) by_id: BTreeMap<u32, Definition>,
    /// The registry file's last position; `None` where it, or the compacted files needed beside it, did not read.
    pub(crate) through: Option<(u32, u64)>,
}

/// Definitions below `first` from the newest registry file (Q-4080): the last one met for each series. In a
/// restored generation the file holds its own generation's entries only (A.16, Q-9070), so the compacted files'
/// entries come first.
pub(crate) fn below(
    fs: &dyn Fs,
    dir: &Path,
    store_id: &[u8; 16],
    generation: u32,
    first: (u32, u64),
) -> Definitions {
    let file = kvik_log::registry::read_latest(fs, dir, store_id)
        .ok()
        .flatten()
        .map(|(_, f)| f);
    let mut through = file.as_ref().map(|f| (f.generation, f.through));
    let mut rows = BTreeMap::new();
    if !crate::durable::seed::registry_file_whole(generation) {
        match crate::durable::open::released::compacted_entries(fs, dir, *store_id) {
            Ok((found, _)) => {
                for (p, _, e) in found {
                    rows.insert((p.generation, p.sequence), e);
                }
            }
            Err(_) => through = None,
        }
    }
    if let Some(f) = file {
        for (seq, _, e) in f.entries {
            rows.insert((f.generation, seq), e);
        }
    }
    let mut by_id = BTreeMap::new();
    for (_, e) in rows.range(..first) {
        if let Entry::Definition(d) = e {
            by_id.insert(d.id, (**d).clone());
        }
    }
    Definitions { by_id, through }
}
