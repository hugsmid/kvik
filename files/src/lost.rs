//! The check before the operator call that records a released, damaged range as lost (chunk track design 7.1
//! C4c2, Q-3590): it never records a range that the local log or a readable file still holds.

use std::collections::BTreeSet;

use crate::catalogue::Catalogue;
use crate::desc::{FileRef, kind};

/// Why the call is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    /// The first position is above the last, or the positions span generations.
    #[error("the range is empty or spans generations")]
    Empty,
    /// A log segment still in the local log holds a position of the range.
    #[error("log segment {0:?} still holds the range")]
    LogHolds(FileRef),
    /// A live compacted file not marked damaged holds a position of the range.
    #[error("compacted file {0:?} still holds the range")]
    FileHolds(FileRef),
    /// A retired compacted file under the damaged holder is still on disk, so a repair can bring the range back.
    #[error("retired input {0:?} of the damaged file is still on disk")]
    InputsHeld(FileRef),
    /// No live damaged compacted file holds the whole range.
    #[error("no damaged file holds the range")]
    NotDamaged,
}

/// What the call may record lost, and what it passes over with the flag (Q-7696).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Passed {
    /// The damaged file.
    pub holder: FileRef,
    /// Local log segments whose range meets the file's, abandoned.
    pub segments: Vec<FileRef>,
    /// Retired inputs under the file still on disk, direct and deeper, abandoned.
    pub inputs: Vec<FileRef>,
}

/// [`lost_range_check_with`] without the flag.
pub fn lost_range_check(
    c: &Catalogue,
    first: (u32, u64),
    last: (u32, u64),
    local: &BTreeSet<FileRef>,
    damaged: &crate::damage::Damaged,
    on_disk: &BTreeSet<FileRef>,
) -> Result<FileRef, Refused> {
    lost_range_check_with(c, first, last, local, damaged, on_disk, false).map(|p| p.holder)
}

/// The damaged file whose positions `first..=last` are, if the call may record them as lost. `local` is the log
/// segments present on disk, a segment a residence record names included (H-8: the set a repair can open),
/// `damaged` the compacted files marked damaged or with a finding about a local copy ([`Damaged::local`](crate::damage::Damaged::local)). A file of the
/// damaged file's run holds other series (Q-4548), so it does not refuse. `on_disk` is the retired compacted files
/// still present in the data directory (Q-4581). With `abandon` and no whole-file repair source (the file's direct inputs
/// all in `local`, or all in `on_disk`), `LogHolds` and `InputsHeld` are passed over and listed (Q-7100 3.1 a).
pub fn lost_range_check_with(
    c: &Catalogue,
    first: (u32, u64),
    last: (u32, u64),
    local: &BTreeSet<FileRef>,
    damaged: &crate::damage::Damaged,
    on_disk: &BTreeSet<FileRef>,
    abandon: bool,
) -> Result<Passed, Refused> {
    if first > last || first.0 != last.0 {
        return Err(Refused::Empty);
    }
    let overlaps =
        |r: Option<((u32, u64), (u32, u64))>| r.is_some_and(|(a, b)| a <= last && first <= b);
    let run = |f: FileRef| c.layout(f).map(|l| l.run_id);
    let holder = c
        .live()
        .filter(|e| {
            e.description.kind == kind::COMPACTED && damaged.contains(&e.description.file_ref())
        })
        .find(|e| {
            e.description
                .range
                .is_some_and(|(a, b)| a <= first && last <= b)
        })
        .map(|e| e.description.file_ref())
        .ok_or(Refused::NotDamaged)?;
    let mut under = c
        .file(holder)
        .map(|e| e.description.inputs.clone())
        .unwrap_or_default();
    let source = !under.is_empty()
        && (under
            .iter()
            .all(|f| f.kind == kind::LOG_SEGMENT && local.contains(f))
            || under
                .iter()
                .all(|f| f.kind == kind::COMPACTED && on_disk.contains(f)));
    let waive = abandon && !source;
    let mut passed = Passed {
        holder,
        segments: Vec::new(),
        inputs: Vec::new(),
    };
    while let Some(f) = under.pop() {
        if on_disk.contains(&f) {
            if !waive {
                return Err(Refused::InputsHeld(f));
            }
            passed.inputs.push(f);
        }
        if let Some(e) = c.file(f).filter(|e| e.description.kind == kind::COMPACTED) {
            under.extend(e.description.inputs.iter().copied());
        }
    }
    for e in c.files() {
        let f = e.description.file_ref();
        if !overlaps(e.description.range) {
            continue;
        }
        if e.description.kind == kind::LOG_SEGMENT && local.contains(&f) {
            if !waive {
                return Err(Refused::LogHolds(f));
            }
            passed.segments.push(f);
        }
        if e.description.kind == kind::COMPACTED
            && e.is_live()
            && !damaged.contains(&f)
            && (run(f).is_none() || run(f) != run(holder))
        {
            return Err(Refused::FileHolds(f));
        }
    }
    passed.inputs.sort();
    Ok(passed)
}
