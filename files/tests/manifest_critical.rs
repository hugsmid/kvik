//! Unknown critical elements in MANIFEST records (`format.md` A.14, common rules): the log's parser and this crate's
//! refuse the same records as a version refusal; and a file kind no record may name.

mod support;

use kvik_files::catalogue::Tier;
use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{
    Acknowledgement, Body, EncodeError, OUTCOME_REBUILT_IN_PLACE, Publish, Record, RecordError,
    Restated, record_type,
};
use kvik_files::residence::{RELEASED_DEEP, RELEASED_NO_COPY, RESIDES_COLD, Residence};
use kvik_files::restore::{RestoreRecord, RestoredFile};
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::block::{FLAG_SKIPPABLE, encode_block};
use kvik_log::manifest::{ManifestError, read_manifest};
use kvik_log::mark::ResetStamp;
use kvik_log::{Element, FormatError};
use proptest::prelude::*;
use support::*;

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

fn record_types() -> impl Strategy<Value = u8> {
    prop_oneof![
        Just(record_type::EMPTY),
        Just(record_type::PUBLISH),
        Just(record_type::SEALED),
        Just(record_type::LOST_RANGE),
        Just(record_type::ACKNOWLEDGEMENT),
        Just(record_type::REBUILD),
        0x25u8..=0x2A,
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

/// Who refuses a description of an unknown file kind: `Record::encode`, or for these fields only the reader.
#[derive(Clone, Copy, PartialEq)]
enum Refuses {
    Encoder,
    Reader,
}

/// Each record that carries a file description, naming `d`.
fn records_naming(d: &FileDescription) -> Vec<(&'static str, Refuses, Body)> {
    use Refuses::*;
    let copy = DeepCopy {
        size: 9,
        sha256: [7; 32],
        restatement: 0,
    };
    let publish = |published, retired| {
        Body::Publish(Publish {
            published,
            retired,
            ..Publish::default()
        })
    };
    let residence = |residence| {
        let segments = vec![d.clone()];
        Residence {
            segments,
            residence,
        }
        .to_body()
    };
    let restore = RestoreRecord {
        generation: 1,
        stamp: ResetStamp {
            sequence: 1,
            nonce: 5,
        },
        source_generation: 0,
        restored_end: (0, 9),
        carried_ends: vec![],
        losses: vec![],
        acknowledgements: vec![],
        entry_losses: vec![],
        files: vec![RestoredFile {
            description: d.clone(),
            tier: Tier::Hot,
            copy: copy.clone(),
        }],
        file_losses: vec![],
        file_loss_acks: vec![],
        drill: false,
    };
    let mut v = vec![
        ("0x21 field 1", Encoder, publish(vec![d.clone()], vec![])),
        ("0x25 field 9", Encoder, restore.to_body()),
        (
            "0x26 field 1",
            Reader,
            Quarantine {
                file: d.clone(),
                reason: Reason::DamagedOnHot,
                copy_tried: CopyTried::None,
            }
            .to_body(),
        ),
        (
            "0x27 field 1",
            Encoder,
            CopyVerified {
                file: d.clone(),
                tier: Tier::Deep,
                copy,
            }
            .to_body(),
        ),
        ("0x29 field 3", Encoder, residence(RESIDES_COLD)),
    ];
    if d.inputs.is_empty() {
        v.extend([
            ("0x22 field 1", Encoder, Body::Sealed(vec![d.clone()])),
            (
                "0x24 field 6",
                Reader,
                Body::Acknowledgement(Acknowledgement {
                    outcome: Some(OUTCOME_REBUILT_IN_PLACE),
                    restated: Some(Restated {
                        restatement: 1,
                        description: d.clone(),
                    }),
                    ..Acknowledgement::default()
                }),
            ),
            ("0x29 field 1", Encoder, residence(RELEASED_NO_COPY)),
            ("0x29 field 4", Encoder, residence(RELEASED_DEEP)),
        ]);
    } else {
        v.push(("0x21 field 2", Encoder, publish(vec![], vec![d.clone()])));
    }
    v
}

fn read_back(block: &[u8]) -> Result<(), RecordError> {
    let len = u32::from_le_bytes(block[4..8].try_into().unwrap()) as usize;
    let body = &block[16..16 + len];
    let r = Record::decode(block[0], block[1] & FLAG_SKIPPABLE != 0, body)?;
    Quarantine::from_body(&r.body).transpose().map(|_| ())
}

/// `block` with the description `from` it holds replaced by `to`, of the same length, and valid checksums.
fn with_description(block: &[u8], from: &FileDescription, to: &FileDescription) -> Vec<u8> {
    let len = u32::from_le_bytes(block[4..8].try_into().unwrap()) as usize;
    let mut body = block[16..16 + len].to_vec();
    let (from, to) = (from.encode(), to.encode());
    let at = body.windows(from.len()).position(|w| w == from).unwrap();
    body[at..at + from.len()].copy_from_slice(&to);
    let mut out = Vec::new();
    encode_block(block[0], block[1], &body, &mut out).unwrap();
    out
}

/// Q-13177, `format.md` A.14 File description: a reader takes a record naming an unknown file kind as invalid, so a
/// label part (kind 18) named in one would read as a corrupt manifest, not as a version refusal.
#[test]
fn a_manifest_record_naming_kind_18_is_never_written() {
    const LABEL_PART: u8 = 18;
    let segment = segment(1, 1, 9);
    let file = compacted(1, FileClass::Current, (1, 9), &[seg_ref(1), comp_ref(2)]);
    let of_kind_18 = |d: &FileDescription| FileDescription {
        kind: LABEL_PART,
        ..d.clone()
    };
    let mut with_input = file.clone();
    assert_eq!(with_input.inputs[1].kind, kind::COMPACTED);
    with_input.inputs[1].kind = LABEL_PART;
    for (good, bad) in [
        (&segment, of_kind_18(&segment)),
        (&file, of_kind_18(&file)),
        (&file, with_input),
    ] {
        for ((what, refuses, valid), (_, _, naming)) in
            records_naming(good).into_iter().zip(records_naming(&bad))
        {
            let block = Record::new(2, 0, T0, valid).encode().unwrap();
            assert_eq!(read_back(&block), Ok(()), "{what}");
            let written = Record::new(2, 0, T0, naming).encode();
            match refuses {
                Refuses::Encoder => assert!(
                    matches!(written, Err(EncodeError::Invalid(_))),
                    "{what}: {written:?}"
                ),
                Refuses::Reader => assert!(written.is_ok(), "{what}: {written:?}"),
            }
            let read = read_back(&with_description(&block, good, &bad));
            assert!(
                matches!(read, Err(RecordError::Invalid(_))),
                "{what}: {read:?}"
            );
        }
    }
}

/// `format.md` A.14 Restore: fields 17 and 18 are reserved for a partial restore.
#[test]
fn the_restore_records_reserved_fields_17_and_18_are_a_version_refusal() {
    for field in [17u16, 18] {
        let b = raw(record_type::RESTORE, &[(field, vec![0; 4])]);
        let refused = Some(Element::Field {
            entry_type: record_type::RESTORE,
            field,
        });
        assert_eq!(log_verdict(&b), refused);
        assert_eq!(files_verdict(&b), refused);
    }
}
