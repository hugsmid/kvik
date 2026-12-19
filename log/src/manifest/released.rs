//! The released prefix the residence records name (reader cuts 3.4, 3.5).

use super::*;

/// The generation and file id of each log segment a valid residence record of residence 1 or 4 names (field 1, `format.md` A.14
/// `0x29`): released from the local log, so its absence is not a loss.
pub fn released_segments(bytes: &[u8], read: &ManifestRead) -> BTreeSet<(u32, u64)> {
    // Residences 1 and 4 release segments; a record holding another names nothing here, as `kvik-files` refuses it (Q-4293).
    segments_in(bytes, read, |t| {
        (t == RECORD_RESIDENCE).then_some((&[1][..], 0))
    })
    .into_iter()
    .filter_map(|(list, named)| {
        let mut residence = fields(list).filter(|(id, _)| *id == 2).map(|(_, v)| v);
        (residence.next().is_some_and(defined) && residence.next().is_none()).then_some(named)
    })
    .flatten()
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
        let mut residence = fields(list).filter(|(id, _)| *id == 2).map(|(_, v)| v);
        if !residence.next().is_some_and(defined) || residence.next().is_some() {
            continue;
        }
        let p = out.get_or_insert_with(ReleasedPrefix::default);
        p.record = p.record.max(r.epoch);
        for (_, v) in fields(list).filter(|(id, _)| *id == 1) {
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

/// Field 2 values `format.md` A.14 defines: 1 released with no copy, 4 released with a deep copy (Q-10244, Q-12310).
fn defined(v: &[u8]) -> bool {
    matches!(v, [1] | [4])
}

#[cfg(test)]
mod tests {
    use super::defined;

    #[test]
    fn residence_4_releases_segments_and_residence_3_returned_to_hot_does_not() {
        assert!(defined(&[1]) && defined(&[4]));
        assert!(!defined(&[2]) && !defined(&[3]));
    }
}
