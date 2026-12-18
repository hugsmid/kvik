//! A sealed segment whose only damage is what recorded losses name (end-hold design §2.3 C-1, C-2).

use kvik_files::catalogue::Catalogue;
use kvik_log::scan::InvalidRegion;

use super::super::loss::Regions;
use super::Cause;

const NOT_WHOLE: Cause = Cause::Unreadable("not sealed whole");
const COUNTS: Cause = Cause::Unreadable("counts disagree with its seal");

/// The recorded log-scoped losses naming one segment: their bytes and, in its generation, their sequences.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Gaps {
    bytes: Regions,
    positions: Vec<(u64, u64)>,
}

impl Gaps {
    /// The losses of `c` whose log-scoped records name segment `file_id` of `generation`.
    pub(crate) fn of(c: &Catalogue, generation: u32, file_id: u64) -> Gaps {
        let mut g = Gaps::default();
        for l in c.losses() {
            let Some(r) = &l.log else { continue };
            let mut named = false;
            for &(f, offset, length) in l.log_spans.iter().filter(|s| s.0 == file_id) {
                g.bytes.insert(f, offset, offset.saturating_add(length));
                named = true;
            }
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
        g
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
