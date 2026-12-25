//! The plaintext hashes the manifest records for log segments (`format.md` A.14 File description).

use std::collections::BTreeMap;

use super::*;

/// Offset of the restated file's description in field 6 of an acknowledgement (`format.md` A.14 `0x24`).
const RESTATED_FILE_FIXED: usize = 8;

/// Every SHA-256 a valid record gives for a log segment, by generation and file id: in the records of
/// [`listed_segments`] and [`released_segments`], and in a restatement (`0x24` outcome 6). A description too short to
/// hold a hash gives none.
pub fn segment_hashes(
    bytes: &[u8],
    read: &ManifestRead,
) -> BTreeMap<(u32, u64), BTreeSet<[u8; 32]>> {
    let recorded = segments_in(bytes, read, |t| match t {
        RECORD_ACKNOWLEDGEMENT => Some((&[6][..], RESTATED_FILE_FIXED)),
        _ => listing_fields(t),
    });
    let mut out: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for (key, v) in recorded
        .into_iter()
        .flat_map(|(_, named)| named)
        .chain(released::released_descriptions(bytes, read))
    {
        if let Some(hash) = v.get(40..72).and_then(|b| b.try_into().ok()) {
            out.entry(key).or_default().insert(hash);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const STORE: [u8; 16] = [3; 16];

    /// A record's type and fields.
    type Fields = (u8, Vec<(u16, Vec<u8>)>);

    fn description(k: u8, file_id: u64, hash: u8) -> Vec<u8> {
        let mut b = vec![0u8; 80];
        b[0] = k;
        b[4..8].copy_from_slice(&2u32.to_le_bytes());
        b[8..16].copy_from_slice(&file_id.to_le_bytes());
        b[40..72].fill(hash);
        b
    }

    fn after(n: usize, description: Vec<u8>) -> Vec<u8> {
        let mut b = vec![1; n];
        b.extend(description);
        b
    }

    fn manifest(records: &[Fields]) -> Vec<u8> {
        let mut out = encode_initial(STORE, 0);
        for ((t, list), epoch) in records.iter().zip(2u64..) {
            let mut body = epoch.to_le_bytes().to_vec();
            body.resize(RECORD_PREFIX, 0);
            for (id, v) in list {
                push_field(&mut body, *id, v);
            }
            encode_block(*t, 0, &body, &mut out).unwrap();
        }
        out
    }

    fn hashes(records: &[Fields]) -> Vec<(u64, Vec<u8>)> {
        let b = manifest(records);
        let m = read_manifest(&b, &STORE).unwrap();
        assert_eq!(m.records.len(), records.len() + 1);
        segment_hashes(&b, &m)
            .into_iter()
            .map(|((g, id), h)| {
                assert_eq!(g, 2);
                (id, h.into_iter().map(|h| h[0]).collect())
            })
            .collect()
    }

    #[test]
    fn each_record_type_that_describes_a_segment_gives_its_hash() {
        let d = |id, h| description(kind::LOG_SEGMENT, id, h);
        assert_eq!(
            hashes(&[(RECORD_SEALED, vec![(1, d(5, 1)), (1, d(6, 2))])]),
            [(5, vec![1]), (6, vec![2])]
        );
        assert_eq!(
            hashes(&[(RECORD_PUBLISH, vec![(1, d(5, 1)), (2, d(6, 2))])]),
            [(5, vec![1]), (6, vec![2])]
        );
        assert_eq!(
            hashes(&[(
                RECORD_RESTORE,
                vec![(9, after(RESTORED_FILE_FIXED, d(5, 1)))]
            )]),
            [(5, vec![1])]
        );
        assert_eq!(
            hashes(&[(RECORD_RESIDENCE, vec![(1, d(5, 1)), (2, vec![1])])]),
            [(5, vec![1])]
        );
        assert_eq!(
            hashes(&[(RECORD_RESIDENCE, vec![(2, vec![4]), (4, d(5, 1))])]),
            [(5, vec![1])]
        );
        assert_eq!(
            hashes(&[(
                RECORD_ACKNOWLEDGEMENT,
                vec![(3, vec![6]), (6, after(RESTATED_FILE_FIXED, d(5, 1)))]
            )]),
            [(5, vec![1])]
        );
    }

    #[test]
    fn a_segment_described_with_two_hashes_has_both() {
        let d = |h| description(kind::LOG_SEGMENT, 5, h);
        assert_eq!(
            hashes(&[
                (RECORD_SEALED, vec![(1, d(2))]),
                (
                    RECORD_ACKNOWLEDGEMENT,
                    vec![(3, vec![6]), (6, after(RESTATED_FILE_FIXED, d(1)))]
                ),
                (RECORD_RESIDENCE, vec![(1, d(2)), (2, vec![1])]),
            ]),
            [(5, vec![1, 2])]
        );
    }

    #[test]
    fn a_compacted_file_a_residence_that_releases_nothing_and_a_short_value_give_no_hash() {
        let mut short = description(kind::LOG_SEGMENT, 5, 1);
        short.truncate(71);
        assert_eq!(hashes(&[(RECORD_SEALED, vec![(1, short)])]), []);
        assert_eq!(
            hashes(&[(
                RECORD_PUBLISH,
                vec![(1, description(kind::LOG_SEGMENT + 1, 5, 1))]
            )]),
            []
        );
        let d = description(kind::LOG_SEGMENT, 5, 1);
        assert_eq!(
            hashes(&[(RECORD_RESIDENCE, vec![(1, d), (2, vec![2])])]),
            []
        );
    }
}
