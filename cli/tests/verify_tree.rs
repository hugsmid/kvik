//! `kvik verify` on tree parts and roots.

mod verify_support;

use verify_support::*;

#[test]
fn t11_tree_part_file_crc_mismatch_is_a_t11_error() {
    let g = GoldenStore::new();
    let kvt_path = "tree/00000000-0000000000000001.kvt";
    let mut kvt = g.read(kvt_path);
    let end_off = kvt.len() - 16;
    let trailer_off = decode_end_marker(&kvt[end_off..]).unwrap() as usize;
    let raw_tr: [u8; 16] = kvt[trailer_off..trailer_off + 16].try_into().unwrap();
    let mut tr_bh = BlockHeader::decode(&raw_tr).unwrap();
    kvt[trailer_off + 16 + 96] ^= 0xFF;
    tr_bh.body_crc32c = crc32c(&kvt[trailer_off + 16..trailer_off + 16 + tr_bh.body_len as usize]);
    kvt[trailer_off..trailer_off + 16].copy_from_slice(&tr_bh.encode());
    g.write(kvt_path, &kvt);
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, kvt_path, "error", "T.11");
}

#[test]
fn t6_invalid_tree_node_under_valid_crcs_is_a_t6_error() {
    let kvt_path = "tree/00000000-0000000000000001.kvt";
    let g_t6 = GoldenStore::new();
    let mut kvt_t6 = g_t6.read(kvt_path);
    let n_off = HEADER_LEN;
    let raw_nh: [u8; 16] = kvt_t6[n_off..n_off + 16].try_into().unwrap();
    let mut n_bh = BlockHeader::decode(&raw_nh).unwrap();
    let node_pos = kvt_t6[n_off + 16..n_off + 16 + n_bh.body_len as usize]
        .windows(g_t6.tree_node_bytes.len())
        .position(|w| w == g_t6.tree_node_bytes.as_slice())
        .expect("tree node bytes in NODES block");
    // `start = i64::MAX` makes `start + width` overflow (T.6).
    let abs_start = n_off + 16 + node_pos + 1;
    kvt_t6[abs_start..abs_start + 8].copy_from_slice(&i64::MAX.to_le_bytes());
    n_bh.body_crc32c = crc32c(&kvt_t6[n_off + 16..n_off + 16 + n_bh.body_len as usize]);
    kvt_t6[n_off..n_off + 16].copy_from_slice(&n_bh.encode());
    let tr_off_t6 = decode_end_marker(&kvt_t6[kvt_t6.len() - 16..]).unwrap() as usize;
    let fcrc = crc32c(&kvt_t6[..tr_off_t6]);
    kvt_t6[tr_off_t6 + 16 + 96..tr_off_t6 + 16 + 100].copy_from_slice(&fcrc.to_le_bytes());
    let mut tr_bh6 =
        BlockHeader::decode(&kvt_t6[tr_off_t6..tr_off_t6 + 16].try_into().unwrap()).unwrap();
    tr_bh6.body_crc32c = crc32c(&kvt_t6[tr_off_t6 + 16..tr_off_t6 + 16 + tr_bh6.body_len as usize]);
    kvt_t6[tr_off_t6..tr_off_t6 + 16].copy_from_slice(&tr_bh6.encode());
    g_t6.write(kvt_path, &kvt_t6);
    let (out, res) = g_t6.run("verify --no-lease --format jsonl");
    assert_row(&out, res, kvt_path, "error", "T.6");
}

#[test]
fn t12_root_referencing_missing_part_is_a_t12_error() {
    let kvt_path = "tree/00000000-0000000000000001.kvt";
    let g2 = GoldenStore::new();
    let kvr_path = "tree/root-0000000000000001.kvr";
    g2.remove(kvt_path);
    let (out, res) = g2.run("verify --no-lease --format jsonl");
    assert_row(&out, res, kvr_path, "error", "T.12");
}

#[test]
fn t12_root_checkpoint_ahead_of_mark_is_a_t12_error() {
    let kvr_path = "tree/root-0000000000000001.kvr";
    let g3 = GoldenStore::new();
    let kvr = g3.read(kvr_path);
    let mut rt = TreeRoot::decode(&kvr).unwrap();
    rt.checkpoint.sequence = 99;
    g3.write(kvr_path, &rt.encode().unwrap());
    let (out, res) = g3.run("verify --no-lease --format jsonl");
    assert_row(&out, res, kvr_path, "error", "T.12");
}
