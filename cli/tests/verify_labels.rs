//! `kvik verify` on label changes in segments, on the segment index's flags and bounds, and on segment record bit 2
//! (format.md A.6, A.8, A.18).

mod verify_support;

use kvik_log::entries::{Label, LabelOp};
use verify_support::*;

const UNLISTED: &str = "log/00000000-0000000000000007.kvl";
const GROUP: &str = "derived/logdir-00000000-0000000000000001.grp";

fn label(key: &str) -> Item {
    Item::Entry(Box::new(Entry::Label(Label {
        id: 1,
        from: None,
        items: vec![(key.into(), LabelOp::Set("W".into()))],
    })))
}

fn fact() -> Item {
    Item::Fact(FactRow {
        series_id: 1,
        t: T0 + 25 * S,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: LogValue::F64(112.0f64.to_bits()),
        changed_at: None,
    })
}

/// A sealed segment above every listed one (Q-7660), so the golden store stays clean around it.
fn unlisted(items: Vec<Item>) -> Vec<u8> {
    build_sealed_segment(0, 7, &[(6, T0 + 25 * S, T0 + 25 * S, items)])
}

fn with_index_flags(kvl: Vec<u8>, flags: u16) -> Vec<u8> {
    with_index(kvl, |body| body[6..8].copy_from_slice(&flags.to_le_bytes()))
}

/// Edits the A.8 index body of a sealed segment, keeping every checksum valid.
fn with_index(mut kvl: Vec<u8>, edit: impl FnOnce(&mut [u8])) -> Vec<u8> {
    let trailer_off = decode_end_marker(&kvl[kvl.len() - 16..]).unwrap() as usize;
    let tr = trailer_off + 16;
    let index_off = u64::from_le_bytes(kvl[tr + 48..tr + 56].try_into().unwrap()) as usize;
    let mut bh = BlockHeader::decode(&kvl[index_off..index_off + 16].try_into().unwrap()).unwrap();
    let body = index_off + 16..index_off + 16 + bh.body_len as usize;
    edit(&mut kvl[body.clone()]);
    bh.body_crc32c = crc32c(&kvl[body]);
    kvl[index_off..index_off + 16].copy_from_slice(&bh.encode());
    let fcrc = crc32c(&kvl[..trailer_off]);
    kvl[tr + 56..tr + 60].copy_from_slice(&fcrc.to_le_bytes());
    let mut tb = BlockHeader::decode(&kvl[trailer_off..tr].try_into().unwrap()).unwrap();
    tb.body_crc32c = crc32c(&kvl[tr..tr + 64]);
    kvl[trailer_off..tr].copy_from_slice(&tb.encode());
    kvl
}

#[test]
fn a_sealed_segment_holding_a_label_change_verifies_cleanly() {
    let g = GoldenStore::new();
    g.write(UNLISTED, &unlisted(vec![fact(), label("unit")]));
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_eq!(find_row(&out, UNLISTED).1, "ok", "{out}");
    assert!(res.is_ok(), "{out}");
}

#[test]
fn a_segment_holding_a_label_change_with_index_bit_1_clear_is_an_a8_error() {
    let g = GoldenStore::new();
    let kvl = with_index_flags(unlisted(vec![fact(), label("unit")]), 0x01);
    g.write(UNLISTED, &kvl);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, UNLISTED, "error", "A.8");
    assert!(find_row(&out, UNLISTED).3.contains("has_labels"), "{out}");
}

#[test]
fn a_segment_without_a_label_change_with_index_bit_1_set_is_an_a8_error() {
    let g = GoldenStore::new();
    let kvl = with_index_flags(unlisted(vec![fact(), Item::Entry(Box::new(alias()))]), 0x03);
    g.write(UNLISTED, &kvl);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, UNLISTED, "error", "A.8");
    assert!(find_row(&out, UNLISTED).3.contains("has_labels"), "{out}");
}

fn alias() -> Entry {
    Entry::Alias {
        id: 1,
        name: "a1".into(),
    }
}

#[test]
fn a_group_record_setting_bit_2_over_an_index_without_bit_1_is_an_a18_error() {
    let g = GoldenStore::new();
    let mut srs = Vec::new();
    for id in [1u64, 2] {
        let bytes = g.read(&format!("log/00000000-{id:016x}.kvl"));
        let ident = SegmentIdentity {
            store_id: STORE_ID,
            generation: 0,
            file_id: id,
        };
        srs.push(SegmentRecord::of_segment(&bytes, &ident).unwrap());
    }
    srs[1].has_labels = true;
    let grp = LogDirGroup {
        number: 0,
        segments: srs,
    };
    let frame = DerivedFrame {
        generation: 0,
        file_id: 1,
        written_at: T0 + 30 * S,
    };
    g.write(GROUP, &grp.encode(frame, STORE_ID).unwrap());
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, GROUP, "error", "A.18");
    assert!(find_row(&out, GROUP).3.contains("has_labels"), "{out}");
}

#[test]
fn a_group_record_clearing_bit_2_over_a_label_holding_segment_is_not_reported() {
    let g = GoldenStore::new();
    const SEG2: &str = "log/00000000-0000000000000002.kvl";
    g.write(
        SEG2,
        &build_sealed_segment(0, 2, &[(4, T0 + 20 * S, T0 + 20 * S, vec![label("unit")])]),
    );
    let mut srs = Vec::new();
    for id in [1u64, 2] {
        let bytes = g.read(&format!("log/00000000-{id:016x}.kvl"));
        let ident = SegmentIdentity {
            store_id: STORE_ID,
            generation: 0,
            file_id: id,
        };
        srs.push(SegmentRecord::of_segment(&bytes, &ident).unwrap());
    }
    assert!(
        srs[1].has_labels,
        "the record built from the segment carries bit 2"
    );
    srs[1].has_labels = false;
    let grp = LogDirGroup {
        number: 0,
        segments: srs,
    };
    let frame = DerivedFrame {
        generation: 0,
        file_id: 1,
        written_at: T0 + 30 * S,
    };
    g.write(GROUP, &grp.encode(frame, STORE_ID).unwrap());
    let (out, _) = g.run("verify --no-lease --format jsonl");
    assert_eq!(find_row(&out, GROUP).1, "ok", "{out}");
    assert!(
        !find_row(&out, SEG2).3.contains("has_labels"),
        "the segment's own A.8 flags are right: {out}"
    );
}

const REGISTRY: &str = "registry/00000000-0000000000000001.reg";

/// Q-11534: A.16 compares the registry with the local log's entries without label changes.
#[test]
fn a_label_change_at_or_below_the_registry_through_is_not_an_expected_registry_entry() {
    let g = GoldenStore::new();
    g.remove("data/00000000-0000000000000001.kvc");
    g.remove("data/00000000-0000000000000001.kvi");
    g.write(
        "log/00000000-0000000000000002.kvl",
        &build_sealed_segment(0, 2, &[(4, T0 + 20 * S, T0 + 20 * S, vec![label("unit")])]),
    );
    let (out, _) = g.run("verify --no-lease --format jsonl");
    let row = find_row(&out, REGISTRY);
    assert_eq!(row.1, "ok", "{out}");
    assert!(!row.3.contains("disagree"), "{out}");
}

/// Q-11536: A.8 bits 2 to 15 are written zero and ignored on read, so a set one is a warning only.
#[test]
fn a_set_reserved_index_flag_bit_is_a_warning_not_an_error() {
    let g = GoldenStore::new();
    let kvl = with_index_flags(unlisted(vec![fact(), label("unit")]), 0x8003);
    g.write(UNLISTED, &kvl);
    let (out, _) = g.run("verify --no-lease --format jsonl");
    let row = find_row(&out, UNLISTED);
    assert_eq!(row.1, "warning", "{out}");
    assert_eq!(row.2, "A.8", "{out}");
    assert!(!row.3.contains("has_labels"), "{out}");
}

/// Turns the label key `dupb` into `dupa` in a sealed segment, keeping the ENTRIES block's checksum valid, so only the
/// log decoder refuses the block (a key twice, A.6).
fn with_a_key_twice(mut kvl: Vec<u8>) -> Vec<u8> {
    let at = kvl.windows(4).position(|w| w == b"dupb").unwrap();
    let off = (0..at)
        .rev()
        .find(|&o| {
            kvl.get(o..o + 16)
                .and_then(|h| BlockHeader::decode(h.try_into().unwrap()))
                .is_some_and(|bh| {
                    let end = o + 16 + bh.body_len as usize;
                    bh.block_type == 0x02
                        && end > at
                        && end <= kvl.len()
                        && crc32c(&kvl[o + 16..end]) == bh.body_crc32c
                })
        })
        .unwrap();
    kvl[at + 3] = b'a';
    let mut bh = BlockHeader::decode(&kvl[off..off + 16].try_into().unwrap()).unwrap();
    bh.body_crc32c = crc32c(&kvl[off + 16..off + 16 + bh.body_len as usize]);
    kvl[off..off + 16].copy_from_slice(&bh.encode());
    kvl
}

/// Q-11537: a block the log decoder refuses is reported with the decoder's verdict.
#[test]
fn an_entries_block_the_log_decoder_refuses_is_an_a6_error_not_a_has_labels_one() {
    let g = GoldenStore::new();
    let twice = Item::Entry(Box::new(Entry::Label(Label {
        id: 1,
        from: None,
        items: vec![
            ("dupa".into(), LabelOp::Remove),
            ("dupb".into(), LabelOp::Remove),
        ],
    })));
    let seg = with_a_key_twice(unlisted(vec![fact(), twice]));
    g.write(UNLISTED, &with_index_flags(seg, 0x03));
    let (out, _) = g.run("verify --no-lease --format jsonl");
    let row = find_row(&out, UNLISTED);
    assert_eq!(row.1, "error", "{out}");
    assert_eq!(row.2, "A.6", "{out}");
    assert!(!row.3.contains("has_labels"), "{out}");
}

/// A segment with facts of series 1 in two batches, the least `t` neither first in its batch nor the batch's only one,
/// and `min_t` of its index record moved by `by` from it.
fn with_index_min_t_moved(by: i64) -> Vec<u8> {
    let at = |s| T0 + s * S;
    let (least, greatest) = (at(25), at(28));
    let fact = |t| {
        Item::Fact(FactRow {
            series_id: 1,
            t,
            quality: Quality::Good,
            flags: FactFlags::default(),
            value: LogValue::F64(112.0f64.to_bits()),
            changed_at: None,
        })
    };
    let kvl = build_sealed_segment(
        0,
        7,
        &[
            (6, at(27), at(27), [at(26), least, at(27)].map(fact).into()),
            (9, greatest, greatest, vec![fact(greatest)]),
        ],
    );
    with_index(kvl, |body| {
        assert_eq!(body[8..12], 1u32.to_le_bytes());
        assert_eq!(body[16..24], least.to_le_bytes());
        assert_eq!(body[24..32], greatest.to_le_bytes());
        body[16..24].copy_from_slice(&(least + by).to_le_bytes());
    })
}

#[test]
fn a8_an_index_min_t_above_the_segments_least_t_is_an_a8_error() {
    let g = GoldenStore::new();
    g.write(UNLISTED, &with_index_min_t_moved(S));
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, UNLISTED, "error", "A.8");
    assert!(find_row(&out, UNLISTED).3.contains("series 1"), "{out}");
}

#[test]
fn a8_an_index_min_t_below_the_segments_least_t_is_clean() {
    let g = GoldenStore::new();
    g.write(UNLISTED, &with_index_min_t_moved(-S));
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_eq!(find_row(&out, UNLISTED).1, "ok", "{out}");
    assert!(res.is_ok(), "{out}");
}
