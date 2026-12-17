//! A sealed segment with a batch's bytes zero-filled, as an in-place rebuild writes it, reads as the damaged bytes
//! did (Q-10503).

mod support;

use kvik_log::body::IndexRecord;
use kvik_log::scan::{ScanLimit, SealState, scan};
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
    }
}
