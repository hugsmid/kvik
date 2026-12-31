//! The released prefix the residence records name (reader cuts 3.4, 3.5).

use std::path::Path;

use super::*;
use crate::fs::Fs;
use crate::name::SegmentName;
use crate::store::LOG_DIR;

/// The generation and file id of each log segment a valid residence record of residence 1 or 4 names (field 1 or 4, `format.md` A.14
/// `0x29`): released from the local log, so its absence is not a loss.
pub fn released_segments(bytes: &[u8], read: &ManifestRead) -> BTreeSet<(u32, u64)> {
    released_descriptions(bytes, read)
        .into_iter()
        .map(|(key, _)| key)
        .collect()
}

/// [`released_segments`] with each one's file description.
pub(super) fn released_descriptions<'a>(
    bytes: &'a [u8],
    read: &ManifestRead,
) -> Vec<Described<'a>> {
    // Residences 1 and 4 release segments; a record holding another names nothing here, as `kvik-files` refuses it (Q-4293).
    segments_in(bytes, read, |t| {
        (t == RECORD_RESIDENCE).then_some((&[1, 4][..], 0))
    })
    .into_iter()
    .filter_map(|(list, named)| {
        let field = segments_field(list)?;
        let ids = named_field_ids(list);
        (ids.iter().all(|id| *id == field)).then_some(named)
    })
    .flatten()
    .collect()
}

/// The first and last position of each segment of [`released_segments`] whose description carries its range.
pub(crate) fn released_ranges(
    bytes: &[u8],
    read: &ManifestRead,
) -> Vec<(RecordPosition, RecordPosition)> {
    released_descriptions(bytes, read)
        .into_iter()
        .filter(|(_, v)| v.get(2).is_some_and(|f| f & 1 != 0))
        .filter_map(|(_, v)| Some((position(v.get(16..28)?)?, position(v.get(28..40)?)?)))
        .collect()
}

/// What the valid residence records of residence 1 or 4 say about the released prefix (reader cuts 3.5).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReleasedPrefix {
    /// The highest range end among the released descriptions; `None` when none carries a range (Q-7094).
    pub through: Option<crate::writer::Position>,
    /// The epoch of the latest such record.
    pub record: u64,
    /// The generation and file id of each released segment.
    pub segments: BTreeSet<(u32, u64)>,
    /// Whether some released description carries no range, so `through` may stop short of it.
    pub unranged: bool,
}

/// The released prefix the manifest records, `None` when no residence record of residence 1 or 4 is valid.
pub fn released_prefix(bytes: &[u8], read: &ManifestRead) -> Option<ReleasedPrefix> {
    let mut out = None;
    extend_released(&mut out, bytes, 0, &read.records);
    out
}

/// Folds the residence records among `records` into `out`; `bytes` starts at file offset `base`.
pub fn extend_released(
    out: &mut Option<ReleasedPrefix>,
    bytes: &[u8],
    base: u64,
    records: &[Record],
) {
    for r in records.iter().filter(|r| r.record_type == RECORD_RESIDENCE) {
        let Ok(b) = read_block(bytes, r.offset.saturating_sub(base), bytes.len() as u64) else {
            continue;
        };
        let Some(list) = b.body.get(RECORD_PREFIX..).filter(|l| fields_fit(l)) else {
            continue;
        };
        let Some(field) = segments_field(list) else {
            continue;
        };
        let p = out.get_or_insert_with(ReleasedPrefix::default);
        p.record = p.record.max(r.epoch);
        for (_, v) in fields(list).filter(|(id, _)| *id == field) {
            let (Some(&k), Some(g), Some(id)) = (
                v.first(),
                v.get(4..8).and_then(|b| b.try_into().ok()),
                v.get(8..16).and_then(u64_of),
            ) else {
                continue;
            };
            if k != kind::LOG_SEGMENT {
                continue;
            }
            p.segments.insert((u32::from_le_bytes(g), id));
            let last = (v.get(2).is_some_and(|f| f & 1 != 0))
                .then(|| v.get(28..32).zip(v.get(32..40)))
                .flatten()
                .and_then(|(g, s)| Some((g.try_into().ok()?, u64_of(s)?)));
            match last {
                Some((g, sequence)) => {
                    let at = crate::writer::Position {
                        generation: u32::from_le_bytes(g),
                        sequence,
                    };
                    p.through = Some(p.through.map_or(at, |t| t.max(at)));
                }
                None => p.unranged = true,
            }
        }
    }
}

/// The field residence 1 (field 1) or 4 (field 4) names its segments in, when field 2 holds one of those values once
/// (`format.md` A.14, Q-10244, Q-12345).
fn segments_field(list: &[u8]) -> Option<u16> {
    let mut residence = fields(list).filter(|(id, _)| *id == 2).map(|(_, v)| v);
    let field = match residence.next()? {
        [1] => 1,
        [4] => 4,
        _ => return None,
    };
    residence.next().is_none().then_some(field)
}

/// The segment-naming fields (1 and 4) `list` holds.
fn named_field_ids(list: &[u8]) -> Vec<u16> {
    fields(list)
        .map(|(id, _)| id)
        .filter(|id| matches!(id, 1 | 4))
        .collect()
}

/// Whether a log segment the manifest lists is not in the log directory: released, by a residence record that survived
/// or not. A directory that cannot be listed may lack one, so it answers `true` (Q-4532); one released
/// is gone also where a stray lies under its name (A.12).
pub fn segment_gone(
    fs: &dyn Fs,
    dir: &Path,
    store_id: &[u8; 16],
    bytes: &[u8],
    read: &ManifestRead,
) -> bool {
    let Ok(entries) = fs.read_dir(&dir.join(LOG_DIR)) else {
        return true;
    };
    let present: BTreeSet<(u32, u64)> = entries
        .into_iter()
        .filter_map(|e| SegmentName::parse(&e.name))
        .map(|n| (n.generation, n.file_id))
        .collect();
    let released = released_segments(bytes, read);
    let stray = |&(generation, file_id): &(u32, u64)| {
        let n = SegmentName {
            generation,
            file_id,
            sealed: true,
        };
        let path = dir.join(LOG_DIR).join(n.to_string());
        !crate::sealed_check::is_released_segment(fs, store_id, &n, &path, None).unwrap_or(false)
    };
    listed_segments(bytes, read)
        .iter()
        .any(|s| !present.contains(s) || released.contains(s) && stray(s))
}
