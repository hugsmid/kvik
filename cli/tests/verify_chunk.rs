//! `kvik verify` on compacted chunk files and the chunk index (format-compacted.md).

mod verify_support;

use verify_support::*;

#[test]
fn b1_compacted_file_crc_mismatch_is_a_b1_error() {
    let g = GoldenStore::new();
    let path = "data/00000000-0000000000000001.kvc";
    let mut kvc = g.read(path);
    let end_off = kvc.len() - 16;
    let trailer_off = decode_end_marker(&kvc[end_off..]).unwrap() as usize;
    let tr_hdr_raw: [u8; 16] = kvc[trailer_off..trailer_off + 16].try_into().unwrap();
    let mut tr_bh = BlockHeader::decode(&tr_hdr_raw).unwrap();
    kvc[trailer_off + 16 + 120] ^= 0xFF;
    tr_bh.body_crc32c = crc32c(&kvc[trailer_off + 16..trailer_off + 16 + tr_bh.body_len as usize]);
    kvc[trailer_off..trailer_off + 16].copy_from_slice(&tr_bh.encode());
    g.write(path, &kvc);

    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, path, "error", "B.1");
}

#[test]
fn b2_chunk_index_hash_mismatch_is_a_b2_error() {
    let g = GoldenStore::new();
    let kvc_path = "data/00000000-0000000000000001.kvc";
    let kvi_path = "data/00000000-0000000000000001.kvi";
    let kvc = g.read(kvc_path);
    let cf = CompactedFile::open(
        kvc.as_slice(),
        &ChunkId {
            store_id: STORE_ID,
            generation: 0,
            file_id: 1,
        },
        None,
    )
    .unwrap();
    let mut wrong_hash = g.kvc1_hash;
    wrong_hash[0] ^= 0xFF;
    let kvi = extract_chunk_index(&cf, wrong_hash).unwrap();
    g.write(kvi_path, &kvi);

    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, kvi_path, "error", "B.2");
}

#[test]
fn c11_corrupt_chunk_block_body_is_a_c11_error() {
    let g = GoldenStore::new();
    let kvc_path = "data/00000000-0000000000000001.kvc";
    let mut kvc = g.read(kvc_path);
    let mut off = HEADER_LEN;
    let mut data_off = None;
    let mut dir_off = None;
    let mut index_off = None;
    let mut root_off = None;
    let end_off = kvc.len() - 16;
    let trailer_off = decode_end_marker(&kvc[end_off..]).unwrap() as usize;

    while off < trailer_off {
        let raw_hdr: [u8; 16] = kvc[off..off + 16].try_into().unwrap();
        let bh = BlockHeader::decode(&raw_hdr).unwrap();
        match bh.block_type {
            0x30 => data_off = Some(off),
            0x31 => dir_off = Some(off),
            0x34 => index_off = Some(off),
            0x35 => root_off = Some(off),
            _ => {}
        }
        off += bh.block_len() as usize;
    }

    let d_off = data_off.unwrap();
    let raw_dh: [u8; 16] = kvc[d_off..d_off + 16].try_into().unwrap();
    let mut dbh = BlockHeader::decode(&raw_dh).unwrap();
    kvc[d_off + 16] = 99;
    dbh.body_crc32c = crc32c(&kvc[d_off + 16..d_off + 16 + dbh.body_len as usize]);
    kvc[d_off..d_off + 16].copy_from_slice(&dbh.encode());

    let old_dcrc = u32::from_le_bytes(raw_dh[8..12].try_into().unwrap()).to_le_bytes();
    let new_dcrc = dbh.body_crc32c.to_le_bytes();
    let cdir_off = dir_off.unwrap();
    let raw_cdir: [u8; 16] = kvc[cdir_off..cdir_off + 16].try_into().unwrap();
    let mut cdir_bh = BlockHeader::decode(&raw_cdir).unwrap();
    let pos_dcrc = kvc[cdir_off + 16..cdir_off + 16 + cdir_bh.body_len as usize]
        .windows(4)
        .position(|w| w == old_dcrc)
        .unwrap();
    kvc[cdir_off + 16 + pos_dcrc..cdir_off + 16 + pos_dcrc + 4].copy_from_slice(&new_dcrc);
    cdir_bh.body_crc32c = crc32c(&kvc[cdir_off + 16..cdir_off + 16 + cdir_bh.body_len as usize]);
    kvc[cdir_off..cdir_off + 16].copy_from_slice(&cdir_bh.encode());

    let old_cdir_crc = u32::from_le_bytes(raw_cdir[8..12].try_into().unwrap()).to_le_bytes();
    let ioff = index_off.unwrap();
    let raw_idx: [u8; 16] = kvc[ioff..ioff + 16].try_into().unwrap();
    let mut idx_bh = BlockHeader::decode(&raw_idx).unwrap();
    let pos_icrc = kvc[ioff + 16..ioff + 16 + idx_bh.body_len as usize]
        .windows(4)
        .position(|w| w == old_cdir_crc)
        .unwrap();
    kvc[ioff + 16 + pos_icrc..ioff + 16 + pos_icrc + 4]
        .copy_from_slice(&cdir_bh.body_crc32c.to_le_bytes());
    idx_bh.body_crc32c = crc32c(&kvc[ioff + 16..ioff + 16 + idx_bh.body_len as usize]);
    kvc[ioff..ioff + 16].copy_from_slice(&idx_bh.encode());

    let old_idx_crc = u32::from_le_bytes(raw_idx[8..12].try_into().unwrap()).to_le_bytes();
    let roff = root_off.unwrap();
    let raw_rt: [u8; 16] = kvc[roff..roff + 16].try_into().unwrap();
    let mut rt_bh = BlockHeader::decode(&raw_rt).unwrap();
    let pos_rcrc = kvc[roff + 16..roff + 16 + rt_bh.body_len as usize]
        .windows(4)
        .position(|w| w == old_idx_crc)
        .unwrap();
    kvc[roff + 16 + pos_rcrc..roff + 16 + pos_rcrc + 4]
        .copy_from_slice(&idx_bh.body_crc32c.to_le_bytes());
    rt_bh.body_crc32c = crc32c(&kvc[roff + 16..roff + 16 + rt_bh.body_len as usize]);
    kvc[roff..roff + 16].copy_from_slice(&rt_bh.encode());

    let raw_tr: [u8; 16] = kvc[trailer_off..trailer_off + 16].try_into().unwrap();
    let mut tr_bh = BlockHeader::decode(&raw_tr).unwrap();
    let fcrc = crc32c(&kvc[..trailer_off]);
    kvc[trailer_off + 16 + 120..trailer_off + 16 + 124].copy_from_slice(&fcrc.to_le_bytes());
    kvc[trailer_off + 16 + 124..trailer_off + 16 + 128]
        .copy_from_slice(&rt_bh.body_crc32c.to_le_bytes());
    tr_bh.body_crc32c = crc32c(&kvc[trailer_off + 16..trailer_off + 16 + tr_bh.body_len as usize]);
    kvc[trailer_off..trailer_off + 16].copy_from_slice(&tr_bh.encode());

    let new_kvc_hash: [u8; 32] = Sha256::digest(&kvc).into();
    let mut man = g.read("MANIFEST");
    let hi = man.windows(32).position(|w| w == g.kvc1_hash).unwrap();
    man[hi..hi + 32].copy_from_slice(&new_kvc_hash);
    let mut m_off = HEADER_LEN;
    while m_off < man.len() {
        let rh: [u8; 16] = man[m_off..m_off + 16].try_into().unwrap();
        let bl = u32::from_le_bytes(rh[4..8].try_into().unwrap()) as usize;
        if hi >= m_off + 16 && hi < m_off + 16 + bl {
            let mut h = BlockHeader::decode(&rh).unwrap();
            h.body_crc32c = crc32c(&man[m_off + 16..m_off + 16 + bl]);
            man[m_off..m_off + 16].copy_from_slice(&h.encode());
            break;
        }
        m_off += (16 + bl).div_ceil(8) * 8;
    }
    g.write("MANIFEST", &man);
    g.write(kvc_path, &kvc);
    g.remove("data/00000000-0000000000000001.kvi");

    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, kvc_path, "error", "C.11");
}

#[test]
fn b2_chunk_index_trailer_disagreeing_with_its_compacted_file_is_a_b2_error() {
    let g = GoldenStore::new();
    let id = ChunkId {
        store_id: STORE_ID,
        generation: 0,
        file_id: 1,
    };
    let desc = ChunkDesc {
        class: ChunkClass::Current,
        level: ChunkLevel::L0,
        period_start: T0,
        period_len: 1_440 * 60 * S,
        run_id: 2,
        run_count: 1,
        inputs: vec![ChunkInput {
            kind: 1,
            file_id: 1,
        }],
        name_range: Some(("site/meter/power".into(), "site/meter/power".into())),
        positions: vec![(0, 2)],
        has_entries: false,
        has_set_aside: false,
        complete: true,
    };
    let mut other = Vec::new();
    let mut cw = FileWriter::new(
        &mut other,
        id,
        T0 + 15 * S,
        &desc,
        vec![ChunkBatch {
            generation: 0,
            first_sequence: 2,
            last_sequence: 3,
            received_at: T0 + 10 * S,
            commit_time: T0 + 10 * S,
        }],
    )
    .unwrap();
    cw.series(ChunkSeries {
        series_id: 1,
        name: Some("site/meter/power".into()),
        reach: Reach::Point,
        facts: vec![
            ChunkFact::value(1, (0, 2), T0, 1, 100.0f64.to_bits()),
            ChunkFact::value(1, (0, 3), T0 + 10 * S, 1, 105.0f64.to_bits()),
        ],
        set_aside: Vec::new(),
    })
    .unwrap();
    cw.finish().unwrap();
    let kvc_path = "data/00000000-0000000000000001.kvc";
    assert_eq!(other.len(), g.read(kvc_path).len());
    let cf = CompactedFile::open(other.as_slice(), &id, None).unwrap();
    let kvi_path = "data/00000000-0000000000000001.kvi";
    g.write(kvi_path, &extract_chunk_index(&cf, g.kvc1_hash).unwrap());
    let (out, res) = g.run("verify --no-lease --format jsonl");
    assert_row(&out, res, kvi_path, "error", "B.2");
    assert!(
        find_row(&out, kvi_path).3.contains("trailer/layout"),
        "{out}"
    );
}
