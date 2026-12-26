//! Gaps where the manifest withdrew a segment (`format.md` A.14 `0x2B`; Q-13088).

use super::*;
use crate::manifest::RECORD_SEGMENT_WITHDRAWN;

/// Records that `n`, its description carrying `span`, is withdrawn.
pub(in crate::reader::tests) fn record_withdrawn(fs: &MemFs, n: SegmentName, span: (u64, u64)) {
    let mut d = description(n);
    d[20..28].copy_from_slice(&span.0.to_le_bytes());
    d[32..40].copy_from_slice(&span.1.to_le_bytes());
    append(fs, RECORD_SEGMENT_WITHDRAWN, &[(1, d)]);
}

/// [`record_withdrawn`], its file removed.
fn withdraw(fs: &MemFs, n: SegmentName, span: (u64, u64)) {
    record_withdrawn(fs, n, span);
    fs.remove_file(&segment_path(n)).unwrap();
}

/// A store whose first segment is released and whose second is withdrawn, its positions recorded lost or not.
fn withdrawn_above_a_released_one(recorded: bool) -> (Arc<MemFs>, Vec<SegmentName>, Spans) {
    let (fs, all, spans) = stopped();
    list_sealed(&fs, &all);
    record_released(&fs, &all[..1]);
    fs.remove_file(&segment_path(all[0])).unwrap();
    let two = spans[&all[1].file_id];
    if recorded {
        record_lost(&fs, all[1].file_id, two.0, two.1);
    }
    withdraw(&fs, all[1], two);
    (fs, all, spans)
}

#[test]
fn a_withdrawn_segment_above_a_released_prefix_reads_as_released_not_as_a_hole() {
    let (fs, all, spans) = withdrawn_above_a_released_one(true);
    let mut r = reader(&fs, 110);
    let u = r.refresh().unwrap();
    assert!(holes(&u.events).is_empty(), "{:?}", holes(&u.events));
    let first = u.events.iter().find_map(|e| match e {
        ReadEvent::Batch(b) => Some(b.first.sequence),
        _ => None,
    });
    assert_eq!(first, Some(spans[&all[2].file_id].0));
    assert!(complete(&mut r));
}

#[test]
fn a_reader_placed_in_the_released_prefix_below_a_withdrawn_segment_is_released() {
    let (fs, all, spans) = stopped();
    list_sealed(&fs, &all);
    let (first, last) = spans[&all[0].file_id];
    assert!(last > first);
    let mut r = reader(&fs, 111);
    let after = Position {
        generation: 0,
        sequence: first,
    };
    assert!(r.start_after(after).unwrap());
    record_released(&fs, &all[..1]);
    fs.remove_file(&segment_path(all[0])).unwrap();
    let two = spans[&all[1].file_id];
    record_lost(&fs, all[1].file_id, two.0, two.1);
    withdraw(&fs, all[1], two);
    let got = r.refresh();
    assert!(
        matches!(got, Err(ReaderError::Released { file_id, .. }) if file_id == all[0].file_id),
        "{:?}",
        got.map(|u| holes(&u.events))
    );
}

#[test]
fn a_withdrawn_segment_whose_loss_the_manifest_lacks_is_a_hole_above_a_released_prefix_or_alone() {
    let (fs, all, spans) = withdrawn_above_a_released_one(false);
    let last = spans[&all[1].file_id].1;
    let u = reader(&fs, 112).refresh().unwrap();
    assert_eq!(holes(&u.events), [(all[2].file_id, 1, last)]);

    let (fs, all, spans) = stopped();
    list_sealed(&fs, &all);
    let one = spans[&all[0].file_id];
    withdraw(&fs, all[0], one);
    let u = reader(&fs, 113).refresh().unwrap();
    assert_eq!(holes(&u.events), [(all[1].file_id, 1, one.1)]);
}

#[test]
fn a_withdrawn_segment_between_present_ones_is_a_covered_gap_not_segment_missing() {
    for recorded in [true, false] {
        let (fs, all, spans) = stopped();
        list_sealed(&fs, &all);
        let three = spans[&all[2].file_id];
        if recorded {
            record_lost(&fs, all[2].file_id, three.0, three.1);
        }
        withdraw(&fs, all[2], three);
        let mut r = reader(&fs, 114);
        let u = r.refresh().unwrap();
        let want = if recorded {
            vec![]
        } else {
            vec![(all[3].file_id, three.0, three.1)]
        };
        assert_eq!(holes(&u.events), want, "recorded {recorded}");
        assert_eq!(complete(&mut r), recorded, "the range read");
    }
}
