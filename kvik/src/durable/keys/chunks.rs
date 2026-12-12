//! Key history over compacted files (chunk track design §6.2 C3d): the positions at or below C(g) read from the
//! live compacted files, beside the log body for the rest. A file that cannot be read makes the keys it may hold
//! unreadable, never absent.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use kvik_log::fs::Fs;
use kvik_log::reader::FoundFact;
use kvik_log::writer::Position as LogPos;

use super::{Found, LocalFacts};
use crate::durable::history::Key;
use crate::durable::loss::Latch;
use crate::durable::read::chunk_source::{Carried, ChunkSource};
use crate::durable::read::chunks::{Chunks, linear};
use crate::durable::read::source::{Pass, Read, Source};

/// The facts the live compacted files hold, read afresh from the manifest on each lookup.
pub(crate) struct ChunkFacts {
    fs: Arc<dyn Fs>,
    dir: PathBuf,
    store_id: [u8; 16],
    latch: Arc<Latch>,
    carried: Carried,
}

impl std::fmt::Debug for ChunkFacts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkFacts")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

const TOP: LogPos = LogPos {
    generation: u32::MAX,
    sequence: u64::MAX,
};

impl ChunkFacts {
    pub(crate) fn new(
        fs: Arc<dyn Fs>,
        dir: PathBuf,
        store_id: [u8; 16],
        latch: Arc<Latch>,
    ) -> Self {
        Self {
            fs,
            dir,
            store_id,
            latch,
            carried: Carried::default(),
        }
    }

    /// `None` when the manifest exists and cannot be read: every key it may hold is unreadable (Q-4441).
    fn chunks(&self) -> Option<Chunks> {
        Chunks::try_read(&*self.fs, &self.dir, &self.store_id, u64::MAX).ok()
    }

    fn read(&self, chunks: &Chunks, series: u32, from: i64, to: i64) -> Option<Vec<FoundFact>> {
        if chunks.files().is_empty() {
            return Some(Vec::new());
        }
        let mut source = ChunkSource {
            fs: &*self.fs,
            dir: &self.dir,
            store_id: self.store_id,
            chunks,
            history: true,
            latch: &self.latch,
            blocks: 0,
            carried: &self.carried,
        };
        let pass = Pass {
            series: &[series],
            from,
            to,
            above: None,
            upto: TOP,
            revisions: true,
        };
        match source.read(&pass, u64::MAX, 0) {
            Ok(Read::Rows(rows)) => Some(
                rows.into_iter()
                    .map(|s| FoundFact {
                        position: s.position,
                        received_at: s.received_at,
                        row: s.row,
                    })
                    .collect(),
            ),
            _ => None,
        }
    }
}

impl LocalFacts for ChunkFacts {
    fn at(&mut self, keys: &[Key]) -> Found {
        let mut out = Found::default();
        let Some(chunks) = self.chunks() else {
            out.unreadable.extend(keys.iter().copied());
            return out;
        };
        for &k in keys {
            match self.read(&chunks, k.0, k.1, k.1) {
                Some(fs) if fs.is_empty() => {}
                Some(fs) => {
                    out.facts.insert(k, fs);
                }
                None => {
                    out.unreadable.insert(k);
                }
            }
        }
        out
    }

    fn read_between(&mut self, series: u32, from: i64, to: i64) -> (Vec<FoundFact>, bool) {
        match self.chunks().and_then(|c| self.read(&c, series, from, to)) {
            Some(fs) => (fs, true),
            None => (Vec::new(), false),
        }
    }
}

/// The log body and the chunk body as one: facts by position, each once; unreadable in either is unreadable.
#[derive(Debug)]
pub(crate) struct Layered {
    pub(crate) log: Box<dyn LocalFacts>,
    pub(crate) chunks: ChunkFacts,
}

pub(crate) fn union(a: Vec<FoundFact>, b: Vec<FoundFact>) -> Vec<FoundFact> {
    let mut by: BTreeMap<u128, FoundFact> = BTreeMap::new();
    for f in a.into_iter().chain(b) {
        by.entry(linear(f.position)).or_insert(f);
    }
    by.into_values().collect()
}

/// The log body's answer and the chunk body's as one.
pub(crate) fn merge(mut log: Found, chunks: Found) -> Found {
    log.unreadable.extend(chunks.unreadable);
    for (k, fs) in chunks.facts {
        let mine = log.facts.remove(&k).unwrap_or_default();
        log.facts.insert(k, union(mine, fs));
    }
    log
}

impl LocalFacts for Layered {
    fn at(&mut self, keys: &[Key]) -> Found {
        let log = self.log.at(keys);
        merge(log, self.chunks.at(keys))
    }

    fn read_between(&mut self, series: u32, from: i64, to: i64) -> (Vec<FoundFact>, bool) {
        let (a, ca) = self.log.read_between(series, from, to);
        let (b, cb) = self.chunks.read_between(series, from, to);
        (union(a, b), ca && cb)
    }

    #[cfg(test)]
    fn kept_bytes(&self) -> usize {
        self.log.kept_bytes()
    }
}
