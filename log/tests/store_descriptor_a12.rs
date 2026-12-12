//! `format.md` A.12 clauses on the store descriptor (`STORE`), one test each.

use kvik_log::block::{FLAG_SKIPPABLE, encode_block};
use kvik_log::header::{FileHeader, kind};
use kvik_log::store::{StoreDescriptor, StoreError};
use kvik_log::{Element, FormatError};

fn field(out: &mut Vec<u8>, id: u16, value: &[u8]) {
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&(value.len() as u16).to_le_bytes());
    out.extend_from_slice(value);
    out.resize(out.len().div_ceil(4) * 4, 0);
}

fn file(blocks: &[(u8, u8, Vec<u8>)]) -> Vec<u8> {
    let mut out = FileHeader::new(kind::STORE, 0, 0, 1, [7; 16])
        .encode()
        .to_vec();
    for (t, flags, body) in blocks {
        encode_block(*t, *flags, body, &mut out).unwrap();
    }
    out
}

fn body(fields: &[(u16, &[u8])]) -> Vec<u8> {
    let mut b = Vec::new();
    for (id, v) in fields {
        field(&mut b, *id, v);
    }
    b
}

fn good() -> Vec<u8> {
    body(&[(1, b"Etc/UTC"), (2, b"2026a")])
}

fn corrupt(bytes: &[u8]) -> &'static str {
    match StoreDescriptor::decode(bytes) {
        Err(StoreError::Corrupt(why)) => why,
        other => panic!("expected Corrupt, got {other:?}"),
    }
}

fn unsupported_block(bytes: &[u8]) -> u8 {
    match StoreDescriptor::decode(bytes) {
        Err(StoreError::Unsupported {
            error:
                FormatError::Unsupported {
                    element: Element::BlockType(t),
                    ..
                },
            ..
        }) => t,
        other => panic!("expected Unsupported, got {other:?}"),
    }
}

#[test]
fn a_well_formed_descriptor_decodes() {
    let d = StoreDescriptor::decode(&file(&[(1, 0, good())])).unwrap();
    assert_eq!(
        (d.site_zone.as_str(), d.tzdata.as_str()),
        ("Etc/UTC", "2026a")
    );
}

#[test]
fn an_unknown_non_skippable_block_in_place_of_the_body_is_unsupported() {
    assert_eq!(unsupported_block(&file(&[(0x7e, 0, good())])), 0x7e);
}

#[test]
fn an_unknown_skippable_block_in_place_of_the_body_is_corrupt() {
    assert_eq!(
        corrupt(&file(&[(0x7e, FLAG_SKIPPABLE, good())])),
        "block type"
    );
}

#[test]
fn one_block_a_trailing_non_skippable_block_is_unsupported() {
    assert_eq!(
        unsupported_block(&file(&[(1, 0, good()), (0x7e, 0, vec![0; 8])])),
        0x7e
    );
}

#[test]
fn a_trailing_skippable_block_is_skipped_so_a_later_minor_can_add_one() {
    let two = file(&[
        (1, 0, good()),
        (0x7e, FLAG_SKIPPABLE, vec![0; 8]),
        (0x7f, FLAG_SKIPPABLE, vec![1; 12]),
    ]);
    assert_eq!(
        StoreDescriptor::decode(&two).unwrap(),
        StoreDescriptor::decode(&file(&[(1, 0, good())])).unwrap()
    );
}

#[test]
fn a_non_skippable_block_after_a_skippable_one_is_unsupported() {
    let f = file(&[
        (1, 0, good()),
        (0x7e, FLAG_SKIPPABLE, vec![0; 8]),
        (0x7f, 0, vec![0; 8]),
    ]);
    assert_eq!(unsupported_block(&f), 0x7f);
}

#[test]
fn a_second_descriptor_block_after_a_skippable_one_is_corrupt() {
    let f = file(&[
        (1, 0, good()),
        (0x7e, FLAG_SKIPPABLE, vec![0; 8]),
        (1, 0, good()),
    ]);
    assert_eq!(corrupt(&f), "one block");
}

#[test]
fn damage_after_a_skippable_block_is_corrupt() {
    let mut f = file(&[(1, 0, good()), (0x7e, FLAG_SKIPPABLE, vec![0; 8])]);
    f.extend_from_slice(&[0; 8]);
    assert_eq!(corrupt(&f), "one block");
}

#[test]
fn one_block_a_second_descriptor_block_is_corrupt() {
    assert_eq!(
        corrupt(&file(&[(1, 0, good()), (1, 0, good())])),
        "one block"
    );
}

#[test]
fn one_block_trailing_bytes_past_the_padding_are_corrupt() {
    let mut f = file(&[(1, 0, good())]);
    f.extend_from_slice(&[0; 8]);
    assert_eq!(corrupt(&f), "one block");
}

#[test]
fn field_order_ascending_ids_are_required() {
    let b = body(&[(2, b"2026a"), (1, b"Etc/UTC")]);
    assert_eq!(corrupt(&file(&[(1, 0, b)])), "field order");
}

#[test]
fn field_order_an_ignorable_field_before_a_critical_one_is_corrupt() {
    let b = body(&[(1, b"Etc/UTC"), (0x8001, b"v"), (2, b"2026a")]);
    assert_eq!(corrupt(&file(&[(1, 0, b)])), "field order");
}

#[test]
fn no_duplicate_fields_a_repeated_site_zone_is_corrupt() {
    let b = body(&[(1, b"Etc/UTC"), (1, b"Etc/UTC"), (2, b"2026a")]);
    assert_eq!(corrupt(&file(&[(1, 0, b)])), "field order");
}

#[test]
fn no_duplicate_fields_a_repeated_ignorable_field_is_corrupt() {
    let b = body(&[
        (1, b"Etc/UTC"),
        (2, b"2026a"),
        (0x8001, b"a"),
        (0x8001, b"b"),
    ]);
    assert_eq!(corrupt(&file(&[(1, 0, b)])), "field order");
}

#[test]
fn tzdata_must_be_ascii() {
    let b = body(&[(1, b"Etc/UTC"), (2, "2026é".as_bytes())]);
    assert!(corrupt(&file(&[(1, 0, b)])).starts_with("tzdata"));
}

#[test]
fn tzdata_is_at_most_15_bytes() {
    let ok = body(&[(1, b"Etc/UTC"), (2, &[b'a'; 15])]);
    assert!(StoreDescriptor::decode(&file(&[(1, 0, ok)])).is_ok());
    let long = body(&[(1, b"Etc/UTC"), (2, &[b'a'; 16])]);
    assert!(corrupt(&file(&[(1, 0, long)])).starts_with("tzdata"));
}

#[test]
fn site_zone_is_at_most_63_bytes() {
    let ok = body(&[(1, &[b'a'; 63]), (2, b"2026a")]);
    assert!(StoreDescriptor::decode(&file(&[(1, 0, ok)])).is_ok());
    let long = body(&[(1, &[b'a'; 64]), (2, b"2026a")]);
    assert!(corrupt(&file(&[(1, 0, long)])).starts_with("site zone"));
}

#[test]
fn site_zone_and_tzdata_may_be_empty_as_the_bounds_are_at_most() {
    let b = body(&[(1, b""), (2, b"")]);
    let d = StoreDescriptor::decode(&file(&[(1, 0, b)])).unwrap();
    assert_eq!((d.site_zone.as_str(), d.tzdata.as_str()), ("", ""));
}
