//! A manifest cut inside the last record's trailing padding (`format.md` A.2, Q-4451): complete, kept, and its
//! padding written again before the next append.
mod dirs_rig;

use dirs_rig::*;
use kvik_log::manifest::{LossCause, LostRange, RECORD_LOST_RANGE};

const BLOCK_HEADER: u64 = 16;

fn loss(at: u64, time_before: Option<i64>) -> LostRange {
    LostRange {
        identity: (0, at),
        first: (0, at),
        last: (0, at),
        file_id: 1,
        offset: 0,
        length: 0,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before,
        time_after: None,
        extends: false,
        stamp: None,
    }
}

/// A closed store whose manifest ends in a record with padding after its body; the manifest's bytes and that
/// record's offset, unaligned end and aligned end.
fn store_ending_in_padding() -> (Rig, Vec<u8>, u64, u64, u64) {
    let mut r = Rig::new(cfg());
    ingest(&mut r, 20, 0);
    r.settle();
    r.dirs = None;
    r.w = None;
    let path = dir().join("MANIFEST");
    let mut bytes = r.fs.read(&path).unwrap();
    let m = read_manifest(&bytes, &STORE_ID).unwrap();
    bytes.truncate(m.valid_end as usize);
    // Field 10 is 12 bytes, so one of the two bodies leaves 4 bytes of padding.
    for time_before in [None, Some(T0)] {
        let rec = encode_record(
            RECORD_LOST_RANGE,
            m.last_epoch() + 1,
            0,
            T0,
            Some(&loss(1, time_before)),
        );
        let body_len = u64::from(u32::from_le_bytes(rec[4..8].try_into().unwrap()));
        if !(BLOCK_HEADER + body_len).is_multiple_of(8) {
            let offset = bytes.len() as u64;
            bytes.extend_from_slice(&rec);
            rewrite(&r, &path, &bytes);
            return (
                r,
                bytes,
                offset,
                offset + BLOCK_HEADER + body_len,
                offset + rec.len() as u64,
            );
        }
    }
    panic!("no lost-range record leaves padding");
}

#[test]
fn writer_start_keeps_a_record_cut_in_its_padding_and_rewrites_the_padding() {
    let (mut r, full, offset, unaligned, aligned) = store_ending_in_padding();
    assert!(aligned > unaligned);
    let path = dir().join("MANIFEST");
    for cut in unaligned..aligned {
        rewrite(&r, &path, &full[..cut as usize]);
        r.open();
        r.dirs = None;
        r.w = None;
        let after = r.fs.read(&path).unwrap();
        let m = read_manifest(&after, &STORE_ID).unwrap();
        assert!(!m.torn, "cut {cut}");
        assert!(
            m.records
                .iter()
                .any(|x| x.offset == offset && x.end == aligned),
            "cut {cut}"
        );
        assert_eq!(
            after[..aligned as usize],
            full[..aligned as usize],
            "cut {cut}"
        );
        assert_eq!(
            after.len() as u64 % 8,
            0,
            "cut {cut}: an append after an unaligned end"
        );
    }
}

#[test]
fn writer_start_drops_a_record_cut_one_byte_before_its_body_ends() {
    let (mut r, full, offset, unaligned, _) = store_ending_in_padding();
    let path = dir().join("MANIFEST");
    rewrite(&r, &path, &full[..unaligned as usize - 1]);
    r.open();
    r.w = None;
    let after = r.fs.read(&path).unwrap();
    let m = read_manifest(&after, &STORE_ID).unwrap();
    assert!(
        m.records.iter().all(|x| x.offset < offset),
        "the torn record is dropped"
    );
    assert!(!m.torn);
    assert_eq!(after[..offset as usize], full[..offset as usize]);
}

#[test]
fn writer_start_survives_every_cut_of_the_last_record() {
    let (mut r, full, offset, _, aligned) = store_ending_in_padding();
    let path = dir().join("MANIFEST");
    for cut in offset..=aligned {
        rewrite(&r, &path, &full[..cut as usize]);
        r.open();
        r.dirs = None;
        r.w = None;
        let m = read_manifest(&r.fs.read(&path).unwrap(), &STORE_ID).unwrap();
        assert!(!m.torn, "cut {cut}");
    }
}

#[test]
fn store_descriptor_cut_in_its_padding_is_complete_and_cut_in_its_body_is_not() {
    let d = kvik_log::store::StoreDescriptor {
        store_id: STORE_ID,
        created_at: T0,
        // Fields of 8 and 12 bytes: a body of 20, padded to 24.
        site_zone: "UTC".into(),
        tzdata: "2026a".into(),
        software: None,
    };
    let full = d.encode().unwrap();
    let body_len = u64::from(u32::from_le_bytes(full[68..72].try_into().unwrap()));
    let unaligned = 64 + BLOCK_HEADER + body_len;
    assert!(
        unaligned < full.len() as u64,
        "the descriptor leaves padding"
    );
    for cut in unaligned..full.len() as u64 {
        assert_eq!(
            kvik_log::store::StoreDescriptor::decode(&full[..cut as usize]).unwrap(),
            d,
            "cut {cut}"
        );
    }
    assert!(kvik_log::store::StoreDescriptor::decode(&full[..unaligned as usize - 1]).is_err());
}
