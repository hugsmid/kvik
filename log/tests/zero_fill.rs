//! A sealed segment with a batch's bytes zero-filled, as an in-place rebuild writes it, scans to the batches, region
//! bounds and sequences the damaged bytes did (Q-10503); its seal's checksum and a cause-4 region's cause do not
//! survive (Q-10503, Q-10750).

mod support;

use kvik_log::block::block_type;
use kvik_log::body::IndexRecord;
use kvik_log::scan::{LossCause, ScanLimit, ScanReport, SealState, scan};
use kvik_log::segment::SegmentImage;
use support::*;

/// Three batches sealed; the batch offsets and where the seal blocks begin.
fn sealed() -> (SegmentImage, Vec<u64>, u64) {
    let (mut s, offsets) = segment(ID, 2048, 1, &three_batches());
    let records = vec![IndexRecord {
        series_id: 1,
        fact_count: 4,
        min_t: T0,
        max_t: T0 + 30 * SECOND,
    }];
    let end = s.write_seal_blocks(records).unwrap();
    s.set_len(end);
    let seal = scan(s.bytes(), &ID, ScanLimit::End)
        .unwrap()
        .seal
        .unwrap()
        .start;
    (s, offsets, seal)
}

#[test]
fn a_zero_filled_batch_at_the_head_between_two_and_before_the_seal_scans_to_that_region_and_the_other_batches()
 {
    let (_, offsets, seal) = sealed();
    let bounds = [offsets[0], offsets[1], offsets[2], seal];
    for (k, name) in ["head", "between", "before the seal"].iter().enumerate() {
        let (mut s, _, _) = sealed();
        let (from, to) = (bounds[k], bounds[k + 1]);
        s.bytes_mut()[from as usize..to as usize].fill(0);
        let r = scan(s.bytes(), &ID, ScanLimit::End).unwrap();
        let kept: Vec<u64> = offsets.iter().copied().filter(|o| *o != from).collect();
        assert_eq!(
            r.batches.iter().map(|b| b.offset).collect::<Vec<_>>(),
            kept,
            "{name}"
        );
        assert_eq!(
            r.regions
                .iter()
                .map(|g| (g.start, g.end))
                .collect::<Vec<_>>(),
            [(from, to)],
            "{name}"
        );
        assert_eq!(r.seal.as_ref().unwrap().state, SealState::Sealed, "{name}");
        let (mut d, _, _) = sealed();
        d.bytes_mut()[from as usize + 40] ^= 0x10;
        let damaged = scan(d.bytes(), &ID, ScanLimit::End).unwrap();
        assert_eq!(r.regions, damaged.regions, "{name}: as the damaged bytes");
        assert_eq!(r.batches, damaged.batches, "{name}: as the damaged bytes");
        assert!(
            !r.seal.as_ref().unwrap().file_crc_matches(s.bytes()),
            "{name}: Q-10750, the kept trailer no longer matches"
        );
    }
}

#[test]
fn a_zero_filled_invalid_content_batch_keeps_its_bounds_and_scans_as_corruption_as_found() {
    let (mut d, offsets, _) = sealed();
    let mut body = facts_body(2, T0, &[(1, T0, 1.0)]);
    body[16..20].copy_from_slice(&0u32.to_le_bytes());
    let mut bad = raw_batch(&ID, offsets[1], &[(block_type::FACTS, 0, body)], 2, 1, T0);
    bad.resize((offsets[2] - offsets[1]) as usize, 0);
    put(d.bytes_mut(), offsets[1], &bad);
    let damaged = scan(d.bytes(), &ID, ScanLimit::End).unwrap();
    let mut z = d.bytes().to_vec();
    for g in &damaged.regions {
        z[g.start as usize..g.end as usize].fill(0);
    }
    let rebuilt = scan(&z, &ID, ScanLimit::End).unwrap();
    let facts = |r: &ScanReport<'_>| -> Vec<_> {
        r.regions
            .iter()
            .map(|g| {
                (
                    g.start,
                    g.end,
                    g.last_sequence_before,
                    g.first_sequence_after,
                )
            })
            .collect()
    };
    assert_eq!(facts(&rebuilt), facts(&damaged));
    assert_eq!(rebuilt.batches, damaged.batches);
    let causes = |r: &ScanReport<'_>| r.regions.iter().map(|g| g.cause).collect::<Vec<_>>();
    assert_eq!(causes(&damaged), [LossCause::InvalidContent]);
    assert_eq!(causes(&rebuilt), [LossCause::Corruption], "Q-10503");
}
