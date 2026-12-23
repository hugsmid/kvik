//! The residence record (`0x29`, `format.md` A.14): round trip, strict checks, and its fold into the catalogue.

mod support;

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::kind;
use kvik_files::record::{Body, Record, RecordError, is_canonical, record_type};
use kvik_files::residence::{RELEASED_DEEP, RELEASED_NO_COPY, Residence};
use kvik_log::Element;
use kvik_log::block::FLAG_SKIPPABLE;
use proptest::prelude::*;
use support::*;

fn decode_block(b: &[u8]) -> Result<Record, RecordError> {
    let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
    Record::decode(b[0], b[1] & FLAG_SKIPPABLE != 0, &b[16..16 + len])
}

fn residence() -> impl Strategy<Value = Residence> {
    proptest::collection::btree_set(1u64..1_000, 1..5).prop_map(|ids| Residence {
        segments: ids
            .into_iter()
            .map(|id| segment(id, id * 10, id * 10 + 9))
            .collect(),
        residence: RELEASED_NO_COPY,
    })
}

proptest! {
    #[test]
    fn a_residence_record_round_trips_through_its_block(v in residence(), old in proptest::option::of(any::<u64>())) {
        let mut r = Record::new(5, 0, T0, v.to_body());
        r.old_epoch = old;
        let b = r.encode().unwrap();
        prop_assert!(is_canonical(&b));
        prop_assert_eq!(b[1] & FLAG_SKIPPABLE, 0);
        let back = decode_block(&b).unwrap();
        prop_assert_eq!(&back, &r);
        prop_assert_eq!(Residence::from_body(&back.body), Some(Ok(v)));
    }
}

fn with(fields: Vec<(u16, Vec<u8>)>) -> Body {
    Body::Other {
        record_type: record_type::RESIDENCE,
        skippable: false,
        fields,
    }
}

#[test]
fn the_checks_of_a_residence_record() {
    let a = segment(3, 1, 9);
    let b = segment(4, 10, 19);
    let good = vec![(1, a.encode()), (1, b.encode()), (2, vec![1])];
    assert!(Residence::from_body(&with(good.clone())).unwrap().is_ok());
    let invalid = |f: Vec<(u16, Vec<u8>)>| {
        matches!(
            Residence::from_body(&with(f)),
            Some(Err(RecordError::Invalid(_)))
        )
    };
    assert!(
        invalid(vec![(1, b.encode()), (1, a.encode()), (2, vec![1])]),
        "descending"
    );
    assert!(
        invalid(vec![(1, a.encode()), (1, a.encode()), (2, vec![1])]),
        "repeated"
    );
    let mut other_gen = b.clone();
    other_gen.generation = 1;
    assert!(
        invalid(vec![(1, a.encode()), (1, other_gen.encode()), (2, vec![1])]),
        "two generations"
    );
    assert!(
        invalid(vec![(1, compacted_desc().encode()), (2, vec![1])]),
        "not a segment"
    );
    assert!(invalid(vec![(2, vec![1])]), "no segment");
    assert!(invalid(vec![(1, a.encode())]), "no residence");
    assert!(
        invalid(vec![(1, a.encode()), (2, vec![5])]),
        "residence out of range"
    );
    assert!(
        invalid(vec![(1, a.encode()), (2, vec![1, 0])]),
        "residence not 1 byte"
    );
    assert!(
        invalid(vec![(1, a.encode()), (2, vec![1]), (2, vec![1])]),
        "field 2 twice"
    );
    assert_eq!(
        Residence::from_body(&with(vec![(1, a.encode()), (2, vec![1]), (5, vec![0])])),
        Some(Err(RecordError::Unsupported(Element::Field {
            entry_type: record_type::RESIDENCE,
            field: 5
        })))
    );
    assert!(
        Residence::from_body(&with(vec![
            (1, a.encode()),
            (2, vec![1]),
            (0x8000, vec![7])
        ]))
        .unwrap()
        .is_ok()
    );
    assert_eq!(Residence::from_body(&Body::Empty), None);
}

#[test]
fn a_residence_record_that_fails_its_checks_is_not_decoded_or_encoded() {
    let bad = with(vec![(1, segment(3, 1, 9).encode())]);
    assert!(Record::new(2, 0, T0, bad.clone()).encode().is_err());
    let mut body = vec![0u8; 24];
    body[0] = 2;
    body.extend_from_slice(&1u16.to_le_bytes());
    let d = segment(3, 1, 9).encode();
    body.extend_from_slice(&(d.len() as u16).to_le_bytes());
    body.extend_from_slice(&d);
    assert!(Record::decode(record_type::RESIDENCE, false, &body).is_err());
}

#[test]
fn the_catalogue_lists_released_segments_and_refuses_a_conflicting_description() {
    let a = segment(3, 1, 9);
    let v = Residence {
        segments: vec![a.clone()],
        residence: RELEASED_NO_COPY,
    };
    let mut c = Catalogue::new();
    c.apply(&Record::new(1, 0, T0, Body::Sealed(vec![a.clone()])))
        .unwrap();
    c.apply(&Record::new(2, 0, T0, v.to_body())).unwrap();
    assert_eq!(c.released().get(&a.file_ref()), Some(&2));
    let mut wrong = a.clone();
    wrong.hash = [9; 32];
    let v2 = Residence {
        segments: vec![wrong],
        residence: RELEASED_NO_COPY,
    };
    assert!(c.apply(&Record::new(3, 0, T0, v2.to_body())).is_err());
}

fn compacted_desc() -> kvik_files::desc::FileDescription {
    let mut d = segment(9, 1, 9);
    d.kind = kind::COMPACTED;
    d
}

fn manifest_with_residence(residence: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut body = vec![0u8; 24];
    body[0] = 2;
    let named = if residence == [4] { 4u16 } else { 1 };
    let mut fields = vec![(named, segment(3, 1, 9).encode()), (2, residence.to_vec())];
    fields.sort_by_key(|(id, _)| *id);
    for (id, v) in fields {
        body.resize(body.len().div_ceil(4) * 4, 0);
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&(v.len() as u16).to_le_bytes());
        body.extend_from_slice(&v);
    }
    let mut m = kvik_log::manifest::encode_initial([2; 16], 0);
    kvik_log::block::encode_block(record_type::RESIDENCE, 0, &body, &mut m).unwrap();
    (m, body)
}

#[test]
fn both_crates_agree_a_residence_other_than_1_or_4_names_nothing() {
    use kvik_log::manifest::{ManifestError, read_manifest, released_segments};
    for v in [1u8, 4] {
        let (good, body) = manifest_with_residence(&[v]);
        let read = read_manifest(&good, &[2; 16]).unwrap();
        assert_eq!(
            released_segments(&good, &read),
            [(0, 3)].into(),
            "residence {v}"
        );
        assert!(Record::decode(record_type::RESIDENCE, false, &body).is_ok());
    }
    for bad in [&[2u8][..], &[3][..], &[1, 1][..], &[4, 4][..]] {
        let (m, body) = manifest_with_residence(bad);
        let read = read_manifest(&m, &[2; 16]).unwrap();
        assert_eq!(
            read.last_epoch(),
            2,
            "the log parser still passes the record over"
        );
        assert!(released_segments(&m, &read).is_empty());
        assert!(matches!(
            Record::decode(record_type::RESIDENCE, false, &body),
            Err(RecordError::Invalid(_))
        ));
    }
    // A residence a later version writes is no invalid record that a rebuild would leave out (Q-7300).
    for later in [0u8, 5, 0xff] {
        let (m, body) = manifest_with_residence(&[later]);
        assert!(matches!(
            read_manifest(&m, &[2; 16]),
            Err(ManifestError::Unsupported(_))
        ));
        assert!(matches!(
            Record::decode(record_type::RESIDENCE, false, &body),
            Err(RecordError::Unsupported(_))
        ));
    }
}

#[test]
fn the_catalogue_keeps_the_first_residence_record_epoch() {
    let a = segment(3, 1, 9);
    let v = Residence {
        segments: vec![a.clone()],
        residence: RELEASED_NO_COPY,
    };
    let mut c = Catalogue::new();
    c.apply(&Record::new(1, 0, T0, Body::Sealed(vec![a.clone()])))
        .unwrap();
    c.apply(&Record::new(2, 0, T0, v.to_body())).unwrap();
    c.apply(&Record::new(3, 0, T0, v.to_body())).unwrap();
    assert_eq!(c.released().get(&a.file_ref()), Some(&2));
}

#[test]
fn a_residence_record_naming_a_segment_never_listed_is_accepted() {
    let a = segment(3, 1, 9);
    let v = Residence {
        segments: vec![a.clone()],
        residence: RELEASED_NO_COPY,
    };
    let mut c = Catalogue::new();
    c.apply(&Record::new(1, 0, T0, v.to_body())).unwrap();
    assert_eq!(c.released().get(&a.file_ref()), Some(&1));
}

#[test]
fn golden_residence_record_released_deep_round_trips_with_field_4_naming_the_segment_and_field_2_holding_byte_4()
 {
    let v = Residence {
        segments: vec![segment(3, 1, 9)],
        residence: RELEASED_DEEP,
    };
    let body = v.to_body();
    let Body::Other { fields, .. } = &body else {
        panic!("{body:?}")
    };
    assert_eq!(
        fields,
        &vec![(2u16, vec![4u8]), (4u16, segment(3, 1, 9).encode())]
    );
    assert_eq!(Residence::from_body(&body), Some(Ok(v)));
}
