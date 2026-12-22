//! Unknown critical elements in MANIFEST records (`format.md` A.14, common rules): the log's parser and this crate's
//! refuse the same records as a version refusal.

mod support;

use kvik_files::record::{Record, RecordError, record_type};
use kvik_log::block::{FLAG_SKIPPABLE, encode_block};
use kvik_log::manifest::{ManifestError, read_manifest};
use kvik_log::{Element, FormatError};
use proptest::prelude::*;
use support::*;

use kvik_files::catalogue::Tier;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::residence::{RELEASED_NO_COPY, Residence};
use kvik_files::tier::{CopyVerified, DeepCopy, TierGone};
use kvik_files::withdrawn::SegmentWithdrawn;

fn raw(t: u8, fields: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&2u64.to_le_bytes());
    body.extend_from_slice(&[0; 16]);
    push(&mut body, fields);
    let mut out = Vec::new();
    encode_block(t, 0, &body, &mut out).unwrap();
    out
}

fn push(body: &mut Vec<u8>, fields: &[(u16, Vec<u8>)]) {
    for (id, v) in fields {
        body.resize(body.len().div_ceil(4) * 4, 0);
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&(v.len() as u16).to_le_bytes());
        body.extend_from_slice(v);
    }
}

/// An encoded record with `fields` appended to its field list.
fn with_fields(block: &[u8], fields: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let len = u32::from_le_bytes(block[4..8].try_into().unwrap()) as usize;
    let mut body = block[16..16 + len].to_vec();
    push(&mut body, fields);
    let mut out = Vec::new();
    encode_block(block[0], block[1], &body, &mut out).unwrap();
    out
}

fn log_verdict(block: &[u8]) -> Option<Element> {
    let mut m = manifest_bytes(&[]);
    m.extend_from_slice(block);
    match read_manifest(&m, &STORE_ID) {
        Err(ManifestError::Unsupported(FormatError::Unsupported { element, .. })) => Some(element),
        _ => None,
    }
}

fn files_verdict(block: &[u8]) -> Option<Element> {
    let len = u32::from_le_bytes(block[4..8].try_into().unwrap()) as usize;
    match Record::decode(
        block[0],
        block[1] & FLAG_SKIPPABLE != 0,
        &block[16..16 + len],
    ) {
        Err(RecordError::Unsupported(e)) => Some(e),
        _ => None,
    }
}

fn assert_refused_at_the_log(t: u8) {
    assert_eq!(
        log_verdict(&raw(t, &[(40, vec![0; 4])])),
        Some(Element::Field {
            entry_type: t,
            field: 40
        })
    );
}

#[test]
fn an_unknown_critical_field_in_an_empty_record_is_a_version_refusal() {
    assert_refused_at_the_log(record_type::EMPTY);
}

#[test]
fn an_unknown_critical_field_in_a_publish_record_is_a_version_refusal() {
    assert_refused_at_the_log(record_type::PUBLISH);
}

#[test]
fn an_unknown_critical_field_in_a_sealed_record_is_a_version_refusal() {
    assert_refused_at_the_log(record_type::SEALED);
}

#[test]
fn an_unknown_critical_field_in_a_lost_range_record_is_a_version_refusal() {
    assert_refused_at_the_log(record_type::LOST_RANGE);
}

#[test]
fn an_unknown_critical_field_in_an_acknowledgement_record_is_a_version_refusal() {
    assert_refused_at_the_log(record_type::ACKNOWLEDGEMENT);
}

#[test]
fn an_unknown_critical_field_in_a_rebuild_record_is_a_version_refusal() {
    assert_refused_at_the_log(record_type::REBUILD);
}

#[test]
fn defined_ignorable_and_old_epoch_fields_are_not_refused_at_the_log() {
    let b = raw(
        record_type::SEALED,
        &[(1, vec![0; 4]), (100, vec![0; 8]), (0x8000, vec![1])],
    );
    assert_eq!(log_verdict(&b), None);
    assert_eq!(
        log_verdict(&raw(record_type::REBUILD, &[(7, vec![0; 4])])),
        None
    );
    assert_eq!(
        log_verdict(&raw(record_type::LOST_RANGE, &[(13, vec![0; 4])])),
        None
    );
    for (t, last) in [
        (record_type::RESTORE, 10),
        (record_type::QUARANTINE, 3),
        (record_type::TIER_MOVE, 5),
        (record_type::RESIDENCE, 4),
        (record_type::TIER_GONE, 3),
        (record_type::SEGMENT_WITHDRAWN, 2),
    ] {
        assert_eq!(log_verdict(&raw(t, &[(last, vec![0; 4])])), None);
        assert_eq!(
            log_verdict(&raw(t, &[(last + 1, vec![0; 4])])),
            Some(Element::Field {
                entry_type: t,
                field: last + 1
            })
        );
    }
}

#[test]
fn an_undefined_layout_flag_is_a_version_refusal() {
    let mut layout = vec![0u8; 88];
    layout[0] = kvik_files::desc::kind::COMPACTED;
    layout[2] = 0x14;
    let b = raw(record_type::PUBLISH, &[(3, layout.clone())]);
    assert_eq!(log_verdict(&b), Some(Element::LayoutFlags(0x10)));
    assert_eq!(files_verdict(&b), Some(Element::LayoutFlags(0x10)));
    layout[2] = 0x0f;
    assert_eq!(
        log_verdict(&raw(record_type::PUBLISH, &[(3, layout)])),
        None
    );
}

proptest! {
    /// Beside [`both_parsers_refuse_the_same_records`], which leaves these types' own checks aside: the record is
    /// otherwise valid.
    #[test]
    fn an_unknown_critical_field_in_an_otherwise_valid_record_of_types_0x25_to_0x2b_is_refused_alike(
        restore in restore_record(),
        field in prop_oneof![17u16..100, 101u16..0x8000],
    ) {
        let file = segment(2, 11, 20);
        let copy = DeepCopy { size: 1, sha256: [7; 32], restatement: 0 };
        let bodies = [
            restore.to_body(),
            Quarantine { file: file.clone(), reason: Reason::DamagedOnHot, copy_tried: CopyTried::None }.to_body(),
            CopyVerified { file: file.clone(), tier: Tier::Deep, copy }.to_body(),
            Residence { segments: vec![file.clone()], residence: RELEASED_NO_COPY }.to_body(),
            TierGone { tier: Tier::Cold, store_id: STORE_ID, through: 1 }.to_body(),
            SegmentWithdrawn { file, finding: None }.to_body(),
        ];
        let mut types = Vec::new();
        for body in bodies {
            let t = body.record_type();
            types.push(t);
            let whole = Record::new(2, 0, 0, body).encode().unwrap();
            prop_assert_eq!((log_verdict(&whole), files_verdict(&whole)), (None, None));
            let b = with_fields(&whole, &[(field, vec![0; 4])]);
            let refused = Some(Element::Field { entry_type: t, field });
            prop_assert_eq!(log_verdict(&b), refused);
            prop_assert_eq!(files_verdict(&b), refused);
        }
        // 0x28, the rebuild record, is held to equality in `both_parsers_refuse_the_same_records`.
        prop_assert_eq!(types, [0x25, 0x26, 0x27, 0x29, 0x2A, 0x2B]);
    }
}

fn record_types() -> impl Strategy<Value = u8> {
    prop_oneof![
        Just(record_type::EMPTY),
        Just(record_type::PUBLISH),
        Just(record_type::SEALED),
        Just(record_type::LOST_RANGE),
        Just(record_type::ACKNOWLEDGEMENT),
        Just(record_type::REBUILD),
        0x25u8..=0x2B,
    ]
}

fn field_lists() -> impl Strategy<Value = Vec<(u16, Vec<u8>)>> {
    let id = prop_oneof![1u16..=16, Just(3u16), 0x8000u16..0x8004, 0x7ffeu16..0x8000];
    let value = prop_oneof![
        proptest::collection::vec(any::<u8>(), 0..12),
        (any::<u8>()).prop_map(|f| {
            let mut v = vec![0u8; 88];
            v[0] = 2;
            v[2] = f;
            v
        }),
    ];
    proptest::collection::vec((id, value), 0..5)
}

proptest! {
    /// Q-7261: field 16 nested in a restore record's lost range (fields 6, 8 and 14), refused by both parsers.
    #[test]
    fn an_unknown_critical_field_in_a_restore_records_nested_lost_range_is_a_version_refusal(
        restore in restore_record(),
        outer in prop_oneof![Just(6u16), Just(8u16), Just(14u16)],
    ) {
        let r = Record { epoch: 2, generation: 0, written_at: 0, old_epoch: None, body: restore.to_body(), ignorable: Vec::new() };
        let b = with_fields(&r.encode().unwrap(), &[(outer, vec![16, 0, 0, 0])]);
        let refused = Some(Element::Field { entry_type: record_type::RESTORE, field: outer });
        prop_assert_eq!(log_verdict(&b), refused);
        prop_assert_eq!(files_verdict(&b), refused);
    }

    /// A nested lost range that does not frame is invalid, not a version refusal, even with an unknown field first.
    #[test]
    fn a_restore_records_nested_lost_range_that_does_not_frame_is_not_a_version_refusal(
        restore in restore_record(),
        outer in prop_oneof![Just(6u16), Just(8u16), Just(14u16)],
    ) {
        let r = Record { epoch: 2, generation: 0, written_at: 0, old_epoch: None, body: restore.to_body(), ignorable: Vec::new() };
        let b = with_fields(&r.encode().unwrap(), &[(outer, vec![16, 0, 0, 0, 1, 0, 8, 0])]);
        prop_assert_eq!(log_verdict(&b), None);
        prop_assert_eq!(files_verdict(&b), None);
    }

    /// Raw blocks (the log's block writer) and this crate's encoded records with fields appended.
    #[test]
    fn both_parsers_refuse_the_same_records(
        t in record_types(),
        raw_fields in field_lists(),
        rec in body(),
        extra in field_lists(),
    ) {
        let r = Record { epoch: 2, generation: 0, written_at: 0, old_epoch: None, body: rec, ignorable: Vec::new() };
        for b in [raw(t, &raw_fields), with_fields(&r.encode().unwrap(), &extra)] {
            let (log, files) = (log_verdict(&b), files_verdict(&b));
            if record_type::is_reserved(b[0]) {
                // These types' decoders check repeats and content among their field ids, so a record failing both
                // ways may be invalid here and refused at the log; a refusal here is always one at the log.
                prop_assert!(files.is_none() || log.is_some(), "{:?} {:?}", log, files);
            } else {
                prop_assert_eq!(log, files);
            }
        }
    }
}

#[test]
fn an_undefined_acknowledgement_outcome_is_refused_by_both_parsers() {
    let refused = Some(Element::Field {
        entry_type: record_type::ACKNOWLEDGEMENT,
        field: 3,
    });
    for o in [0u8, 7, 0xff] {
        let b = raw(record_type::ACKNOWLEDGEMENT, &[(3, vec![o])]);
        assert_eq!(files_verdict(&b), refused, "outcome {o}");
        assert_eq!(log_verdict(&b), refused, "outcome {o}");
    }
    for o in 1u8..=6 {
        assert_eq!(
            log_verdict(&raw(record_type::ACKNOWLEDGEMENT, &[(3, vec![o])])),
            None,
            "outcome {o}"
        );
    }
    // Only the first field 3, and only a one-byte one, is read as an outcome.
    for f in [vec![(3, vec![3]), (3, vec![0])], vec![(3, vec![0, 0])]] {
        assert_eq!(
            log_verdict(&raw(record_type::ACKNOWLEDGEMENT, &f)),
            None,
            "{f:?}"
        );
    }
}

/// Q-7840: an undefined outcome is a version refusal even after an invalid field 1, 2 or 5.
#[test]
fn an_undefined_outcome_after_an_invalid_field_is_refused_by_both_parsers() {
    let refused = Some(Element::Field {
        entry_type: record_type::ACKNOWLEDGEMENT,
        field: 3,
    });
    for bad in [1u16, 2, 5] {
        let b = raw(record_type::ACKNOWLEDGEMENT, &[(bad, vec![]), (3, vec![7])]);
        assert_eq!(log_verdict(&b), refused, "field {bad}");
        assert_eq!(files_verdict(&b), refused, "field {bad}");
    }
}

proptest! {
    /// kvik-files decodes nested lost-range fields 1 to 13 only (1 to 15 in field 14); the log refuses the rest as well.
    #[test]
    fn a_restore_records_nested_lost_range_field_files_refuses_is_refused_at_the_log(
        restore in restore_record(),
        (outer, n) in prop_oneof![
            (prop_oneof![Just(6u16), Just(8u16)], prop_oneof![Just(14u16), Just(15u16), Just(100u16), Just(0x8001u16)]),
            (Just(14u16), prop_oneof![Just(16u16), Just(100u16), Just(0x8001u16)]),
        ],
    ) {
        let r = Record { epoch: 2, generation: 0, written_at: 0, old_epoch: None, body: restore.to_body(), ignorable: Vec::new() };
        let mut nested = Vec::new();
        push(&mut nested, &[(n, vec![0; 4])]);
        let b = with_fields(&r.encode().unwrap(), &[(outer, nested)]);
        let refused = Some(Element::Field { entry_type: record_type::RESTORE, field: outer });
        prop_assert_eq!(files_verdict(&b), refused);
        prop_assert_eq!(log_verdict(&b), refused);
    }
}

/// F-2: outcome 6 and field 6 are defined, so Amendment 1's form (a 32-byte hash in field 6), or field 6 under
/// another outcome, is an invalid record and no version refusal in either parser; `restated_segment.rs` pins an
/// older binary's refusal.
#[test]
fn outcome_6_and_field_6_are_defined_so_a_malformed_field_6_is_invalid_not_unsupported() {
    for outcome in [6u8, 4] {
        let b = raw(
            record_type::ACKNOWLEDGEMENT,
            &[(3, vec![outcome]), (6, vec![0x5a; 32])],
        );
        assert_eq!(files_verdict(&b), None, "outcome {outcome}");
        assert_eq!(log_verdict(&b), None, "outcome {outcome}");
    }
}
