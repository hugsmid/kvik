//! The positions lost with a file whose copy in the bucket is lost and that is not on the local disk (`spec.md` §8
//! Self-repair; Q-12783).

use kvik_log::manifest::RecordPosition;

use crate::catalogue::Catalogue;
use crate::desc::{FileRef, kind};
use crate::record::OUTCOME_RESTORED;
use crate::release::live_meeting;

type Range = (RecordPosition, RecordPosition);

/// `from` without `cut`, in order. A range lies in one generation (`compaction` plans none across two).
fn without(from: Vec<Range>, cut: Range) -> Vec<Range> {
    let mut out = Vec::with_capacity(from.len() + 1);
    for (a, z) in from {
        let (ca, cz) = cut;
        if cz < a || z < ca {
            out.push((a, z));
            continue;
        }
        if a < ca && ca.1 > 0 {
            out.push((a, (ca.0, ca.1 - 1)));
        }
        if cz < z {
            out.push(((cz.0, cz.1.saturating_add(1)), z));
        }
    }
    out
}

/// The runs of `f`'s range that no other live file for which `holds` is true may hold, as the release check takes a
/// holder: by its range. A damaged file counts until it is recorded lost. Positions a recorded loss names are left
/// out, unless a closing record says they were restored in full.
pub fn lost_with(c: &Catalogue, f: FileRef, holds: impl Fn(FileRef) -> bool) -> Vec<Range> {
    let Some(range) = c.file(f).and_then(|e| e.description.range) else {
        return Vec::new();
    };
    if c.is_lost_file(f) {
        return Vec::new();
    }
    let held = live_meeting(c, range)
        .map(|h| h.description.file_ref())
        .filter(|h| *h != f && !c.is_lost_file(*h) && holds(*h))
        .filter_map(|h| c.file(h).and_then(|e| e.description.range));
    let restored: Vec<Range> = c
        .closings()
        .map(|(_, k)| k)
        .filter(|k| k.outcome == OUTCOME_RESTORED && !c.closing_void(k))
        .map(|k| (k.first, k.last))
        .collect();
    let recorded = c.losses().filter_map(|l| l.log.as_ref()).flat_map(|l| {
        restored
            .iter()
            .fold(vec![(l.first, l.last)], |v, r| without(v, *r))
    });
    held.chain(recorded).fold(vec![range], without)
}

/// Whether the facts of the log segment `f` are safe without its bytes: recorded losses name every position of it, or
/// live compacted files hold what those leave. Every compacted file that meets it counts, as files of one run hold
/// different series (Q-12783), so one with a local finding, or a retired one still recorded lost there, leaves it
/// uncovered.
pub fn held_elsewhere(c: &Catalogue, f: FileRef) -> bool {
    let Some(range) = c.file(f).and_then(|e| e.description.range) else {
        return false;
    };
    if c.is_lost_file(f) {
        return false;
    }
    if lost_with(c, f, |_| false).is_empty() {
        return true;
    }
    let sound = |h: FileRef| {
        h.kind == kind::COMPACTED && c.local_finding(h).is_none() && !c.damaged_on_hot(h)
    };
    let all_sound = live_meeting(c, range)
        .map(|h| h.description.file_ref())
        .filter(|h| h.kind == kind::COMPACTED)
        .all(|h| sound(h) && !c.is_lost_file(h));
    let none_lost = !c
        .lost_files()
        .any(|l| l.record.first <= range.1 && range.0 <= l.record.last);
    all_sound && none_lost && lost_with(c, f, sound).is_empty()
}
