//! Entry type 10, the label change (`format.md` A.6): the golden vector, every check in the keeping decoder and in
//! `check`, the encoder round trip, and the encoded length against the model's `LabelEntry::bytes` (Q-1022).

mod support;

use kvik_log::entries::{EntriesBlock, Entry, Label, LabelOp, entry_type};
use kvik_log::{BodyError, ContentError, Element};
use kvik_model::labels::{Effective, LabelEntry, LabelItem};
use kvik_model::types::{Position, SeriesId};
use proptest::prelude::*;
use support::checks::Fields;
use support::*;

const LABEL: u8 = entry_type::LABEL;

fn hex(s: &str) -> Vec<u8> {
    let s: String = s.split_whitespace().collect();
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn item(op: u8, key: &[u8], value: &[u8]) -> (u16, Vec<u8>) {
    let mut v = vec![op, key.len() as u8];
    v.extend_from_slice(key);
    v.extend_from_slice(value);
    (70, v)
}

fn base() -> Fields {
    vec![(1, 9u32.to_le_bytes().to_vec()), item(1, b"group", b"a1")]
}

/// Both decoders' verdict on one type 10 entry, which must agree.
fn verdict(fields: Fields) -> Result<EntriesBlock, BodyError> {
    let body = entries_body(1, T0, &[(LABEL, fields)]);
    let kept = EntriesBlock::decode(&body);
    assert_eq!(
        EntriesBlock::check(&body),
        kept.as_ref().map(|_| ()).map_err(Clone::clone),
        "check and decode agree"
    );
    kept
}

fn bad70() -> Result<EntriesBlock, BodyError> {
    Err(BodyError::Invalid(ContentError::Field {
        entry: 0,
        field: 70,
    }))
}

fn unknown_op(op: u8) -> Result<EntriesBlock, BodyError> {
    Err(BodyError::Unsupported(Element::FieldValue {
        entry_type: LABEL,
        field: 70,
        value: op,
    }))
}

const VECTOR: &str = "0a000000 3c000000 0100040009000000 1400080000ca9a3b00000000 \
                      46000900010567726f75706131000000 4600050002036f6c64000000 \
                      460005000303746d70000000 00000000";

fn vector_label() -> Label {
    Label {
        id: 9,
        from: Some(1_000_000_000),
        items: vec![
            ("group".into(), LabelOp::Set("a1".into())),
            ("old".into(), LabelOp::Remove),
            ("tmp".into(), LabelOp::Withdraw),
        ],
    }
}

#[test]
fn golden_vector_of_format_a6_decodes_and_encodes_byte_for_byte() {
    let entry = hex(VECTOR);
    let mut body = vec![0u8; 24];
    kvik_log::body::DataPrefix {
        first_sequence: 1,
        received_at: T0,
        count: 1,
    }
    .write(&mut body);
    body.extend_from_slice(&entry);
    let b = EntriesBlock::decode_canonical(&body).unwrap();
    assert_eq!(b.entries, vec![Entry::Label(vector_label())]);
    assert_eq!(b.encode().unwrap(), body);
    assert_eq!(b.entries[0].encoded_len(), entry.len() as u64);
    assert_eq!(model_bytes(&vector_label()), 72);
}

#[test]
fn absent_field_20_is_always_and_zero_length_field_20_is_invalid() {
    let b = verdict(base()).unwrap();
    assert!(matches!(&b.entries[0], Entry::Label(l) if l.from.is_none()));
    let mut f = base();
    f.insert(1, (20, vec![]));
    assert_eq!(
        verdict(f),
        Err(BodyError::Invalid(ContentError::Field {
            entry: 0,
            field: 20
        }))
    );
    let mut f = base();
    f.insert(1, (20, vec![0; 4]));
    assert_eq!(
        verdict(f),
        Err(BodyError::Invalid(ContentError::Field {
            entry: 0,
            field: 20
        }))
    );
}

#[test]
fn a_key_twice_is_invalid_even_with_different_ops() {
    let mut f = base();
    f.push(item(2, b"group", b""));
    assert_eq!(verdict(f), bad70());
    let mut f = base();
    f.push(item(1, b"other", b"x"));
    f.push(item(3, b"other", b""));
    assert_eq!(verdict(f), bad70());
}

#[test]
fn an_unknown_op_is_a_version_refusal_even_after_an_invalid_item() {
    for op in [0u8, 4, 0x80, 0xff] {
        let mut f = base();
        f.push(item(op, b"k", b"v"));
        assert_eq!(verdict(f), unknown_op(op));
        let f = vec![
            (1, 9u32.to_le_bytes().to_vec()),
            item(1, b"BAD", b""),
            item(op, b"k", b""),
        ];
        assert_eq!(verdict(f), unknown_op(op));
    }
}

/// Q-11537: the version refusal comes before fields 1 and 20 are judged.
#[test]
fn an_unknown_op_is_a_version_refusal_before_an_invalid_field_1_or_20() {
    let mut f = base();
    f.insert(1, (20, vec![]));
    f.push(item(4, b"other", b""));
    assert_eq!(verdict(f), unknown_op(4));
    assert_eq!(
        verdict(vec![(1, vec![0; 2]), item(4, b"k", b"")]),
        unknown_op(4)
    );
    assert_eq!(verdict(vec![item(4, b"k", b"")]), unknown_op(4));
}

#[test]
fn key_grammar_and_value_rule_are_checked() {
    let long_key = vec![b'k'; 64];
    let ok_key = vec![b'k'; 63];
    let long_value = vec![b'v'; 256];
    let ok_value = vec![b'v'; 255];
    let bad: [(u8, &[u8], &[u8]); 13] = [
        (1, b"", b"v"),
        (1, b"Group", b"v"),
        (1, b"1group", b"v"),
        (1, b"_group", b"v"),
        (1, b"gr-oup", b"v"),
        (1, &long_key, b"v"),
        (1, b"group", b""),
        (1, b"group", &long_value),
        (1, b"group", b"a\nb"),
        (1, b"group", b"a\x7fb"),
        (1, b"group", b"\xff"),
        (2, b"group", b"v"),
        (3, b"group", b"v"),
    ];
    for (op, k, v) in bad {
        let f = vec![(1, 9u32.to_le_bytes().to_vec()), item(op, k, v)];
        assert_eq!(verdict(f), bad70(), "op {op} key {k:?} value {v:?}");
    }
    let good: [(u8, &[u8], &[u8]); 5] = [
        (1, &ok_key, &ok_value),
        (1, b"g_1", "€ é".as_bytes()),
        (1, b"site", b"reserved keys are a call rule"),
        (2, b"z", b""),
        (3, b"z9", b""),
    ];
    for (op, k, v) in good {
        let f = vec![(1, 9u32.to_le_bytes().to_vec()), item(op, k, v)];
        assert!(verdict(f).is_ok(), "op {op} key {k:?}");
    }
}

#[test]
fn item_framing_count_and_id_are_checked() {
    let id = (1, 9u32.to_le_bytes().to_vec());
    for v in [vec![], vec![1], vec![1, 6, b'g', b'r']] {
        assert_eq!(verdict(vec![id.clone(), (70, v)]), bad70());
    }
    assert_eq!(
        verdict(vec![id.clone()]),
        Err(BodyError::Invalid(ContentError::FieldPresence {
            entry: 0,
            field: 70
        }))
    );
    let keys: Vec<String> = (0..65).map(|i| format!("k{i}")).collect();
    let mut f = vec![id.clone()];
    f.extend(keys[..64].iter().map(|k| item(2, k.as_bytes(), b"")));
    assert!(verdict(f.clone()).is_ok());
    f.push(item(2, keys[64].as_bytes(), b""));
    assert_eq!(verdict(f), bad70());
    assert_eq!(
        verdict(vec![item(2, b"k", b"")]),
        Err(BodyError::Invalid(ContentError::FieldPresence {
            entry: 0,
            field: 1
        }))
    );
    assert_eq!(
        verdict(vec![(1, vec![0; 2]), item(2, b"k", b"")]),
        Err(BodyError::Invalid(ContentError::Field {
            entry: 0,
            field: 1
        }))
    );
}

#[test]
fn fields_other_than_1_20_70_are_refused_and_70_is_no_other_types_field() {
    let mut f = base();
    f.insert(1, (2, b"name".to_vec()));
    assert_eq!(
        verdict(f),
        Err(BodyError::Unsupported(Element::Field {
            entry_type: LABEL,
            field: 2
        }))
    );
    let mut f = base();
    f.push((0x8001, vec![1]));
    assert!(verdict(f).is_ok(), "an ignorable field is skipped");
    assert_eq!(
        EntriesBlock::decode(&entries_body(1, T0, &[(5, vec![item(1, b"k", b"v")])])),
        Err(BodyError::Unsupported(Element::Field {
            entry_type: 5,
            field: 70
        }))
    );
}

#[test]
fn an_unknown_critical_type_11_is_still_refused() {
    let body = entries_body(1, T0, &[(11, base())]);
    assert_eq!(
        EntriesBlock::decode(&body),
        Err(BodyError::Unsupported(Element::EntryType(11)))
    );
    assert_eq!(
        EntriesBlock::check(&body),
        Err(BodyError::Unsupported(Element::EntryType(11)))
    );
}

#[test]
fn the_encoder_refuses_an_invalid_label() {
    let mut l = vector_label();
    l.items.push(("group".into(), LabelOp::Remove));
    let refused = |l: Label| {
        EntriesBlock {
            first_sequence: 1,
            received_at: T0,
            entries: vec![Entry::Label(l)],
        }
        .encode()
        .is_err()
    };
    assert!(refused(l));
    assert!(refused(Label {
        items: vec![],
        ..vector_label()
    }));
    assert!(refused(Label {
        items: vec![("k".repeat(300), LabelOp::Remove)],
        ..vector_label()
    }));
    assert!(refused(Label {
        items: vec![("k".into(), LabelOp::Set(String::new()))],
        ..vector_label()
    }));
}

fn model_bytes(l: &Label) -> u64 {
    LabelEntry {
        position: Position::new(0, 1),
        recorded_at: 0,
        series: SeriesId(l.id),
        from: l.from.map_or(Effective::Always, Effective::At),
        items: l
            .items
            .iter()
            .map(|(k, op)| {
                let item = match op {
                    LabelOp::Set(v) => LabelItem::Set(v.clone()),
                    LabelOp::Remove => LabelItem::Remove,
                    LabelOp::Withdraw => LabelItem::Withdraw,
                };
                (k.clone(), item)
            })
            .collect(),
    }
    .bytes()
}

fn key() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_]{0,62}"
}

fn op() -> impl Strategy<Value = LabelOp> {
    prop_oneof![
        "[^\\x00-\\x1f\\x7f]{1,60}".prop_map(LabelOp::Set),
        Just(LabelOp::Remove),
        Just(LabelOp::Withdraw),
    ]
}

fn label() -> impl Strategy<Value = Label> {
    (
        any::<u32>(),
        proptest::option::of(any::<i64>()),
        proptest::collection::btree_map(key(), op(), 1..=64),
        any::<u64>(),
    )
        .prop_map(|(id, from, items, shuffle)| {
            let mut items: Vec<_> = items.into_iter().collect();
            let n = items.len();
            items.rotate_left((shuffle % n as u64) as usize);
            Label { id, from, items }
        })
}

proptest! {
    #[test]
    fn every_valid_label_round_trips_and_its_length_is_the_models(l in label()) {
        let b = EntriesBlock {
            first_sequence: 1,
            received_at: T0,
            entries: vec![Entry::Label(l.clone())],
        };
        let body = b.encode().unwrap();
        prop_assert_eq!(EntriesBlock::decode_canonical(&body).unwrap(), b.clone());
        prop_assert_eq!(EntriesBlock::check(&body), Ok(()));
        prop_assert_eq!(body.len() as u64 - 24, model_bytes(&l));
        prop_assert_eq!(b.entries[0].encoded_len(), model_bytes(&l));
    }

    #[test]
    fn check_and_decode_agree_on_every_mutated_label_body(
        l in label(),
        at in any::<prop::sample::Index>(),
        byte in any::<u8>(),
    ) {
        let mut body = EntriesBlock {
            first_sequence: 1,
            received_at: T0,
            entries: vec![Entry::Label(l)],
        }
        .encode()
        .unwrap();
        let i = 24 + at.index(body.len() - 24);
        body[i] = byte;
        let kept = EntriesBlock::decode(&body);
        prop_assert_eq!(EntriesBlock::check(&body), kept.as_ref().map(|_| ()).map_err(Clone::clone));
        // An unknown ignorable type decodes as `Entry::Ignored`, which `encode` refuses by design.
        if let Ok(b) = kept
            && !b.entries.iter().any(|e| matches!(e, Entry::Ignored { .. }))
        {
            prop_assert!(b.encode().is_ok());
        }
    }

    #[test]
    fn the_label_fuzz_entry_holds_on_mutated_and_random_fields(
        l in label(),
        edits in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..6),
        random in prop::collection::vec(any::<u8>(), 0..64),
    ) {
        let body = EntriesBlock {
            first_sequence: 1,
            received_at: T0,
            entries: vec![Entry::Label(l)],
        }
        .encode()
        .unwrap();
        let len = u32::from_le_bytes(body[28..32].try_into().unwrap()) as usize;
        let mut fields = body[32..32 + len].to_vec();
        for (at, v) in edits {
            let i = at.index(fields.len());
            fields[i] = v;
        }
        kvik_log::fuzz::decode_label(&fields);
        kvik_log::fuzz::decode_label(&random);
    }
}

#[test]
fn an_ignorable_type_byte_on_a_label_body_decodes_as_one_ignored_entry_and_check_agrees() {
    let mut body = EntriesBlock {
        first_sequence: 1,
        received_at: T0,
        entries: vec![Entry::Label(Label {
            id: 0,
            from: None,
            items: vec![("a".into(), LabelOp::Set("A".into()))],
        })],
    }
    .encode()
    .unwrap();
    body[24] = 0x8b;
    let b = EntriesBlock::decode(&body).unwrap();
    assert_eq!(b.entries, vec![Entry::Ignored { count: 1 }]);
    assert_eq!(EntriesBlock::check(&body), Ok(()));
}

#[test]
fn a_registry_file_holding_a_label_change_is_invalid() {
    use kvik_log::registry::{RegistryError, RegistryFile, decode, encode};
    let alias = Entry::Alias {
        id: 1,
        name: "a/b/c".into(),
    };
    let file = |entries| RegistryFile {
        generation: 0,
        through: 3,
        max_series_id: 9,
        entries,
    };
    let ok = encode(&file(vec![(2, 10, alias.clone())]), [1; 16], 7, 10).unwrap();
    assert!(decode(&ok, &[1; 16]).is_ok());
    let with_label = file(vec![(2, 10, alias), (3, 10, Entry::Label(vector_label()))]);
    let bytes = encode(&with_label, [1; 16], 7, 10).unwrap();
    assert!(matches!(
        decode(&bytes, &[1; 16]),
        Err(RegistryError::Invalid(_))
    ));
}
