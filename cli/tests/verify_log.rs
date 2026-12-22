//! `kvik verify` on log segments, seals, headers and names (format.md A.1–A.9, A.12).

mod verify_support;

use verify_support::*;

#[test]
fn a1_bad_header_magic_is_an_a1_error() {
    let g = GoldenStore::new();
    let mut bad_magic = g.read("cursors/alarms.cur");
    bad_magic[0] = b'X';
    g.write("cursors/alarms.cur", &bad_magic);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "cursors/alarms.cur", "error", "A.1");
}

#[test]
fn a1_unsupported_format_major_is_an_a1_error() {
    let g = GoldenStore::new();
    let mut bad_ver = g.read("cursors/alarms.cur");
    let mut hdr = FileHeader::decode(&bad_ver[..HEADER_LEN]).unwrap();
    hdr.format_major = 99;
    bad_ver[..HEADER_LEN].copy_from_slice(&hdr.encode());
    g.write("cursors/alarms.cur", &bad_ver);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "cursors/alarms.cur", "error", "A.1");
    assert_eq!(
        find_row(&out, "cursors/alarms.cur").3,
        "written by a newer version of kvik; open it with that version or a later one \
         (format major version 99, supported: 1)"
    );
}

#[test]
fn a1_wrong_store_id_is_an_a1_error() {
    let g = GoldenStore::new();
    let mut bad_sid = g.read("cursors/alarms.cur");
    let mut hdr = FileHeader::decode(&bad_sid[..HEADER_LEN]).unwrap();
    hdr.store_id = [0x99; 16];
    bad_sid[..HEADER_LEN].copy_from_slice(&hdr.encode());
    g.write("cursors/alarms.cur", &bad_sid);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "cursors/alarms.cur", "error", "A.1");
}

#[test]
fn a2_corrupt_block_crc_is_an_a2_error() {
    let g = GoldenStore::new();
    let mut reg = g.read("registry/00000000-0000000000000001.reg");
    reg[HEADER_LEN + 20] ^= 0xFF;
    g.write("registry/00000000-0000000000000001.reg", &reg);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(
        &out,
        res,
        "registry/00000000-0000000000000001.reg",
        "error",
        "A.2",
    );
}

#[test]
fn a2_nonzero_block_padding_is_an_a2_error() {
    let g2 = GoldenStore::new();
    let desc = StoreDescriptor {
        store_id: STORE_ID,
        created_at: T0,
        site_zone: "UTC".into(),
        tzdata: "2025b".into(),
        software: None,
    };
    let mut st = desc.encode().unwrap();
    let last = st.len() - 1;
    assert_eq!(st[last], 0);
    st[last] = 0xAA;
    g2.write("STORE", &st);
    let (out, res) = g2.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "STORE", "error", "A.2");
}

#[test]
fn a3_unknown_critical_element_is_an_a3_error() {
    let g = GoldenStore::new();
    let mut body = Vec::new();
    for (id, val) in [(1u16, b"Etc/UTC".as_slice()), (2, b"2025b"), (10, b"crit")] {
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&(val.len() as u16).to_le_bytes());
        body.extend_from_slice(val);
        body.resize(body.len().div_ceil(4) * 4, 0);
    }
    let mut store_bytes = FileHeader::new(7, 0, 0, T0, STORE_ID).encode().to_vec();
    encode_block(0x01, 0, &body, &mut store_bytes).unwrap();
    g.write("STORE", &store_bytes);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "STORE", "error", "A.3");
}

fn write_gapped_log(g: &GoldenStore) -> [u8; 32] {
    let fact = Item::Fact(FactRow {
        series_id: 1,
        t: T0 + 20 * S,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: LogValue::F64(110.0f64.to_bits()),
        changed_at: None,
    });
    let kvl2 = build_sealed_segment(0, 2, &[(10, T0 + 20 * S, T0 + 20 * S, vec![fact])]);
    let kvl2_hash: [u8; 32] = Sha256::digest(&kvl2).into();
    g.write("log/00000000-0000000000000002.kvl", &kvl2);

    let (open_bytes, mark_off) = build_open_segment(
        0,
        3,
        11,
        T0 + 30 * S,
        T0 + 30 * S,
        vec![Item::Fact(FactRow {
            series_id: 1,
            t: T0 + 30 * S,
            quality: Quality::Good,
            flags: FactFlags::default(),
            value: LogValue::F64(115.0f64.to_bits()),
            changed_at: None,
        })],
        4096,
    );
    g.write("log/00000000-0000000000000003.open", &open_bytes);
    let mut mark_bytes = vec![0u8; MARK_LEN];
    mark_bytes[..128].copy_from_slice(
        &MarkSlot {
            generation: 0,
            store_id: STORE_ID,
            boot_id: BOOT_ID,
            counter: 2,
            file_id: 3,
            offset: mark_off,
            last_sequence: 11,
            max_series_id: 1,
            stamp: ResetStamp::default(),
        }
        .encode(),
    );
    g.write("log/MARK", &mark_bytes);
    kvl2_hash
}

#[test]
fn a4_unexplained_sequence_gap_is_an_a4_error() {
    let g = GoldenStore::new();
    write_gapped_log(&g);

    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(
        &out,
        res,
        "log/00000000-0000000000000002.kvl",
        "error",
        "A.4",
    );
}

/// `write_gapped_log` with a manifest sealing segment 2 and one `0x23` over the gap 4-9, file-scoped when
/// `positions` is set.
fn gapped_store_with_loss(positions: Option<u64>) -> GoldenStore {
    let g = GoldenStore::new();
    let kvl2_hash = write_gapped_log(&g);

    let mut man = encode_initial(STORE_ID, T0);
    let r2 = ManRecord::new(
        2,
        0,
        T0,
        ManBody::Sealed(vec![
            FileDescription {
                kind: man_kind::LOG_SEGMENT,
                class: FileClass::None,
                generation: 0,
                file_id: 1,
                range: Some(((0, 1), (0, 3))),
                hash: g.kvl1_hash,
                inputs: Vec::new(),
            },
            FileDescription {
                kind: man_kind::LOG_SEGMENT,
                class: FileClass::None,
                generation: 0,
                file_id: 2,
                range: Some(((0, 10), (0, 10))),
                hash: kvl2_hash,
                inputs: Vec::new(),
            },
        ]),
    )
    .encode()
    .unwrap();
    man.extend_from_slice(&r2);
    let r3 = ManRecord::new(
        3,
        0,
        T0,
        ManBody::LostRange(LostRange {
            identity: (0, 4),
            first: (0, 4),
            last: (0, 9),
            file_id: 99,
            offset: if positions.is_some() { 0 } else { 64 },
            length: 128,
            cause: LossCause::Corruption,
            boot_id: BOOT_ID,
            id_floor: 1,
            time_before: Some(T0 + 10 * S),
            time_after: Some(T0 + 20 * S),
            extends: false,
            stamp: None,
            positions,
        }),
    )
    .encode()
    .unwrap();
    man.extend_from_slice(&r3);
    g.write("MANIFEST", &man);
    g.remove("derived/logdir-0000000000000001.root");
    g.remove("derived/logdir-00000000-0000000000000001.grp");
    g.remove("derived/series-0000000000000001.sdir");
    g.remove("derived/status-0000000000000001.stat");
    g.remove("data/00000000-0000000000000001.kvc");
    g.remove("data/00000000-0000000000000001.kvi");
    g.remove("registry/00000000-0000000000000001.reg");
    g.remove("registry/labels/00000000-0000000000000000-0000000000000005-0000000000000001.lab");
    g.remove("tree/00000000-0000000000000001.kvt");
    g.remove("tree/root-0000000000000001.kvr");

    g
}

#[test]
fn a4_sequence_gap_explained_by_lost_range_verifies_clean() {
    let g = gapped_store_with_loss(None);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert!(
        res.is_ok(),
        "gap explained by 0x23 should verify clean:\n{out}"
    );
}

#[test]
fn a4_sequence_gap_under_only_a_file_scoped_lost_range_is_an_a4_error() {
    let g = gapped_store_with_loss(Some(1));
    let (out, _) = g.run("verify --no-lease --format jsonl");
    let (_, result, clause, _) = find_row(&out, "log/00000000-0000000000000002.kvl");
    assert_eq!(
        (result.as_str(), clause.as_str()),
        ("error", "A.4"),
        "{out}"
    );
}

#[test]
fn a5_damaged_facts_block_body_is_an_a5_error() {
    let g = GoldenStore::new();
    let mut facts_body = vec![0u8; 24];
    DataPrefix {
        first_sequence: 1,
        received_at: T0,
        count: 0,
    }
    .write(&mut facts_body);
    let mut seg = FileHeader::new(1, 0, 9, T0, STORE_ID).encode().to_vec();
    let bh = BlockHeader::for_body(0x01, 0, &facts_body).unwrap();
    seg.extend_from_slice(&bh.encode());
    seg.extend_from_slice(&facts_body);
    seg.resize(4096, 0);
    g.write("log/00000000-0000000000000009.open", &seg);
    let mut mark_bytes = vec![0u8; MARK_LEN];
    mark_bytes[..128].copy_from_slice(
        &MarkSlot {
            generation: 0,
            store_id: STORE_ID,
            boot_id: BOOT_ID,
            counter: 1,
            file_id: 9,
            offset: 256,
            last_sequence: 1,
            max_series_id: 1,
            stamp: ResetStamp::default(),
        }
        .encode(),
    );
    g.write("log/MARK", &mark_bytes);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(
        &out,
        res,
        "log/00000000-0000000000000009.open",
        "error",
        "A.5",
    );
}

#[test]
fn a6_damaged_entries_block_body_is_an_a6_error() {
    let g = GoldenStore::new();
    let mut entries_body = vec![0u8; 32];
    DataPrefix {
        first_sequence: 1,
        received_at: T0,
        count: 1,
    }
    .write(&mut entries_body);
    entries_body[24] = 1; // DEFINITION with missing fields
    let mut seg = FileHeader::new(1, 0, 9, T0, STORE_ID).encode().to_vec();
    encode_block(0x02, 0, &entries_body, &mut seg).unwrap();
    seg.resize(4096, 0);
    g.write("log/00000000-0000000000000009.open", &seg);
    let mut mark_bytes = vec![0u8; MARK_LEN];
    mark_bytes[..128].copy_from_slice(
        &MarkSlot {
            generation: 0,
            store_id: STORE_ID,
            boot_id: BOOT_ID,
            counter: 1,
            file_id: 9,
            offset: 256,
            last_sequence: 1,
            max_series_id: 1,
            stamp: ResetStamp::default(),
        }
        .encode(),
    );
    g.write("log/MARK", &mark_bytes);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(
        &out,
        res,
        "log/00000000-0000000000000009.open",
        "error",
        "A.6",
    );
}

#[test]
fn a3_an_unknown_critical_field_in_a_segment_reads_as_a_newer_version_in_words() {
    let g = GoldenStore::new();
    let mut body = vec![0u8; 40];
    DataPrefix {
        first_sequence: 1,
        received_at: T0,
        count: 1,
    }
    .write(&mut body);
    // A definition holding only field 29, empty (A.6).
    body[24] = 1;
    body[28] = 4;
    body[32] = 29;
    let path = "log/00000000-0000000000000009.open";
    let mut seg = FileHeader::new(1, 0, 9, T0, STORE_ID).encode().to_vec();
    encode_block(0x02, 0, &body, &mut seg).unwrap();
    seg.resize(4096, 0);
    g.write(path, &seg);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert!(res.is_err());
    let (_, result, clause, detail) = find_row(&out, path);
    assert_eq!((&*result, &*clause), ("error", "A.3"), "{detail}");
    assert_eq!(
        detail,
        "written by a newer version of kvik; open it with that version or a later one \
         (field 29 of entry type 1, at offset 64)"
    );
}

#[test]
fn a7_damaged_commit_block_is_an_a7_error() {
    let g = GoldenStore::new();
    let kvl2_path = "log/00000000-0000000000000002.kvl";
    let mut kvl2 = g.read(kvl2_path);
    let mut off = HEADER_LEN;
    let mut commit_off = None;
    while off + 16 <= kvl2.len() {
        let raw_hdr: [u8; 16] = kvl2[off..off + 16].try_into().unwrap();
        let bh = BlockHeader::decode(&raw_hdr).unwrap();
        if bh.block_type == 0x0f {
            commit_off = Some((off, bh));
            break;
        }
        off += bh.block_len() as usize;
    }
    let (co, mut cbh) = commit_off.unwrap();
    kvl2[co + 16 + 40] ^= 0xFF;
    cbh.body_crc32c = crc32c(&kvl2[co + 16..co + 16 + cbh.body_len as usize]);
    kvl2[co..co + 16].copy_from_slice(&cbh.encode());
    g.write(kvl2_path, &kvl2);

    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, kvl2_path, "error", "A.7");
}

#[test]
fn a8_damaged_segment_index_is_an_a8_error() {
    let g = GoldenStore::new();
    let kvl1_path = "log/00000000-0000000000000001.kvl";
    let mut kvl1 = g.read(kvl1_path);
    let end_off = kvl1.len() - 16;
    let trailer_off = decode_end_marker(&kvl1[end_off..]).unwrap() as usize;
    let tr_body = &kvl1[trailer_off + 16..trailer_off + 16 + 64];
    let index_off = u64::from_le_bytes(tr_body[48..56].try_into().unwrap()) as usize;

    let idx_hdr_raw: [u8; 16] = kvl1[index_off..index_off + 16].try_into().unwrap();
    let mut idx_bh = BlockHeader::decode(&idx_hdr_raw).unwrap();
    kvl1[index_off + 16 + 6] = 0x02; // has_labels without has_entries
    idx_bh.body_crc32c = crc32c(&kvl1[index_off + 16..index_off + 16 + idx_bh.body_len as usize]);
    kvl1[index_off..index_off + 16].copy_from_slice(&idx_bh.encode());
    let fcrc = crc32c(&kvl1[..trailer_off]);
    kvl1[trailer_off + 16 + 56..trailer_off + 16 + 60].copy_from_slice(&fcrc.to_le_bytes());
    let mut tr_bh =
        BlockHeader::decode(&kvl1[trailer_off..trailer_off + 16].try_into().unwrap()).unwrap();
    tr_bh.body_crc32c = crc32c(&kvl1[trailer_off + 16..trailer_off + 16 + 64]);
    kvl1[trailer_off..trailer_off + 16].copy_from_slice(&tr_bh.encode());
    g.write(kvl1_path, &kvl1);

    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, kvl1_path, "error", "A.8");
}

#[test]
fn a8a_damaged_series_batches_is_an_a8a_error() {
    let g = GoldenStore::new();
    let kvl1_path = "log/00000000-0000000000000001.kvl";
    let mut kvl1 = g.read(kvl1_path);
    let end_off = kvl1.len() - 16;
    let trailer_off = decode_end_marker(&kvl1[end_off..]).unwrap() as usize;
    let tr_body = &kvl1[trailer_off + 16..trailer_off + 16 + 64];
    let index_off = u64::from_le_bytes(tr_body[48..56].try_into().unwrap()) as usize;
    let idx_hdr =
        BlockHeader::decode(&kvl1[index_off..index_off + 16].try_into().unwrap()).unwrap();
    assert_eq!(idx_hdr.block_type, block_type::SEGMENT_INDEX);
    let next_off = index_off + idx_hdr.block_len() as usize;
    assert!(next_off < trailer_off);
    let sb_hdr_raw: [u8; 16] = kvl1[next_off..next_off + 16].try_into().unwrap();
    let mut sb_bh = BlockHeader::decode(&sb_hdr_raw).unwrap();
    assert_eq!(sb_bh.block_type, block_type::SERIES_BATCHES);
    kvl1[next_off + 16] ^= 0x05;
    sb_bh.body_crc32c = crc32c(&kvl1[next_off + 16..next_off + 16 + sb_bh.body_len as usize]);
    kvl1[next_off..next_off + 16].copy_from_slice(&sb_bh.encode());
    let fcrc = crc32c(&kvl1[..trailer_off]);
    kvl1[trailer_off + 16 + 56..trailer_off + 16 + 60].copy_from_slice(&fcrc.to_le_bytes());
    let mut tr_bh =
        BlockHeader::decode(&kvl1[trailer_off..trailer_off + 16].try_into().unwrap()).unwrap();
    tr_bh.body_crc32c = crc32c(&kvl1[trailer_off + 16..trailer_off + 16 + 64]);
    kvl1[trailer_off..trailer_off + 16].copy_from_slice(&tr_bh.encode());
    g.write(kvl1_path, &kvl1);

    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, kvl1_path, "error", "A.8a");
}

#[test]
fn a9_seal_file_crc_mismatch_is_an_a9_error() {
    let g = GoldenStore::new();
    let kvl1_path = "log/00000000-0000000000000001.kvl";
    let mut kvl1 = g.read(kvl1_path);
    let end_off = kvl1.len() - 16;
    let trailer_off = decode_end_marker(&kvl1[end_off..]).unwrap() as usize;
    let tr_hdr_raw: [u8; 16] = kvl1[trailer_off..trailer_off + 16].try_into().unwrap();
    let mut tr_bh = BlockHeader::decode(&tr_hdr_raw).unwrap();
    kvl1[trailer_off + 16 + 56] ^= 0xFF;
    tr_bh.body_crc32c = crc32c(&kvl1[trailer_off + 16..trailer_off + 16 + 64]);
    kvl1[trailer_off..trailer_off + 16].copy_from_slice(&tr_bh.encode());
    g.write(kvl1_path, &kvl1);

    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, kvl1_path, "error", "A.9");
}

#[test]
fn a9_missing_end_marker_is_an_a9_error() {
    let g = GoldenStore::new();
    let kvl2_path = "log/00000000-0000000000000002.kvl";
    let mut kvl2 = g.read(kvl2_path);
    kvl2.truncate(kvl2.len() - 16);
    g.write(kvl2_path, &kvl2);
    let (out2, res2) = g.run("verify --no-lease --format jsonl");
    assert_row(&out2, res2, kvl2_path, "error", "A.9");
}

#[test]
fn a12_missing_store_descriptor_is_an_a12_error() {
    let g = GoldenStore::new();
    g.remove("STORE");
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, "STORE", "error", "A.12");
}

#[test]
fn a12_malformed_file_name_is_an_a12_error() {
    let g2 = GoldenStore::new();
    g2.write("data/00000000-00000000000000FF.kvc", b"bad");
    let (out, res) = g2.run("verify --no-lease --format jsonl");
    assert_row(
        &out,
        res,
        "data/00000000-00000000000000FF.kvc",
        "error",
        "A.12",
    );
}

#[test]
fn a1_format_major_zero_reads_as_supported() {
    let g = GoldenStore::new();
    let mut cur = g.read("cursors/alarms.cur");
    let mut hdr = FileHeader::decode(&cur[..HEADER_LEN]).unwrap();
    hdr.format_major = 0;
    cur[..HEADER_LEN].copy_from_slice(&hdr.encode());
    g.write("cursors/alarms.cur", &cur);
    let (out, _) = g.run("verify --no-lease --format jsonl");
    assert_eq!(find_row(&out, "cursors/alarms.cur").1, "ok", "{out}");
}

#[test]
fn a12_byte_copy_of_a_sealed_segment_is_an_a12_warning() {
    let g = GoldenStore::new();
    let kvl1 = g.read("log/00000000-0000000000000001.kvl");
    g.write("log/00000000-0000000000000009.kvl", &kvl1);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(
        &out,
        res,
        "log/00000000-0000000000000009.kvl",
        "warning",
        "A.12",
    );
}

#[test]
fn a1_misnamed_segment_that_differs_from_its_original_is_an_a1_error() {
    let g = GoldenStore::new();
    let mut kvl1 = g.read("log/00000000-0000000000000001.kvl");
    let last = kvl1.len() - 1;
    kvl1[last] ^= 0xFF;
    g.write("log/00000000-0000000000000009.kvl", &kvl1);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(
        &out,
        res,
        "log/00000000-0000000000000009.kvl",
        "error",
        "A.1",
    );
}

#[test]
fn a1_misnamed_non_segment_with_an_identical_twin_is_an_a1_error() {
    let g = GoldenStore::new();
    let cur = g.read("cursors/alarms.cur");
    let h = FileHeader::decode(&cur[..HEADER_LEN]).unwrap();
    g.write(
        &format!("log/{:08x}-{:016x}.kvl", h.generation, h.file_id),
        &cur,
    );
    g.write("log/00000000-0000000000000009.kvl", &cur);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(
        &out,
        res,
        "log/00000000-0000000000000009.kvl",
        "error",
        "A.1",
    );
}

fn one_fact(t: i64) -> Item {
    Item::Fact(FactRow {
        series_id: 1,
        t,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: LogValue::F64(112.0f64.to_bits()),
        changed_at: None,
    })
}

#[test]
fn a2_block_with_reserved_header_flag_bits_in_a_sealed_segment_is_an_a2_error() {
    let g = GoldenStore::new();
    let seg = build_sealed_segment_with_block(
        0,
        7,
        &[(6, T0 + 25 * S, T0 + 25 * S, vec![one_fact(T0 + 25 * S)])],
        Some((0x40, 0x01 | 0x04, vec![0; 8])),
    );
    let path = "log/00000000-0000000000000007.kvl";
    g.write(path, &seg);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, path, "error", "A.2");
    assert!(
        find_row(&out, path).3.contains("reserved header flag"),
        "{out}"
    );
}

#[test]
fn a9_sealed_segment_with_bytes_after_its_end_marker_is_an_a9_error() {
    let g = GoldenStore::new();
    let path = "log/00000000-0000000000000002.kvl";
    let mut kvl = g.read(path);
    kvl.extend_from_slice(&[0; 8]);
    g.write(path, &kvl);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, path, "error", "A.9");
}

#[test]
fn a14_sealed_segment_range_disagreeing_with_its_manifest_record_is_an_a14_error() {
    let g = GoldenStore::new();
    let golden = g.read("MANIFEST");
    let kvl2_hash: [u8; 32] = Sha256::digest(g.read("log/00000000-0000000000000002.kvl")).into();
    let mut man = encode_initial(STORE_ID, T0);
    let rec2 = ManRecord::new(
        2,
        0,
        T0 + 25 * S,
        ManBody::Sealed(vec![
            FileDescription {
                kind: man_kind::LOG_SEGMENT,
                class: FileClass::None,
                generation: 0,
                file_id: 1,
                range: Some(((0, 1), (0, 2))),
                hash: g.kvl1_hash,
                inputs: Vec::new(),
            },
            FileDescription {
                kind: man_kind::LOG_SEGMENT,
                class: FileClass::None,
                generation: 0,
                file_id: 2,
                range: Some(((0, 4), (0, 4))),
                hash: kvl2_hash,
                inputs: Vec::new(),
            },
        ]),
    )
    .encode()
    .unwrap();
    assert_eq!(man.len() + rec2.len(), g.manifest_end_epoch2 as usize);
    man.extend_from_slice(&rec2);
    man.extend_from_slice(&golden[g.manifest_end_epoch2 as usize..]);
    g.write("MANIFEST", &man);
    let path = "log/00000000-0000000000000001.kvl";
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, path, "error", "A.14");
    assert!(find_row(&out, path).3.contains("range"), "{out}");
}

#[test]
fn a7_a_commit_flag_this_version_does_not_read_is_named_as_a_refusal() {
    for flags in [1u32, 1 << 9] {
        let g = GoldenStore::new();
        let rel = "log/00000000-0000000000000003.open";
        let mut bytes = g.read(rel);
        let id = SegmentIdentity {
            store_id: STORE_ID,
            file_id: 3,
            generation: 0,
        };
        let at = scan(&bytes, &id, ScanLimit::End).unwrap().batches[0].commit_offset() as usize;
        bytes[at + 60..at + 64].copy_from_slice(&flags.to_le_bytes());
        let body = crc32c(&bytes[at + 16..at + 64]);
        bytes[at + 8..at + 12].copy_from_slice(&body.to_le_bytes());
        let header = crc32c(&bytes[at..at + 12]);
        bytes[at + 12..at + 16].copy_from_slice(&header.to_le_bytes());
        g.write(rel, &bytes);
        let (out, res) = g.run("verify --no-lease --format jsonl");
        assert_row(&out, res, rel, "error", "A.3");
        assert!(out.contains("commit flag bits"), "{out}");
    }
}
