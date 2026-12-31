//! The check's view of the catalogue through the manifest slot, taken without waiting (M-1).

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::desc::{FileRef, kind};

use super::{Item, Key, Look, Source};
use crate::durable::manifest::Slot;

/// The slot, set once the manifest writer has started.
#[derive(Clone, Default)]
pub(crate) struct SlotSource(pub(crate) Arc<OnceLock<Arc<Slot>>>);

impl SlotSource {
    fn with<T>(&self, f: impl FnOnce(&Catalogue) -> T) -> Option<T> {
        let d = self.0.get()?.drive().ok()?;
        Some(f(d.appender().catalogue()))
    }
}

/// 2.2 What is read: a local segment not released (Q-4341) or compacted file with a hash and no uncleared finding that says it is damaged.
fn readable(c: &Catalogue, f: FileRef) -> Option<Item> {
    let e = c.file(f)?;
    let d = &e.description;
    (e.is_live()
        && e.tier == Tier::Hot
        && matches!(d.kind, kind::LOG_SEGMENT | kind::COMPACTED)
        && !c.released().contains_key(&f)
        && d.hash != [0; 32])
        .then_some(Item {
            key: Key {
                kind: d.kind,
                generation: d.generation,
                file_id: d.file_id,
            },
            hash: d.hash,
        })
}

impl Source for SlotSource {
    fn live(&mut self) -> Option<Vec<Item>> {
        self.with(|c| {
            let mut out: Vec<Item> = c
                .live()
                .map(|e| e.description.file_ref())
                .filter(|f| !c.damaged_on_hot(*f))
                .filter_map(|f| readable(c, f))
                .collect();
            out.sort_by_key(|i| i.key);
            out
        })
    }

    fn look(&mut self, key: Key) -> Option<Look> {
        self.with(|c| {
            let f = FileRef {
                kind: key.kind,
                file_id: key.file_id,
            };
            // Q-10500: a finding about the copy in the bucket leaves the local file to be read.
            if c.damaged_on_hot(f) {
                return Look::Quarantined;
            }
            match readable(c, f) {
                Some(i) if i.key == key => Look::Live(i.hash),
                _ => Look::Gone,
            }
        })
    }

    fn named_segments(&mut self) -> Option<BTreeSet<(u32, u64)>> {
        self.with(|c| {
            c.files()
                .map(|e| &e.description)
                .filter(|d| d.kind == kind::LOG_SEGMENT)
                .map(|d| (d.generation, d.file_id))
                .collect()
        })
    }
}
