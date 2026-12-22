//! `kvik verify` on manifests, derived files and label parts (format.md A.14, A.18, A.19).

mod verify_support;

use verify_support::*;

#[test]
fn q7660_unlisted_sealed_segment_above_every_listed_one_is_ok() {
    let g = GoldenStore::new();
    let fact = Item::Fact(FactRow {
        series_id: 1,
        t: T0 + 25 * S,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: LogValue::F64(112.0f64.to_bits()),
        changed_at: None,
    });
    let unlisted = build_sealed_segment(0, 7, &[(6, T0 + 25 * S, T0 + 25 * S, vec![fact])]);
    g.write("log/00000000-0000000000000007.kvl", &unlisted);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_eq!(find_row(&out, "log/00000000-0000000000000007.kvl").1, "ok");
    assert!(res.is_ok(), "{out}");
}

#[test]
fn a14_missing_listed_log_segment_is_an_a14_error() {
    let g2 = GoldenStore::new();
    g2.remove("log/00000000-0000000000000002.kvl");
    let (out, res) = g2.run("verify --no-lease --format jsonl");
    assert_row(
        &out,
        res,
        "log/00000000-0000000000000002.kvl",
        "error",
        "A.14",
    );
}

#[test]
fn a14_published_layout_mismatching_compacted_file_is_an_a14_error() {
    let g3 = GoldenStore::new();
    let mut bad_layout = g3.kvc1_layout.clone();
    bad_layout.last_commit_time += 1;
    let mut man = g3.read("MANIFEST");
    man.truncate(g3.manifest_end_epoch2 as usize);
    let bad_pub = ManRecord::new(
        3,
        0,
        T0 + 26 * S,
        ManBody::Publish(Publish {
            left_out: Vec::new(),
            published: vec![FileDescription {
                kind: man_kind::COMPACTED,
                class: FileClass::Current,
                generation: 0,
                file_id: 1,
                range: Some(((0, 2), (0, 3))),
                hash: g3.kvc1_hash,
                inputs: vec![FileRef {
                    kind: man_kind::LOG_SEGMENT,
                    file_id: 1,
                }],
            }],
            retired: Vec::new(),
            layouts: vec![bad_layout],
        }),
    )
    .encode()
    .unwrap();
    man.extend_from_slice(&bad_pub);
    g3.write("MANIFEST", &man);
    let (out, res) = g3.run("verify --no-lease --format jsonl");
    assert_row(
        &out,
        res,
        "data/00000000-0000000000000001.kvc",
        "error",
        "A.14",
    );
}

#[test]
fn a18_logdir_root_manifest_crc_mismatch_is_an_a18_error() {
    let g = GoldenStore::new();
    let bad_root = LogDirRoot {
        epoch: 2,
        manifest_end: g.manifest_end_epoch2,
        manifest_crc32c: g.manifest_crc_epoch2 ^ 0xFF,
        through: Position {
            generation: 0,
            sequence: 4,
        },
        segment_count: 2,
        stamp: None,
        compacted_through: None,
        groups: Vec::new(),
        lost: Vec::new(),
        quarantined: Vec::new(),
        restored: Vec::new(),
    };
    let frame = DerivedFrame {
        generation: 0,
        file_id: 1,
        written_at: T0,
    };
    g.write(
        "derived/logdir-0000000000000001.root",
        &bad_root.encode(frame, STORE_ID).unwrap(),
    );
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(
        &out,
        res,
        "derived/logdir-0000000000000001.root",
        "error",
        "A.18",
    );
}

#[test]
fn a18_series_directory_ahead_of_mark_is_an_a18_error() {
    let g2 = GoldenStore::new();
    let frame = DerivedFrame {
        generation: 0,
        file_id: 1,
        written_at: T0,
    };
    let bad_sdir = SeriesDirectory {
        through: Position {
            generation: 0,
            sequence: 99,
        },
        ..SeriesDirectory::default()
    };
    g2.write(
        "derived/series-0000000000000001.sdir",
        &bad_sdir.encode(frame, STORE_ID).unwrap(),
    );
    let (out, res) = g2.run("verify --no-lease --format jsonl");
    assert_row(
        &out,
        res,
        "derived/series-0000000000000001.sdir",
        "error",
        "A.18",
    );
}

#[test]
fn a19_label_part_with_invalid_key_is_an_a6_error() {
    let g = GoldenStore::new();
    let rel = "registry/labels/00000000-0000000000000000-0000000000000005-0000000000000001.lab";
    let bad_key = build_valid_label_part(0, 0, 5, 1, 5, 1, "BAD", Some("W"));
    g.write(rel, &bad_key);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, rel, "error", "A.6");
}

#[test]
fn a19_label_part_entry_outside_series_range_is_an_a19_error() {
    let g = GoldenStore::new();
    let rel = "registry/labels/00000000-0000000000000000-0000000000000005-0000000000000001.lab";
    let out_of_range = build_valid_label_part(0, 0, 5, 1, 6, 1, "unit", Some("W"));
    g.write(rel, &out_of_range);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, rel, "error", "A.19");
}

#[test]
fn a19_label_part_through_ahead_of_mark_is_an_a19_error() {
    let g = GoldenStore::new();
    let rel = "registry/labels/00000000-0000000000000000-0000000000000005-0000000000000001.lab";
    let rel2 = "registry/labels/00000000-0000000000000000-0000000000000099-0000000000000001.lab";
    g.remove(rel);
    g.write(
        rel2,
        &build_valid_label_part(0, 0, 0x99, 1, 5, 1, "unit", Some("W")),
    );
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, rel2, "error", "A.19");
}

#[test]
fn a19_a_part_over_a_recorded_loss_is_a_note_not_an_error() {
    let rel = "registry/labels/00000000-0000000000000000-0000000000000005-0000000000000001.lab";
    let g2 = GoldenStore::new();
    let mut man = g2.read("MANIFEST");
    let loss_rec = ManRecord::new(
        4,
        0,
        T0 + 30 * S,
        ManBody::LostRange(LostRange {
            identity: (0, 5),
            first: (0, 5),
            last: (0, 5),
            file_id: 99,
            offset: 64,
            length: 128,
            cause: LossCause::Corruption,
            boot_id: BOOT_ID,
            id_floor: 1,
            time_before: Some(T0 + 20 * S),
            time_after: None,
            extends: false,
            stamp: None,
            positions: None,
        }),
    )
    .encode()
    .unwrap();
    man.extend_from_slice(&loss_rec);
    g2.write("MANIFEST", &man);
    let (out, res) = g2.run("verify --no-lease --format jsonl");
    let row = find_row(&out, rel);
    assert_eq!((row.1.as_str(), row.2.as_str()), ("ok", "A.19"), "{out}");
    assert!(row.3.contains("overlaps recorded lost range"), "{out}");
    assert!(res.is_ok(), "{out}");
}

fn manifest_blocks(m: &[u8]) -> Vec<(usize, BlockHeader)> {
    let mut v = Vec::new();
    let mut at = HEADER_LEN;
    while at + 16 <= m.len() {
        let h = BlockHeader::decode(m[at..at + 16].try_into().unwrap()).unwrap();
        v.push((at, h));
        at += h.block_len() as usize;
    }
    v
}

fn manifest_with_tail(tail: impl FnOnce(&[u8], usize, BlockHeader) -> Vec<u8>) -> GoldenStore {
    let g = GoldenStore::new();
    let mut m = g.read("MANIFEST");
    let (at, h) = *manifest_blocks(&m).last().unwrap();
    let t = tail(&m, at, h);
    m.extend_from_slice(&t);
    g.write("MANIFEST", &m);
    g
}

fn manifest_row(g: &GoldenStore) -> (String, String) {
    let (out, _) = g.run("verify --no-lease --format jsonl");
    let (_, result, clause, _) = find_row(&out, "MANIFEST");
    (result, clause)
}

#[test]
fn q7726_manifest_tail_with_partial_body_is_a_torn_tail_warning() {
    let g = manifest_with_tail(|m, at, h| m[at..at + 16 + (h.body_len as usize) / 2].to_vec());
    assert_eq!(manifest_row(&g).0, "warning");
}

#[test]
fn q7726_manifest_tail_failing_block_crc_is_a_torn_tail_warning() {
    let g = manifest_with_tail(|m, at, h| {
        let mut b = m[at..at + h.block_len() as usize].to_vec();
        b[16] ^= 1;
        b
    });
    assert_eq!(manifest_row(&g).0, "warning");
}

#[test]
fn q7726_manifest_tail_of_zero_fill_is_a_torn_tail_warning() {
    let g = manifest_with_tail(|_, _, _| vec![0u8; 64]);
    assert_eq!(manifest_row(&g).0, "warning");
}

#[test]
fn q7726_manifest_last_record_with_valid_crc_and_invalid_body_is_an_error() {
    let g = manifest_with_tail(|_, _, h| {
        let mut b = Vec::new();
        encode_block(h.block_type, 0, &[0xff; 40], &mut b).unwrap();
        b
    });
    assert_eq!(manifest_row(&g).0, "error");
}

#[test]
fn a14_listed_live_compacted_file_missing_on_disk_is_an_a14_error() {
    let g = GoldenStore::new();
    let path = "data/00000000-0000000000000001.kvc";
    g.remove(path);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, path, "error", "A.14");
}

fn group_with(edit: impl FnOnce(&mut SegmentRecord)) -> GoldenStore {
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
    edit(&mut srs[0]);
    let grp = LogDirGroup {
        number: 0,
        segments: srs,
    };
    let frame = DerivedFrame {
        generation: 0,
        file_id: 1,
        written_at: T0 + 30 * S,
    };
    g.write(
        "derived/logdir-00000000-0000000000000001.grp",
        &grp.encode(frame, STORE_ID).unwrap(),
    );
    g
}

const GROUP: &str = "derived/logdir-00000000-0000000000000001.grp";

#[test]
fn a18_logdir_group_record_with_another_file_crc_is_an_a18_error() {
    let g = group_with(|sr| sr.file_crc32c ^= 1);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, GROUP, "error", "A.18");
}

#[test]
fn a18_logdir_group_record_with_another_sha256_is_an_a18_error() {
    let g = group_with(|sr| sr.sha256[0] ^= 1);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, GROUP, "error", "A.18");
}
