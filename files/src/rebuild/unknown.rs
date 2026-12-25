//! Losses a rebuild states again with no scan to find them: over released gap segments (Q-9811), over withdrawn
//! segments (Q-13009) and those only an acknowledgement still names (Q-9810).

use std::collections::{BTreeMap, BTreeSet};

use kvik_log::manifest::{LossCause, LostRange, RecordPosition};

use super::FoundLoss;
use crate::catalogue::Catalogue;
use crate::desc::{FileDescription, FileRef, kind};
use crate::record::{Body, OUTCOME_RESTORED, Record};
use crate::withdrawn::SegmentWithdrawn;

/// A loss of `first..=last` in segment `file_id` with nothing else known.
fn bare(
    identity: RecordPosition,
    first: RecordPosition,
    last: RecordPosition,
    file_id: u64,
) -> LostRange {
    LostRange {
        positions: None,
        identity,
        first,
        last,
        file_id,
        offset: 0,
        length: 0,
        cause: LossCause::Unknown,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    }
}

/// The segments, no longer local, whose acknowledged losses [`restate_acknowledged`] states again.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Segments {
    Released,
    Withdrawn,
}

/// Q-9810: an acknowledged log-scoped loss whose segment was released or withdrawn survives only in its valid `0x24`;
/// it is restated from there, acknowledged, with no byte span. An outcome-1 entry's positions hold their facts again:
/// nothing is restated from it (Q-11741).
pub(super) fn restate_acknowledged(
    old: &Catalogue,
    valid: &[&Record],
    found: &BTreeSet<FileRef>,
    of: Segments,
    restated: &mut Vec<LostRange>,
) {
    let described = descriptions(valid);
    let gone = |f: &FileRef| match of {
        Segments::Released => old.released().contains_key(f) && !found.contains(f),
        Segments::Withdrawn => old.is_withdrawn(*f),
    };
    for (identity, c) in old
        .closings()
        .filter(|(_, c)| c.outcome != OUTCOME_RESTORED)
    {
        let (first, last) = (c.first, c.last);
        let covered = |a: RecordPosition, b: RecordPosition| a <= first && last <= b;
        if old
            .losses()
            .filter_map(|v| v.log.as_ref())
            .any(|v| covered(v.first, v.last))
            || restated.iter().any(|r| covered(r.first, r.last))
        {
            continue;
        }
        // Q-10937: by the loss's file, which held both ends under some description a valid record gave it; a rebuild
        // in place may since have cut them off its range.
        let Some(segment) = old.files().map(|e| e.description.file_ref()).find(|f| {
            f.kind == kind::LOG_SEGMENT
                && gone(f)
                && described
                    .get(f)
                    .is_some_and(|ds| ds.iter().any(|d| d.holds(first) && d.holds(last)))
        }) else {
            continue;
        };
        // Q-9831, Q-9870: where a valid record of the identity is in the catalogue, this one widens it and repeats its
        // cause.
        let widened = old.loss(identity).and_then(|v| v.log.as_ref());
        restated.push(LostRange {
            extends: widened.is_some(),
            cause: widened.map_or(LossCause::Unknown, |v| v.cause),
            ..bare(identity, first, last, segment.file_id)
        });
    }
}

/// Every description a valid record gives each file.
fn descriptions(valid: &[&Record]) -> BTreeMap<FileRef, Vec<FileDescription>> {
    let mut described: BTreeMap<FileRef, Vec<FileDescription>> = BTreeMap::new();
    for r in valid {
        let listed = match &r.body {
            Body::Sealed(s) => s.clone(),
            Body::Publish(p) => p.published.clone(),
            Body::Acknowledgement(a) => a.restated.iter().map(|r| r.description.clone()).collect(),
            b => match SegmentWithdrawn::from_body(b) {
                Some(Ok(w)) => vec![w.file],
                _ => Vec::new(),
            },
        };
        for d in listed {
            described.entry(d.file_ref()).or_default().push(d);
        }
    }
    described
}

/// Whether the scan's `l` meets a withdrawn segment and recorded losses, those `restated` included, hold all of it: the
/// scan sees one gap where several losses may stand.
pub(super) fn held_over_withdrawn(old: &Catalogue, l: &FoundLoss, restated: &[LostRange]) -> bool {
    old.files().any(|e| {
        e.withdrawn.is_some()
            && e.description
                .range
                .is_some_and(|(a, b)| a <= l.last && l.first <= b)
    }) && old.not_recorded_lost(l.first, l.last, restated).is_empty()
}

/// One loss over each run of a withdrawn segment's range that neither a recorded loss nor one `restated` holds, so that
/// no position of it reads as no data.
pub(super) fn withdrawn_losses(old: &Catalogue, restated: &[LostRange]) -> Vec<LostRange> {
    old.files()
        .filter(|e| e.withdrawn.is_some())
        .filter_map(|e| Some((e.description.file_id, e.description.range?)))
        .flat_map(|(file_id, (first, last))| {
            old.not_recorded_lost(first, last, restated)
                .into_iter()
                .map(move |(a, b)| bare(a, a, b, file_id))
        })
        .collect()
}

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
        out.extend(
            runs.into_iter()
                .map(|(a, b)| bare((first.0, a), (first.0, a), (first.0, b), d.file_id)),
        );
    }
    out
}
