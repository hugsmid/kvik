//! A sealed segment whose only damage is what recorded losses name (end-hold design §2.3 C-1, C-2).

use kvik_files::catalogue::Catalogue;
use kvik_files::corruption::Corruption;
use kvik_files::desc::{FileRef, kind};
use kvik_log::scan::InvalidRegion;
use sha2::{Digest, Sha256};

use super::super::loss::Regions;
use super::Cause;

const NOT_WHOLE: Cause = Cause::Unreadable("not sealed whole");
const COUNTS: Cause = Cause::Unreadable("counts disagree with its seal");
pub(crate) const DAMAGED: Cause = Cause::Unreadable("a finding says it is damaged");
const NOT_DESCRIBED: Cause = Cause::Unreadable("not the file the catalogue describes");

/// The recorded log-scoped losses naming one segment: their bytes and, in its generation, their sequences.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Gaps {
    bytes: Regions,
    positions: Vec<(u64, u64)>,
    /// J-1 (self-repair A2.4, Q-10913): an uncleared finding says the hot file itself is damaged.
    damaged: bool,
    /// J-2 (Q-10938): the catalogue's hash for it, where a recorded loss names it by file or any finding names it,
    /// cleared or not; between a rebuild's rename and its record the file is not the one described.
    hash: Option<[u8; 32]>,
}

impl Gaps {
    /// The losses of `c` whose log-scoped records name segment `file_id` of `generation`.
    pub(crate) fn of(c: &Catalogue, generation: u32, file_id: u64) -> Gaps {
        let mut g = Gaps::default();
        let mut by_file = false;
        for l in c.losses() {
            let Some(r) = &l.log else { continue };
            let mut named = false;
            for &(f, offset, length) in l.log_spans.iter().filter(|s| s.0 == file_id) {
                g.bytes.insert(f, offset, offset.saturating_add(length));
                named = true;
            }
            by_file |= named;
            if !named || r.first.0 > generation || r.last.0 < generation {
                continue;
            }
            let a = if r.first.0 < generation { 0 } else { r.first.1 };
            let z = if r.last.0 > generation {
                u64::MAX
            } else {
                r.last.1
            };
            g.positions.push((a, z));
        }
        let f = FileRef {
            kind: kind::LOG_SEGMENT,
            file_id,
        };
        g.damaged = c.damaged_on_hot(f);
        if by_file
            || c.findings()
                .any(|x| matches!(x, Corruption::File { file, .. } if file == f))
        {
            g.hash = c
                .file(f)
                .filter(|e| e.description.generation == generation)
                .map(|e| e.description.hash);
        }
        g
    }

    /// Whether one recorded range holds sequences `lo..=hi` and the recorded bytes hold `start..end` of `file_id`:
    /// what [`Gaps::admit`] asks of a region (self-repair A2.3 item 7).
    pub(crate) fn holds(&self, file_id: u64, start: u64, end: u64, lo: u64, hi: u64) -> bool {
        self.bytes.covers(file_id, start, end)
            && self.positions.iter().any(|&(a, z)| a <= lo && hi <= z)
    }

    /// Whether the recorded bytes hold `start..end` of `file_id`.
    pub(crate) fn holds_bytes(&self, file_id: u64, start: u64, end: u64) -> bool {
        self.bytes.covers(file_id, start, end)
    }

    /// The same losses over a file of `hash`, not described yet.
    pub(crate) fn of_file(self, hash: [u8; 32]) -> Gaps {
        Gaps {
            hash: Some(hash),
            ..self
        }
    }

    #[cfg(test)]
    pub(crate) fn expecting(hash: [u8; 32]) -> Gaps {
        Gaps {
            hash: Some(hash),
            ..Gaps::default()
        }
    }

    /// J-1: whether the planner must not take the segment.
    pub(crate) fn damaged(&self) -> bool {
        self.damaged
    }

    /// J-2 over `bytes`, the buffer the run decodes and never a second read, or a rename could fall between them.
    pub(crate) fn check_hash(&self, bytes: &[u8]) -> Result<(), Cause> {
        match self.hash {
            Some(h) if <[u8; 32]>::from(Sha256::digest(bytes)) != h => Err(NOT_DESCRIBED),
            _ => Ok(()),
        }
    }

    /// Each log-segment input's losses in `c`, the input of generation `generations[i]` being `inputs[i]`.
    pub(crate) fn of_inputs(
        c: &Catalogue,
        inputs: &[kvik_files::desc::FileRef],
        generations: &[u32],
    ) -> Vec<(u64, Gaps)> {
        inputs
            .iter()
            .zip(generations)
            .filter(|(i, _)| i.kind == kvik_files::desc::kind::LOG_SEGMENT)
            .map(|(i, g)| (i.file_id, Gaps::of(c, *g, i.file_id)))
            .collect()
    }

    /// C-1 and C-2: the positions `regions` leave out of a seal over `first..=last` with `entry_count` positions.
    pub(crate) fn admit(
        &self,
        file_id: u64,
        regions: &[InvalidRegion],
        (first, last, entry_count): (u64, u64, u64),
    ) -> Result<u64, Cause> {
        if regions.is_empty() {
            return Ok(0);
        }
        let mut sum = 0u64;
        for r in regions {
            if !self.bytes.covers(file_id, r.start, r.end) {
                return Err(NOT_WHOLE);
            }
            let lo = match r.last_sequence_before {
                Some(s) => s.checked_add(1).ok_or(NOT_WHOLE)?,
                None => first,
            };
            let hi = match r.first_sequence_after {
                // A region before sequence 0 leaves no position out.
                Some(0) => continue,
                Some(s) => s - 1,
                None => last,
            };
            if lo > hi {
                continue;
            }
            if !self.positions.iter().any(|&(a, z)| a <= lo && hi <= z) {
                return Err(NOT_WHOLE);
            }
            let width = (hi - lo).checked_add(1).ok_or(COUNTS)?;
            sum = sum.checked_add(width).ok_or(COUNTS)?;
        }
        let span = last.checked_sub(first).and_then(|d| d.checked_add(1));
        match span.and_then(|s| s.checked_sub(entry_count)) {
            Some(left) if left == sum => Ok(sum),
            _ => Err(COUNTS),
        }
    }
}

#[cfg(test)]
#[path = "gap_tests.rs"]
mod tests;
