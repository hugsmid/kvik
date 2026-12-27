//! Unknown critical elements in MANIFEST records (`format.md` A.14, common rules): the log's parser and this crate's
//! refuse the same records as a version refusal; and a file kind no record may name.

mod support;

use std::ops::RangeInclusive;

use kvik_files::catalogue::Tier;
use kvik_files::corruption::Corruption;
use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_files::image::ReadError;
use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::{
    Acknowledgement, Body, EncodeError, FIELD_LEFT_OUT, LeftOut, OUTCOME_REBUILT_IN_PLACE, Publish,
    Record, RecordError, Restated, record_type,
};
use kvik_files::residence::{RELEASED_DEEP, RELEASED_NO_COPY, RESIDES_COLD, Residence};
use kvik_files::restore::{RestoreRecord, RestoredFile};
use kvik_files::tier::{CopyVerified, DeepCopy, TierGone};
use kvik_files::withdrawn::SegmentWithdrawn;
use kvik_log::block::{FLAG_SKIPPABLE, encode_block};
use kvik_log::manifest::{LossCause, ManifestError, read_manifest};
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
        field in prop_oneof![17u16..19, 20u16..100, 101u16..0x8000],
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
        (0u8..=9).prop_map(|c| vec![c]),
        (0u8..=4, 0usize..24, 0u8..=1).prop_map(|(kind, at, set)| {
            let mut v = vec![0u8; 24];
            v[at] = set;
            v[0] = kind;
            v
        }),
        (0usize..104, 0u8..=5).prop_map(|(at, byte)| {
            let mut v =
                compacted(5, FileClass::Current, (1, 9), &[seg_ref(1), seg_ref(2)]).encode();
            v[at] = byte;
            v
        }),
        (6u16..=8, 0u8..=6).prop_map(|(id, c)| {
            let mut v = Vec::new();
            push(&mut v, &[(id, vec![c]), (14, vec![c])]);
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

fn refused(t: u8, field: u16, value: u8) -> Option<Element> {
    Some(Element::FieldValue {
        entry_type: t,
        field,
        value,
    })
}

fn set_byte(body: Body, field: u16, at: usize, byte: u8) -> Vec<u8> {
    set_byte_of(&Record::new(2, 0, 0, body), field, at, byte)
}

/// The encoded record with byte `at` of the value of its first field `field` set to `byte`.
fn set_byte_of(r: &Record, field: u16, at: usize, byte: u8) -> Vec<u8> {
    let mut b = r.encode().unwrap();
    let mut p = 16 + 24;
    while u16::from_le_bytes([b[p], b[p + 1]]) != field {
        let len = usize::from(u16::from_le_bytes([b[p + 2], b[p + 3]]));
        p += 4 + len.next_multiple_of(4);
    }
    b[p + 4 + at] = byte;
    let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
    let mut out = Vec::new();
    encode_block(b[0], b[1], &b[16..16 + len], &mut out).unwrap();
    out
}

fn file_scoped() -> Body {
    let mut l = lost(1, 1, 9, LossCause::Corruption, false);
    l.positions = Some(9);
    Body::LostRange(l)
}

/// Q-7300: read as an invalid record, it would be the corrupt span a rebuild leaves out.
#[test]
fn an_undefined_lost_range_scope_is_refused_by_both_parsers() {
    for scope in [0u8, 1, 3, 0xff] {
        let b = set_byte(file_scoped(), 14, 0, scope);
        let want = refused(record_type::LOST_RANGE, 14, scope);
        assert_eq!(log_verdict(&b), want, "scope {scope}");
        assert_eq!(files_verdict(&b), want, "scope {scope}");
        // Without field 15 as well: a scope to come may count nothing.
        let b = raw(record_type::LOST_RANGE, &[(14, vec![scope])]);
        assert_eq!(log_verdict(&b), want, "scope {scope} alone");
        assert_eq!(files_verdict(&b), want, "scope {scope} alone");
    }
    let b = set_byte(file_scoped(), 14, 0, 2);
    assert_eq!((log_verdict(&b), files_verdict(&b)), (None, None));
}

#[test]
fn an_undefined_lost_range_cause_is_refused_by_both_parsers() {
    for cause in 0..=u8::MAX {
        let b = set_byte(file_scoped(), 7, 0, cause);
        let want = (!(1..=5).contains(&cause))
            .then(|| refused(record_type::LOST_RANGE, 7, cause))
            .flatten();
        assert_eq!(log_verdict(&b), want, "cause {cause}");
        assert_eq!(files_verdict(&b), want, "cause {cause}");
    }
}

/// A field value, a byte of it and the range A.14 defines for that byte.
type Row = (u8, u16, Vec<u8>, usize, RangeInclusive<u8>);

fn rows() -> Vec<Row> {
    use record_type::*;
    let mut rows: Vec<Row> = Vec::new();
    let file = compacted(5, FileClass::Current, (1, 9), &[seg_ref(1), seg_ref(2)]);
    let mut description = |t: u8, field: u16, before: &[u8]| {
        let v = [before, &file.encode()].concat();
        let n = before.len();
        for (at, defined) in [(0, 1..=2), (1, 0..=2), (80, 1..=2), (92, 1..=2)] {
            rows.push((t, field, v.clone(), n + at, defined));
        }
    };
    for (t, field) in [
        (PUBLISH, 1),
        (PUBLISH, 2),
        (SEALED, 1),
        (QUARANTINE, 1),
        (TIER_MOVE, 1),
        (RESIDENCE, 1),
        (RESIDENCE, 3),
        (RESIDENCE, 4),
        (SEGMENT_WITHDRAWN, 1),
    ] {
        description(t, field, &[]);
    }
    description(ACKNOWLEDGEMENT, 6, &[1, 0, 0, 0, 0, 0, 0, 0]);
    let mut tier = vec![0u8; 44];
    tier[0] = 3;
    description(RESTORE, 9, &tier);
    rows.push((RESTORE, 9, [&tier[..], &file.encode()].concat(), 0, 1..=3));

    let mut layout = layout_of(&file);
    layout.name_range = Some(("a".into(), "bc".into()));
    for (at, defined) in [(0, 2..=2), (1, 0..=4), (3, 0..=0)] {
        rows.push((PUBLISH, 3, layout.encode(), at, defined));
    }
    rows.extend((84..88).map(|at| (PUBLISH, 3, layout.encode(), at, 0..=0)));
    let left_out = LeftOut {
        generation: 0,
        file_id: 1,
        positions: 3,
    };
    rows.extend((4..8).map(|at| (PUBLISH, FIELD_LEFT_OUT, left_out.encode(), at, 0..=0)));

    // Epoch 0 and small ids, so that kind 1's bytes are zero where kinds 2 and 3 have reserved ones.
    let finding = Corruption::File {
        file: seg_ref(7),
        epoch: 0,
    };
    for (t, field) in [(ACKNOWLEDGEMENT, 5), (SEGMENT_WITHDRAWN, 2)] {
        let seen = |c: Corruption, at, defined| (t, field, c.encode().to_vec(), at, defined);
        rows.push(seen(finding, 0, 1..=3));
        rows.push(seen(finding, 4, 1..=2));
        rows.extend([1, 2, 3, 5, 6, 7].map(|at| seen(finding, at, 0..=0)));
        rows.extend(
            (1..4)
                .chain(16..24)
                .map(|at| seen(Corruption::Loss((1, 5)), at, 0..=0)),
        );
        rows.extend(
            (1..4)
                .chain(12..24)
                .map(|at| seen(Corruption::Record(12), at, 0..=0)),
        );
    }

    for (t, field, defined) in [
        (LOST_RANGE, 7, 1..=5),
        (LOST_RANGE, 14, 2..=2),
        (RESIDENCE, 2, 1..=4),
        (QUARANTINE, 2, 1..=4),
        (QUARANTINE, 3, 0..=4),
        (TIER_MOVE, 2, 1..=3),
        (TIER_GONE, 1, 2..=2),
    ] {
        rows.push((t, field, vec![0], 0, defined));
    }
    rows
}

#[test]
fn every_undefined_value_of_a_14_is_refused_by_both_parsers() {
    for (t, field, value, at, defined) in rows() {
        for byte in 0..=u8::MAX {
            let mut v = value.clone();
            v[at] = byte;
            let b = raw(t, &[(field, v)]);
            let want = (!defined.contains(&byte))
                .then(|| refused(t, field, byte))
                .flatten();
            let case = format!("type {t:#04x}, field {field}, byte {at} = {byte}");
            assert_eq!(log_verdict(&b), want, "log: {case}");
            assert_eq!(files_verdict(&b), want, "files: {case}");
        }
    }
}

#[test]
fn a_value_whose_length_is_wrong_is_invalid_and_not_a_version_refusal() {
    for (t, field, value, at, defined) in rows() {
        let mut v = value.clone();
        v[at] = 0xff;
        assert!(!defined.contains(&0xff));
        v.push(0);
        let b = raw(t, &[(field, v)]);
        let case = format!("type {t:#04x}, field {field}, byte {at}");
        assert_eq!(log_verdict(&b), None, "log: {case}");
        assert_eq!(files_verdict(&b), None, "files: {case}");
    }
}

/// Q-12977: a reserved byte or flag bit that A.14 gives no check stays unread.
#[test]
fn reserved_bytes_with_no_check_in_a_14_are_not_read() {
    let file = compacted(5, FileClass::Current, (1, 9), &[seg_ref(1), seg_ref(2)]);
    let publish = || {
        Body::Publish(Publish {
            published: vec![file.clone()],
            ..Default::default()
        })
    };
    let want = Record::new(2, 0, 0, publish());
    for (at, byte) in [(2, 0xff), (3, 9), (76, 9), (79, 9), (81, 9), (95, 9)] {
        let b = set_byte(publish(), 1, at, byte);
        assert_eq!(log_verdict(&b), None, "byte {at}");
        let len = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
        let read = Record::decode(b[0], false, &b[16..16 + len]);
        assert_eq!(read.as_ref(), Ok(&want), "byte {at}");
    }
}

#[test]
fn an_undefined_value_in_a_nested_lost_range_names_the_outer_field() {
    let nested = |fields: &[(u16, Vec<u8>)]| {
        let mut v = Vec::new();
        push(&mut v, fields);
        v.resize(v.len().next_multiple_of(4), 0);
        v
    };
    for outer in [6u16, 8, 14] {
        for (cause, undefined) in [(0u8, true), (1, false), (5, false), (6, true)] {
            let list = nested(&[(4, vec![0; 8]), (7, vec![cause])]);
            let b = raw(record_type::RESTORE, &[(outer, list)]);
            let want = undefined
                .then(|| refused(record_type::RESTORE, outer, cause))
                .flatten();
            assert_eq!(log_verdict(&b), want, "field {outer}, cause {cause}");
            assert_eq!(files_verdict(&b), want, "field {outer}, cause {cause}");
        }
    }
    for scope in [1u8, 2, 3] {
        let list = nested(&[(7, vec![1]), (14, vec![scope]), (15, vec![0; 8])]);
        let b = raw(record_type::RESTORE, &[(14, list)]);
        let want = (scope != 2)
            .then(|| refused(record_type::RESTORE, 14, scope))
            .flatten();
        assert_eq!(log_verdict(&b), want, "scope {scope}");
        assert_eq!(files_verdict(&b), want, "scope {scope}");
    }
}

/// Segments 1 and 2 sealed, compacted file 5 over segment 1, a lost range of that file under scope 3, which A.14 does
/// not define, and an empty record: read as invalid, the lost range would be a corrupt span.
fn unknown_lost_scope() -> (Vec<u8>, u64) {
    let (a, b) = (segment(1, 1, 10), segment(2, 11, 20));
    let file = compacted(5, FileClass::Current, (1, 10), &[seg_ref(1)]);
    let mut loss = lost(1, 1, 10, LossCause::Corruption, false);
    loss.file_id = 5;
    loss.offset = 0;
    loss.positions = Some(10);
    let publish = Publish {
        layouts: vec![layout_of(&file)],
        published: vec![file],
        ..Default::default()
    };
    let mut m = manifest_bytes(&[
        Record::new(1, 0, T0, Body::Sealed(vec![a, b])),
        Record::new(2, 0, T0 + 1, Body::Publish(publish)),
    ]);
    let at = m.len() as u64;
    let r = Record::new(3, 0, T0 + 2, Body::LostRange(loss));
    m.extend(set_byte_of(&r, 14, 0, 3));
    m.extend(Record::new(4, 0, T0 + 3, Body::Empty).encode().unwrap());
    (m, at)
}

#[test]
fn the_unknown_lost_scope_golden_manifest_is_refused_at_its_record_by_both_parsers() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/unknown-lost-scope.manifest");
    let (bytes, offset) = unknown_lost_scope();
    if std::env::var_os("KVIK_BLESS_GOLDEN").is_some() {
        std::fs::write(&path, &bytes).unwrap();
    }
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let want = FormatError::Unsupported {
        offset,
        element: refused(record_type::LOST_RANGE, 14, 3).unwrap(),
    };
    assert_eq!(
        read_manifest(&bytes, &STORE_ID),
        Err(ManifestError::Unsupported(want.clone()))
    );
    match kvik_files::image::read(&bytes, &STORE_ID) {
        Err(ReadError::Unsupported(e)) => assert_eq!(e, want),
        other => panic!("{other:?}"),
    }
}

/// The golden manifests that hold a value this version refuses, on purpose.
const REFUSED_GOLDENS: [&str; 1] = ["unknown-lost-scope.manifest"];

#[test]
fn every_golden_manifest_opens_as_before() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let mut read = 0;
    for e in std::fs::read_dir(dir).unwrap() {
        let path = e.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if !name.ends_with(".manifest") {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let log = matches!(
            read_manifest(&bytes, &STORE_ID),
            Err(ManifestError::Unsupported(_))
        );
        let files = matches!(
            kvik_files::image::read(&bytes, &STORE_ID),
            Err(ReadError::Unsupported(_))
        );
        let refused = REFUSED_GOLDENS.contains(&name.as_str());
        assert_eq!((log, files), (refused, refused), "{name}");
        read += 1;
    }
    assert!(read > 10, "{read} golden manifests");
}

/// Every finding and lost range a writer can record, the bucket's (reason 4, cause 3) included.
#[test]
fn every_reason_and_cause_a_writer_records_is_read_back_by_both_parsers() {
    let seen = |d: FileDescription, reason, copy_tried| {
        let q = Quarantine {
            file: d,
            reason,
            copy_tried,
        };
        q.to_body()
    };
    let mut bodies = vec![Body::Empty, Body::Sealed(vec![segment(1, 1, 9)])];
    for reason in [
        Reason::DamagedOnHot,
        Reason::DamagedOnCold,
        Reason::DamagedInDeep,
        Reason::LostInBucket,
    ] {
        for tried in [
            CopyTried::None,
            CopyTried::Hot,
            CopyTried::Cold,
            CopyTried::Deep,
            CopyTried::Mirror,
        ] {
            bodies.push(seen(segment(1, 1, 9), reason, tried));
            bodies.push(seen(
                compacted(2, FileClass::Current, (1, 9), &[seg_ref(1)]),
                reason,
                tried,
            ));
        }
    }
    let causes = [
        LossCause::Corruption,
        LossCause::TruncatedTail,
        LossCause::LostInBucket,
        LossCause::InvalidContent,
        LossCause::Unknown,
    ];
    for cause in causes {
        let identity = bodies.len() as u64 + 1;
        bodies.push(Body::LostRange(lost(identity, 1, 9, cause, false)));
    }
    let records: Vec<Record> = (1..)
        .zip(bodies)
        .map(|(epoch, b)| Record::new(epoch, 0, T0, b))
        .collect();
    let bytes = manifest_bytes(&records);

    let image = kvik_files::image::read(&bytes, &STORE_ID).unwrap();
    assert!(image.records().eq(&records));
    let log = read_manifest(&bytes, &STORE_ID).unwrap();
    assert_eq!(log.records.len(), records.len());
    let read: Vec<LossCause> = log
        .records
        .iter()
        .filter_map(|r| Some(r.lost.as_ref()?.cause))
        .collect();
    assert_eq!(read, causes);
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
        log_loss_acks: Vec::new(),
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

/// Q-13177, `format.md` A.14 File description: a record naming an unknown file kind is a version refusal, so a label
/// part (kind 18) named in one would shut an older binary out of the store.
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
            let named = with_description(&block, good, &bad);
            for verdict in [log_verdict(&named), files_verdict(&named)] {
                assert!(
                    matches!(
                        verdict,
                        Some(Element::FieldValue {
                            value: LABEL_PART,
                            ..
                        })
                    ),
                    "{what}: {verdict:?}"
                );
            }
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
