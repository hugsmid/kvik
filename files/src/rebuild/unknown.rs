//! Q-9811: losses of unknown positions over released gap segments.

use std::collections::BTreeSet;

use kvik_log::manifest::{LossCause, LostRange, RecordPosition};

use crate::catalogue::Catalogue;
use crate::desc::FileRef;

/// Q-9811: losses of unknown positions over each released, non-local segment whose publish left positions out
/// and whose range no loss, acknowledged range or `restated` range meets (`spec.md` §7 Manifest step 3).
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
        let overlaps = |a: RecordPosition, b: RecordPosition| a <= last && first <= b;
        // `released()` holds only log segments (a `0x29` names no other kind).
        if !old.released().contains_key(&d.file_ref())
            || found.contains(&d.file_ref())
            || old.left_out_of(d.generation, d.file_id).is_none()
            || old
                .losses()
                .filter_map(|v| v.log.as_ref())
                .any(|v| overlaps(v.first, v.last))
            || restated.iter().any(|r| overlaps(r.first, r.last))
            || old.acknowledged_ranges().any(|(_, a, b)| overlaps(a, b))
        {
            continue;
        }
        out.push(LostRange {
            positions: None,
            identity: first,
            first,
            last,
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
        });
    }
    out
}
