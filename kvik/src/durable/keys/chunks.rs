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
use crate::durable::read::chunk_source::{Carried, ChunkSource, parts_of};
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
        self.read_in(chunks, series, (from, to), (None, TOP))
    }

    /// The facts with `t` in `from..=to` at the positions above `above` up to `upto`.
    fn read_in(
        &self,
        chunks: &Chunks,
        series: u32,
        (from, to): (i64, i64),
        (above, upto): (Option<LogPos>, LogPos),
    ) -> Option<Vec<FoundFact>> {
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
            above,
            upto,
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

    /// The facts of `series` the live compacted files hold at positions `first..=last`, in position order; `None` when
    /// a file that may hold one could not be read.
    pub(crate) fn in_positions(
        &self,
        series: &[u32],
        first: LogPos,
        last: LogPos,
    ) -> Option<Vec<FoundFact>> {
        let chunks = self.chunks()?;
        if chunks.files().is_empty() || series.is_empty() {
            return Some(Vec::new());
        }
        let above = match (first.generation, first.sequence.checked_sub(1)) {
            (generation, Some(sequence)) => Some(LogPos {
                generation,
                sequence,
            }),
            (0, None) => None,
            (generation, None) => Some(LogPos {
                generation: generation - 1,
                sequence: u64::MAX,
            }),
        };
        let mut source = ChunkSource {
            fs: &*self.fs,
            dir: &self.dir,
            store_id: self.store_id,
            chunks: &chunks,
            history: true,
            latch: &self.latch,
            blocks: 0,
            carried: &self.carried,
        };
        let pass = Pass {
            series,
            from: i64::MIN,
            to: i64::MAX,
            above,
            upto: last,
            revisions: true,
        };
        let Ok(Read::Rows(rows)) = source.read(&pass, u64::MAX, 0) else {
            return None;
        };
        let mut facts: Vec<FoundFact> = rows
            .into_iter()
            .map(|s| FoundFact {
                position: s.position,
                received_at: s.received_at,
                row: s.row,
            })
            .collect();
        facts.sort_by_key(|f| f.position);
        Some(facts)
    }

    /// The receive time of the last fact of `series` at or below `through` that no earlier fact of its key outranks
    /// (`spec.md` §4 Outranked facts); `None` with none, or when a file that may hold it cannot be read.
    pub(crate) fn last_arrival(&self, series: u32, through: LogPos) -> Option<i64> {
        let chunks = self.chunks()?;
        let mut parts = parts_of(
            &*self.fs,
            &self.dir,
            self.store_id,
            &chunks,
            series,
            through,
        )
        .ok()?;
        parts.sort_unstable_by_key(|(last, _)| std::cmp::Reverse(*last));
        let mut found: Option<(LogPos, i64)> = None;
        'parts: for (last, (from, to)) in parts {
            let top = last.min(through);
            if found.is_some_and(|(p, _)| p >= top) {
                break;
            }
            // Read back by position: the part's last fact, seldom outranked, is all that most series need.
            let (mut back, mut looked) = (1, None);
            loop {
                let above = top
                    .sequence
                    .checked_sub(back)
                    .map(|sequence| LogPos { sequence, ..top });
                let mut rows = self.read_in(&chunks, series, (from, to), (above, top))?;
                rows.sort_unstable_by_key(|f| std::cmp::Reverse(f.position));
                for f in rows {
                    if looked.is_some_and(|p| f.position >= p) {
                        continue;
                    }
                    if found.is_some_and(|(p, _)| p >= f.position) {
                        continue 'parts;
                    }
                    if !self.outranked(&chunks, series, &f)? {
                        found = Some((f.position, f.received_at));
                        continue 'parts;
                    }
                    looked = Some(f.position);
                }
                if above.is_none() {
                    break;
                }
                back = back.saturating_mul(16);
            }
        }
        found.map(|(_, received_at)| received_at)
    }

    /// Whether an earlier fact of the key of `f` outranks it.
    fn outranked(&self, chunks: &Chunks, series: u32, f: &FoundFact) -> Option<bool> {
        let Some(c) = f.row.changed_at else {
            return Some(false);
        };
        let key = self.read(chunks, series, f.row.t, f.row.t)?;
        Some(
            key.iter()
                .any(|g| g.position < f.position && g.row.changed_at > Some(c)),
        )
    }

    /// [`LocalFacts::at`] without a mutable borrow.
    pub(crate) fn found(&self, keys: &[Key]) -> Found {
        self.at_on(self.chunks().as_ref(), keys)
    }

    fn at_on(&self, chunks: Option<&Chunks>, keys: &[Key]) -> Found {
        let mut out = Found::default();
        let Some(chunks) = chunks else {
            out.unreadable.extend(keys.iter().copied());
            return out;
        };
        for &k in keys {
            match self.read(chunks, k.0, k.1, k.1) {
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

    fn read_between_on(
        &self,
        chunks: Option<&Chunks>,
        series: u32,
        from: i64,
        to: i64,
    ) -> (Vec<FoundFact>, bool) {
        match chunks.and_then(|c| self.read(c, series, from, to)) {
            Some(fs) => (fs, true),
            None => (Vec::new(), false),
        }
    }
}

impl LocalFacts for ChunkFacts {
    fn at(&mut self, keys: &[Key]) -> Found {
        self.found(keys)
    }

    fn read_between(&mut self, series: u32, from: i64, to: i64) -> (Vec<FoundFact>, bool) {
        self.read_between_on(self.chunks().as_ref(), series, from, to)
    }
}

/// `keys` in the log body and the chunk body as one, both at one view of the compacted files: the log is read above
/// C(g) only, so log damage a live file serves leaves no key unreadable (Q-10447).
pub(crate) fn layered_at(log: &mut dyn LocalFacts, chunks: &ChunkFacts, keys: &[Key]) -> Found {
    let view = chunks.chunks();
    let log = match &view {
        Some(c) => log.at_above(keys, c),
        None => log.at(keys),
    };
    merge(log, chunks.at_on(view.as_ref(), keys))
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
        layered_at(&mut *self.log, &self.chunks, keys)
    }

    fn read_between(&mut self, series: u32, from: i64, to: i64) -> (Vec<FoundFact>, bool) {
        let view = self.chunks.chunks();
        let (a, ca) = match &view {
            Some(c) => self.log.read_between_above(series, from, to, c),
            None => self.log.read_between(series, from, to),
        };
        let (b, cb) = self.chunks.read_between_on(view.as_ref(), series, from, to);
        (union(a, b), ca && cb)
    }

    #[cfg(test)]
    fn kept_bytes(&self) -> usize {
        self.log.kept_bytes()
    }
}
