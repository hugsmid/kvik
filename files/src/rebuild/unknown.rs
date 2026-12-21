//! Q-9811: losses of unknown positions over released gap segments.

use std::collections::BTreeSet;

use kvik_log::manifest::{LossCause, LostRange};

use crate::catalogue::Catalogue;
use crate::desc::FileRef;
use crate::record::OUTCOME_RESTORED;

/// Q-9811: losses of unknown positions over each released, non-local segment whose publish left out more positions
/// than the losses, acknowledged ranges and `restated` ranges meeting it cover: one over each run of the segment's range
/// they leave uncovered (`spec.md` §7 Manifest step 3).
pub fn unknown_losses(
    old: &Catalogue,
    found: &BTreeSet<FileRef>,
    restated: &[LostRange],
) -> Vec<LostRange> {
    let mut out: Vec<LostRange> = Vec::new();
    for e in old.files() {
        let d = &e.description;
        let Some((first, last)) = d.range else {
            continue;
        };
        // `released()` holds only log segments (a `0x29` names no other kind).
        if !old.released().contains_key(&d.file_ref()) || found.contains(&d.file_ref()) {
            continue;
        }
        let Some(left_out) = old.left_out_of(d.generation, d.file_id) else {
            continue;
        };
        let mut met: Vec<(u64, u64)> = old
            .losses()
            .filter_map(|v| v.log.as_ref().map(|v| (v.first, v.last)))
            .chain(restated.iter().map(|r| (r.first, r.last)))
            .chain(
                old.closings()
                    .filter(|(_, c)| c.outcome != OUTCOME_RESTORED)
                    .map(|(_, c)| (c.first, c.last)),
            )
            .filter(|&(a, b)| a <= last && first <= b)
            .map(|(a, b)| (a.max(first).1, b.min(last).1))
            .collect();
        met.sort_unstable();
        let mut runs: Vec<(u64, u64)> = Vec::new();
        let mut covered = 0u64;
        let mut next = first.1;
        for (a, b) in met {
            if a > next {
                runs.push((next, a - 1));
            }
            if b >= next {
                covered += b - a.max(next) + 1;
                next = b + 1;
            }
        }
        // Q-9750: `left_out` is below the span, so a shortfall always leaves a run uncovered.
        if covered >= left_out {
            continue;
        }
        if next <= last.1 {
            runs.push((next, last.1));
        }
        out.extend(runs.into_iter().map(|(a, b)| LostRange {
            positions: None,
            identity: (first.0, a),
            first: (first.0, a),
            last: (first.0, b),
            file_id: d.file_id,
            offset: 0,
            length: 0,
            cause: LossCause::Unknown,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
        }));
    }
    out
}
