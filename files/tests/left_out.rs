//! Publish field `0x8001`, positions left out (K-3 end-the-hold design §2.1, R-1, I-1, I-6).

mod support;

use kvik_files::catalogue::{Catalogue, CatalogueError};
use kvik_files::desc::FileClass;
use kvik_files::record::{Body, FIELD_LEFT_OUT, LeftOut, Publish, Record, record_type};
use kvik_files::release::{Held, expected_positions};
use proptest::prelude::*;
use support::release::*;
use support::*;

fn gap(file_id: u64, positions: u64) -> LeftOut {
    LeftOut {
        generation: 0,
        file_id,
        positions,
    }
}

/// `holder()`'s publish with `left_out`, its layout holding 20 less what is left out.
fn gap_publish(left_out: Vec<LeftOut>) -> Publish {
    let h = holder();
    let mut l = layout_of(&h);
    let out: u64 = left_out.iter().map(|e| e.positions).sum();
    l.positions[0].1 -= out;
    l.fact_count -= out;
    Publish {
        published: vec![h],
        retired: vec![],
        layouts: vec![l],
        left_out,
    }
}

/// `case()` with the holder published over segments 1 and 2 taken with the given gaps.
fn gap_case(left_out: Vec<LeftOut>) -> Case {
    let mut k = case();
    let segs = vec![segment(1, 1, 10), segment(2, 11, 20), segment(3, 21, 30)];
    k.c = Catalogue::replay(&[
        Record::new(1, 0, DAY, Body::Sealed(segs)),
        Record::new(2, 0, PUBLISHED_AT, Body::Publish(gap_publish(left_out))),
    ])
    .unwrap();
    k.expected = expected_positions(&k.c, 0);
    k
}

fn round_trip(p: Publish) -> Result<Record, kvik_files::record::RecordError> {
    let bytes = Record::new(2, 0, PUBLISHED_AT, Body::Publish(p))
        .encode()
        .unwrap();
    decode_block(&bytes)
}

fn decode_block(b: &[u8]) -> Result<Record, kvik_files::record::RecordError> {
    let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
    Record::decode(record_type::PUBLISH, false, &b[16..16 + len])
}

#[test]
fn a_left_out_entry_encodes_as_24_bytes_and_decodes_back() {
    let e = gap(1, 3);
    let v = e.encode();
    assert_eq!(v.len(), 24);
    assert_eq!(&v[..4], &0u32.to_le_bytes());
    assert_eq!(&v[4..8], &[0; 4]);
    assert_eq!(&v[8..16], &1u64.to_le_bytes());
    assert_eq!(&v[16..], &3u64.to_le_bytes());
    let p = gap_publish(vec![gap(1, 3), gap(2, 1)]);
    let r = round_trip(p.clone()).unwrap();
    assert_eq!(r.body, Body::Publish(p));
    assert!(r.ignorable.is_empty());
}

#[test]
fn a_left_out_entry_of_no_position_is_refused() {
    let p = gap_publish(vec![gap(1, 0)]);
    assert!(Record::new(2, 0, 0, Body::Publish(p)).encode().is_err());
}

#[test]
fn left_out_entries_out_of_order_or_repeated_are_refused() {
    for v in [vec![gap(2, 1), gap(1, 1)], vec![gap(1, 1), gap(1, 1)]] {
        let p = gap_publish(v);
        assert!(Record::new(2, 0, 0, Body::Publish(p)).encode().is_err());
    }
}

#[test]
fn a_left_out_entry_naming_no_input_is_refused() {
    let p = gap_publish(vec![gap(3, 1)]);
    assert!(Record::new(2, 0, 0, Body::Publish(p)).encode().is_err());
}

#[test]
fn a_left_out_field_given_as_ignorable_is_refused_on_encode() {
    let mut r = Record::new(2, 0, 0, Body::Publish(gap_publish(vec![])));
    r.ignorable = vec![(FIELD_LEFT_OUT, gap(1, 3).encode())];
    assert!(r.encode().is_err());
}

#[test]
fn a_left_out_entry_with_reserved_bytes_set_is_invalid() {
    let p = gap_publish(vec![gap(1, 3)]);
    let good = Record::new(2, 0, PUBLISHED_AT, Body::Publish(p))
        .encode()
        .unwrap();
    let at = good
        .windows(24)
        .position(|w| w == gap(1, 3).encode().as_slice())
        .unwrap();
    let mut bad = good.clone();
    bad[at + 4] = 1;
    assert!(decode_block(&bad).is_err());
    assert!(decode_block(&good).is_ok());
}

#[test]
fn a_decoder_that_drops_the_field_reads_the_record_with_no_gap() {
    let p = gap_publish(vec![gap(1, 3)]);
    let r = round_trip(p.clone()).unwrap();
    let Body::Publish(mut q) = r.body else {
        unreachable!()
    };
    q.left_out.clear();
    let stripped = round_trip(q).unwrap();
    let Body::Publish(q) = stripped.body else {
        unreachable!()
    };
    assert!(q.left_out.is_empty());
    assert_eq!(q.published, p.published);
}

#[test]
fn positions_are_conserved_across_a_segment_compacted_with_a_gap() {
    let k = gap_case(vec![gap(1, 3)]);
    assert_eq!(k.c.left_out(0), 3);
    assert_eq!(k.expected, 17);
    assert_eq!(check(&k, 1), Ok((0, 1)));
}

#[test]
fn a_check_without_the_gap_entry_holds_counts_not_conserved() {
    let mut k = gap_case(vec![]);
    let p = gap_publish(vec![gap(1, 3)]);
    let mut p_no_entry = p.clone();
    p_no_entry.left_out.clear();
    let segs = vec![segment(1, 1, 10), segment(2, 11, 20), segment(3, 21, 30)];
    k.c = Catalogue::replay(&[
        Record::new(1, 0, DAY, Body::Sealed(segs)),
        Record::new(2, 0, PUBLISHED_AT, Body::Publish(p_no_entry)),
    ])
    .unwrap();
    k.expected = expected_positions(&k.c, 0);
    assert_eq!(check(&k, 1), Err(Held::CountsNotConserved));
}

#[test]
fn a_gap_entry_survives_the_merge_of_its_holders() {
    let mut k = gap_case(vec![gap(1, 3)]);
    let merged = compacted(200, FileClass::Current, (1, 20), &[holder().file_ref()]);
    let mut l = layout_of(&merged);
    l.positions[0].1 -= 3;
    l.fact_count -= 3;
    let retired = holder();
    let m = Publish {
        published: vec![merged],
        retired: vec![retired],
        layouts: vec![l],
        left_out: vec![],
    };
    k.c.apply(&Record::new(3, 0, PUBLISHED_AT, Body::Publish(m)))
        .unwrap();
    assert_eq!(k.c.left_out(0), 3);
    assert_eq!(expected_positions(&k.c, 0), 17);
}

#[test]
fn two_records_naming_one_segment_with_different_counts_are_invalid() {
    let mut k = gap_case(vec![gap(1, 3)]);
    let other = compacted(201, FileClass::Current, (1, 10), &[seg_ref(1)]);
    let mut l = layout_of(&other);
    l.positions[0].1 -= 4;
    l.fact_count -= 4;
    let p = |n| Publish {
        published: vec![other.clone()],
        retired: vec![],
        layouts: vec![l.clone()],
        left_out: vec![gap(1, n)],
    };
    assert!(matches!(
        k.c.apply(&Record::new(3, 0, PUBLISHED_AT, Body::Publish(p(4)))),
        Err(CatalogueError::Conflict(_))
    ));
    k.c.apply(&Record::new(3, 0, PUBLISHED_AT, Body::Publish(p(3))))
        .unwrap();
    assert_eq!(k.c.left_out(0), 3);
}

#[test]
fn left_out_counts_only_its_generation() {
    let k = gap_case(vec![gap(1, 3)]);
    assert_eq!(k.c.left_out(1), 0);
    assert_eq!(k.c.left_out_of(0, 1), Some(3));
    assert_eq!(k.c.left_out_of(0, 2), None);
}

proptest! {
    /// I-1: with the gaps recorded, held equals expected for any gap per segment; one short of a gap is held.
    #[test]
    fn held_equals_expected_for_any_recorded_gaps(a in 0u64..10, b in 0u64..10) {
        let left: Vec<_> = [(1, a), (2, b)]
            .into_iter()
            .filter(|(_, n)| *n > 0)
            .map(|(id, n)| gap(id, n))
            .collect();
        let k = gap_case(left);
        prop_assert_eq!(k.expected, 20 - a - b);
        prop_assert_eq!(check(&k, 1), Ok((0, 1)));
        let mut short = k;
        short.expected += 1;
        prop_assert_eq!(check(&short, 1), Err(Held::CountsNotConserved));
    }
}

fn replay_with(left_out: Vec<LeftOut>) -> Result<Catalogue, CatalogueError> {
    let segs = vec![segment(1, 1, 10), segment(2, 11, 20), segment(3, 21, 30)];
    Catalogue::replay(&[
        Record::new(1, 0, DAY, Body::Sealed(segs)),
        Record::new(2, 0, PUBLISHED_AT, Body::Publish(gap_publish(left_out))),
    ])
}

#[test]
fn an_entry_of_another_generation_than_its_segment_is_refused() {
    let e = LeftOut {
        generation: 7,
        file_id: 1,
        positions: 3,
    };
    assert!(matches!(
        replay_with(vec![e]),
        Err(CatalogueError::Conflict(_))
    ));
}

#[test]
fn an_entry_of_its_segment_span_or_more_is_refused() {
    assert!(matches!(
        replay_with(vec![gap(1, 10)]),
        Err(CatalogueError::Conflict(_))
    ));
    assert!(replay_with(vec![gap(1, 9)]).is_ok());
}

#[test]
fn an_entry_naming_no_known_segment_is_refused() {
    assert!(matches!(
        replay_with(vec![gap(4, 1)]),
        Err(CatalogueError::Conflict(_))
    ));
}

#[test]
fn without_the_entry_every_unreleased_segment_of_the_generation_holds_below_the_gap_too() {
    let mut k = gap_case(vec![]);
    let mut l = layout_of(&holder());
    l.positions[0].1 -= 3;
    l.fact_count -= 3;
    k.c = Catalogue::replay(&[
        Record::new(
            1,
            0,
            DAY,
            Body::Sealed(vec![
                segment(1, 1, 10),
                segment(2, 11, 20),
                segment(3, 21, 30),
            ]),
        ),
        Record::new(
            2,
            0,
            PUBLISHED_AT,
            Body::Publish(Publish {
                published: vec![holder()],
                retired: vec![],
                layouts: vec![l],
                left_out: vec![],
            }),
        ),
    ])
    .unwrap();
    k.expected = expected_positions(&k.c, 0);
    assert_eq!(check(&k, 2), Err(Held::CountsNotConserved));
    assert_eq!(check(&k, 1), Err(Held::CountsNotConserved));
}

#[test]
fn an_unknown_ignorable_field_beside_the_entry_is_written_in_id_order() {
    let mut r = Record::new(
        2,
        0,
        PUBLISHED_AT,
        Body::Publish(gap_publish(vec![gap(1, 3)])),
    );
    r.ignorable = vec![(0x8000, vec![1, 2, 3, 4]), (0x8002, vec![5])];
    let b = r.encode().unwrap();
    let back = decode_block(&b).unwrap();
    assert_eq!(back.ignorable, r.ignorable);
    let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
    let list = &b[16..16 + len];
    let at = |id: u16| {
        (0..list.len() / 4)
            .map(|i| i * 4)
            .find(|&i| list[i..i + 2] == id.to_le_bytes() && list[i + 2] != 0 && list[i + 3] == 0)
            .unwrap()
    };
    assert!(at(0x8000) < at(FIELD_LEFT_OUT) && at(FIELD_LEFT_OUT) < at(0x8002));
}

#[test]
fn field_0x8001_given_as_ignorable_on_a_publish_has_its_own_refusal() {
    let mut r = Record::new(2, 0, PUBLISHED_AT, Body::Publish(gap_publish(vec![])));
    r.ignorable = vec![(FIELD_LEFT_OUT, vec![0; 24])];
    let e = r.encode().unwrap_err();
    assert!(format!("{e:?}").contains("0x8001"), "{e:?}");
}

/// Q-651: entries repeating the last of many inputs, one per generation, are checked in `n log n`, not per input.
#[test]
fn a_crafted_publish_of_many_entries_and_inputs_decodes_within_a_smoke_ceiling() {
    // Field 1 values stay under 64 KiB, so the inputs are spread over fifteen published files.
    let published = (0..15u64)
        .map(|k| {
            let inputs: Vec<_> = (k * 4_000 + 1..=(k + 1) * 4_000).map(seg_ref).collect();
            compacted((1 << 40) + k, FileClass::Current, (1, 20), &inputs)
        })
        .collect();
    let left_out = (0..40_000)
        .map(|g| LeftOut {
            generation: g,
            file_id: 60_000,
            positions: 1,
        })
        .collect();
    let p = Publish {
        published,
        retired: vec![],
        layouts: vec![],
        left_out,
    };
    let bytes = Record::new(2, 0, PUBLISHED_AT, Body::Publish(p))
        .encode()
        .unwrap();
    assert!(bytes.len() > 1 << 20, "{} bytes", bytes.len());
    let t = std::time::Instant::now();
    decode_block(&bytes).unwrap();
    let elapsed = t.elapsed();
    // A smoke ceiling for a slow shared machine at opt-level 1, ten times Q-651's 0.09 s per 16 MiB for these bytes;
    // a check per entry and input takes about a second.
    assert!(
        elapsed.as_millis() < 120,
        "{elapsed:?} for {} bytes",
        bytes.len()
    );
}

/// Q-10040: a damaged image's valid records may name a segment whose `0x22` was lost; a known one must still fit.
#[test]
fn replay_valid_admits_an_entry_naming_an_unlisted_segment_but_not_a_misfit() {
    let without_seal = |left_out| {
        let segs = vec![segment(1, 1, 10), segment(3, 21, 30)];
        let rs = [
            Record::new(1, 0, DAY, Body::Sealed(segs)),
            Record::new(2, 0, PUBLISHED_AT, Body::Publish(gap_publish(left_out))),
        ];
        (Catalogue::replay(&rs), Catalogue::replay_valid(&rs))
    };
    let (strict, valid) = without_seal(vec![gap(2, 1)]);
    assert!(matches!(strict, Err(CatalogueError::Conflict(_))));
    assert_eq!(valid.unwrap().left_out_of(0, 2), Some(1));
    let (_, valid) = without_seal(vec![gap(1, 10)]);
    assert!(matches!(valid, Err(CatalogueError::Conflict(_))));
}
