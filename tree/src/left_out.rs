//! What the nodes of a tree root leave out of the log (`format-tree.md` T.12 Losses): the positions lost, in one
//! canonical form whatever records or finds name them, and the four bytes a root holds of it.

use kvik_log::crc::crc32c;
use kvik_log::manifest::LostRange;
use kvik_log::writer::Position;

/// Set in every hash of a set that is not empty, and in no count an older build wrote (Q-13858).
const HASHED: u32 = 1 << 31;
const SPAN: u8 = 1;
const FILE: u8 = 2;

fn number(p: Position) -> u128 {
    u128::from(p.generation) << 64 | u128::from(p.sequence)
}

fn position(n: u128) -> Position {
    Position {
        generation: (n >> 64) as u32,
        sequence: n as u64,
    }
}

/// A set of positions: ordered spans, both ends inclusive, that neither overlap nor touch, so equal sets are equal values.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spans(Vec<(u128, u128)>);

impl Spans {
    /// The spans that reach `first..=last`.
    fn over(&self, first: u128, last: u128) -> std::ops::Range<usize> {
        let lo = self.0.partition_point(|s| s.1 < first);
        lo..self.0.partition_point(|s| s.0 <= last).max(lo)
    }

    /// Adds `first..=last`, nothing if `last` is below `first`. Whether it changed the set.
    pub fn add(&mut self, first: Position, last: Position) -> bool {
        let (a, z) = (number(first), number(last));
        if z < a
            || self
                .over(a, z)
                .any(|i| self.0[i].0 <= a && z <= self.0[i].1)
        {
            return false;
        }
        // The highest number is below 2^96.
        let touched = self.over(a.saturating_sub(1), z + 1);
        let met = &self.0[touched.clone()];
        let a = met.first().map_or(a, |s| s.0.min(a));
        let z = met.last().map_or(z, |s| s.1.max(z));
        self.0.splice(touched, [(a, z)]);
        true
    }

    /// Takes `first..=last` away. Whether it changed the set.
    pub fn remove(&mut self, first: Position, last: Position) -> bool {
        let (a, z) = (number(first), number(last));
        let met = if z < a { 0..0 } else { self.over(a, z) };
        if met.is_empty() {
            return false;
        }
        let (low, high) = (self.0[met.start].0, self.0[met.end - 1].1);
        let below = (low < a).then(|| (low, a - 1));
        let above = (z < high).then(|| (z + 1, high));
        self.0.splice(met, below.into_iter().chain(above));
        true
    }

    /// Whether the set holds a position of `first..=last`.
    pub fn reaches(&self, first: Position, last: Position) -> bool {
        self.end_over(first, last).is_some()
    }

    /// The last position of the highest span that reaches `first..=last`.
    pub fn end_over(&self, first: Position, last: Position) -> Option<Position> {
        let met = self.over(number(first), number(last));
        (first <= last && !met.is_empty()).then(|| position(self.0[met.end - 1].1))
    }

    /// Whether the set is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The first and last position of each span, ascending.
    pub fn iter(&self) -> impl Iterator<Item = (Position, Position)> + '_ {
        self.0.iter().map(|&(a, z)| (position(a), position(z)))
    }
}

/// A file-scoped record, as the hash takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct File {
    first: Position,
    last: Position,
    file_id: u64,
    positions: u64,
}

/// What the nodes leave out: positions of the log, and the records of compacted files, which nothing read from the log
/// takes back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeftOut {
    log: Spans,
    /// Ascending, each once.
    files: Vec<File>,
}

impl LeftOut {
    /// The ranges of the manifest `recorded` and the losses `found`, less the positions read `whole`.
    pub fn new(
        recorded: &[LostRange],
        found: impl IntoIterator<Item = (Position, Position)>,
        whole: &Spans,
    ) -> Self {
        let at = |(generation, sequence)| Position {
            generation,
            sequence,
        };
        let mut out = LeftOut::default();
        for r in recorded {
            let (first, last) = (at(r.first), at(r.last));
            match r.positions {
                None => {
                    out.log.add(first, last);
                }
                Some(positions) => out.files.push(File {
                    first,
                    last,
                    file_id: r.file_id,
                    positions,
                }),
            }
        }
        out.files.sort_unstable();
        out.files.dedup();
        for (first, last) in found {
            out.log.add(first, last);
        }
        for (first, last) in whole.iter() {
            out.log.remove(first, last);
        }
        out
    }

    /// The positions of the log.
    pub fn log(&self) -> &Spans {
        &self.log
    }

    /// The root's `lost` at checkpoint `k`: 0 when nothing at or below `k` is left out, else a hash of it, never 0
    /// and never a count as an older build wrote one.
    pub fn hash_at(&self, k: Position) -> u32 {
        let mut b = Vec::new();
        let put = |b: &mut Vec<u8>, p: Position| {
            b.extend_from_slice(&p.generation.to_le_bytes());
            b.extend_from_slice(&p.sequence.to_le_bytes());
        };
        for (first, last) in self.log.iter().take_while(|s| s.0 <= k) {
            b.push(SPAN);
            put(&mut b, first);
            put(&mut b, last.min(k));
        }
        for f in self.files.iter().take_while(|f| f.first <= k) {
            b.push(FILE);
            put(&mut b, f.first);
            put(&mut b, f.last);
            b.extend_from_slice(&f.file_id.to_le_bytes());
            b.extend_from_slice(&f.positions.to_le_bytes());
        }
        if b.is_empty() { 0 } else { crc32c(&b) | HASHED }
    }
}

#[cfg(test)]
mod tests;
