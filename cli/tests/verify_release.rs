//! `kvik verify` on quarantine (`0x26`) and residence (`0x29`) manifest records (format.md A.14).

mod verify_support;

use kvik_files::quarantine::{CopyTried, Quarantine, Reason};
use kvik_files::record::record_type;
use kvik_files::residence::{RELEASED_NO_COPY, Residence};
use kvik_log::block::BLOCK_HEADER_LEN;
use verify_support::*;

fn kvl2_description(g: &GoldenStore) -> FileDescription {
    FileDescription {
        kind: man_kind::LOG_SEGMENT,
        class: FileClass::None,
        generation: 0,
        file_id: 2,
        range: Some(((0, 4), (0, 4))),
        hash: Sha256::digest(g.read("log/00000000-0000000000000002.kvl")).into(),
        inputs: Vec::new(),
    }
}

fn append_record(g: &GoldenStore, body: ManBody) {
    let mut man = g.read("MANIFEST");
    man.extend_from_slice(&ManRecord::new(4, 0, T0 + 27 * S, body).encode().unwrap());
    g.write("MANIFEST", &man);
}

/// The record encoder refuses an invalid residence record, so frame it under an unchecked type
/// and move the body into a block of the residence type; a valid record follows so it is not a
/// torn tail.
fn append_unchecked(g: &GoldenStore, rtype: u8, fields: Vec<(u16, Vec<u8>)>) {
    let body = ManBody::Other {
        record_type: 0x7E,
        skippable: false,
        fields,
    };
    let block = ManRecord::new(4, 0, T0 + 27 * S, body).encode().unwrap();
    let h = BlockHeader::decode(block[..BLOCK_HEADER_LEN].try_into().unwrap()).unwrap();
    assert_eq!(h.block_type, 0x7E);
    let payload = &block[BLOCK_HEADER_LEN..BLOCK_HEADER_LEN + h.body_len as usize];
    let mut man = g.read("MANIFEST");
    encode_block(rtype, h.flags, payload, &mut man).unwrap();
    man.extend_from_slice(
        &ManRecord::new(5, 0, T0 + 28 * S, ManBody::Empty)
            .encode()
            .unwrap(),
    );
    g.write("MANIFEST", &man);
}

fn rows_for<'a>(out: &'a str, path: &str) -> Vec<&'a str> {
    out.lines()
        .filter(|l| json_str_field(l, "path").as_deref() == Some(path))
        .collect()
}

#[test]
fn released_segment_absent_from_disk_is_neither_missing_nor_a_gap() {
    let g = GoldenStore::new();
    let desc = kvl2_description(&g);
    append_record(
        &g,
        Residence {
            segments: vec![desc],
            residence: RELEASED_NO_COPY,
        }
        .to_body(),
    );
    g.remove("log/00000000-0000000000000002.kvl");
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert!(
        rows_for(&out, "log/00000000-0000000000000002.kvl").is_empty(),
        "{out}"
    );
    assert!(!out.contains("\"result\":\"error\""), "{out}");
    let _ = res;
}

#[test]
fn residence_value_out_of_range_before_a_valid_record_is_an_error() {
    let g = GoldenStore::new();
    append_unchecked(
        &g,
        record_type::RESIDENCE,
        vec![(1, kvl2_description(&g).encode()), (2, vec![2])],
    );
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "MANIFEST", "error", "A.14");
}

#[test]
fn residence_naming_no_segment_before_a_valid_record_is_an_error() {
    let g = GoldenStore::new();
    append_unchecked(
        &g,
        record_type::RESIDENCE,
        vec![(2, vec![RELEASED_NO_COPY])],
    );
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "MANIFEST", "error", "A.14");
}

#[test]
fn quarantine_without_its_file_is_an_a14_error() {
    let g = GoldenStore::new();
    let mut body = Quarantine {
        file: kvl2_description(&g),
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    }
    .to_body();
    if let ManBody::Other { fields, .. } = &mut body {
        fields.retain(|(id, _)| *id != 1);
    }
    append_record(&g, body);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "MANIFEST", "error", "A.14");
}

/// The unlink waits for the readers' leases, so a released segment can stay on disk, and be damaged there. Nothing reads
/// it and the next release takes it away.
#[test]
fn a_released_segment_still_on_disk_and_damaged_is_a_note() {
    const KVL: &str = "log/00000000-0000000000000002.kvl";
    let whole = GoldenStore::new().read(KVL);
    let header = kvik_log::header::HEADER_LEN;
    let mut in_batch = whole.clone();
    in_batch[header + 40] ^= 0xFF;
    let mut in_trailer = whole.clone();
    *in_trailer.last_mut().unwrap() ^= 0xFF;
    let cases = [
        ("whole", whole.clone(), ""),
        ("a batch", in_batch, "A.14"),
        ("the trailer", in_trailer, "A.14"),
        ("cut short", whole[..whole.len() / 2].to_vec(), "A.14"),
    ];
    for (case, bytes, clause) in cases {
        let g = GoldenStore::new();
        let released = Residence {
            segments: vec![kvl2_description(&g)],
            residence: RELEASED_NO_COPY,
        };
        append_record(&g, released.to_body());
        g.write(KVL, &bytes);
        let (out, _) = g.run("verify --no-lease --format jsonl");
        let rows = rows_for(&out, KVL);
        let [row] = rows[..] else {
            panic!("{case}: {out}")
        };
        assert_eq!(
            json_str_field(row, "result").as_deref(),
            Some("ok"),
            "{case}: {row}"
        );
        assert_eq!(
            json_str_field(row, "clause").as_deref(),
            Some(clause),
            "{case}: {row}"
        );
        assert_eq!(row.contains("released"), case != "whole", "{case}: {row}");
        assert!(!row.contains("put back"), "{case}: {row}");
        assert!(!out.contains("\"result\":\"error\""), "{case}: {out}");
    }
}
