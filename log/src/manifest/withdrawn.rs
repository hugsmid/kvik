//! The log segments the segment-withdrawn records name (`format.md` A.14 `0x2B`).

use std::collections::BTreeMap;

use super::*;

/// The generation and file id of each log segment a valid segment-withdrawn record names: no longer listed, its
/// positions recorded lost.
pub fn withdrawn_segments(bytes: &[u8], read: &ManifestRead) -> BTreeSet<(u32, u64)> {
    withdrawn_ranges(bytes, read).into_keys().collect()
}

/// [`withdrawn_segments`], each with its first and last sequence.
pub(crate) fn withdrawn_ranges(
    bytes: &[u8],
    read: &ManifestRead,
) -> BTreeMap<(u32, u64), (u64, u64)> {
    segments_in(bytes, read, |t| {
        (t == RECORD_SEGMENT_WITHDRAWN).then_some((&[1][..], 0))
    })
    .into_iter()
    .filter_map(|(list, named)| {
        // A field 1 repeated, or with no range in its generation, names nothing: `kvik-files` refuses the record.
        let mut files = fields(list).filter(|(id, _)| *id == 1).map(|(_, v)| v);
        let (v, None) = (files.next()?, files.next()) else {
            return None;
        };
        let &[((generation, file_id), _)] = named.as_slice() else {
            return None;
        };
        let (first, last) = (position(v.get(16..28)?)?, position(v.get(28..40)?)?);
        let ranged =
            v.get(2).is_some_and(|f| f & 1 != 0) && first.0 == generation && last.0 == generation;
        ranged.then_some(((generation, file_id), (first.1, last.1)))
    })
    .collect()
}
