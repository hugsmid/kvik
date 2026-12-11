//! A manifest cut inside the last record's trailing padding (`format.md` A.2, Q-4451): complete, kept, and its
//! padding written again before the next append.
mod dirs_rig;

use dirs_rig::*;
use kvik_log::block::encode_block;
use kvik_log::fs::OpenMode;
use kvik_log::manifest::{LossCause, LostRange, RECORD_LOST_RANGE};
use kvik_log::reader::{LogReader, ReaderConfig};
use kvik_log::writer::SystemClock;

const BLOCK_HEADER: u64 = 16;

fn loss(at: u64, time_before: Option<i64>) -> LostRange {
    LostRange {
        positions: None,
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

/// A store whose manifest ends in a lost-range record for `at`, with an ignorable last field of `extra` bytes so that
/// `extra` in 0..8 gives every padding width (`format.md` A.2); `None` when the record leaves no padding.
fn record_with_padding(at: u64, epoch: u64, extra: usize) -> Option<(Vec<u8>, u64)> {
    let rec = encode_record(RECORD_LOST_RANGE, epoch, 0, T0, Some(&loss(at, None)));
    let body_len = u32::from_le_bytes(rec[4..8].try_into().unwrap()) as usize;
    let mut body = rec[BLOCK_HEADER as usize..BLOCK_HEADER as usize + body_len].to_vec();
    body.extend_from_slice(&0xff00u16.to_le_bytes());
    body.extend_from_slice(&(extra as u16).to_le_bytes());
    body.resize(body.len() + extra, 0xa5);
    let mut out = Vec::new();
    encode_block(RECORD_LOST_RANGE, 0, &body, &mut out).unwrap();
    (!body.len().is_multiple_of(8)).then_some((out, BLOCK_HEADER + body.len() as u64))
}

/// A closed store whose manifest ends in a record with padding after its body; the manifest's bytes and that
/// record's offset, unaligned end and aligned end.
fn store_ending_in_padding(extra: usize) -> Option<(Rig, Vec<u8>, u64, u64, u64)> {
    let mut r = Rig::new(cfg());
    ingest(&mut r, 20, 0);
    r.settle();
    r.dirs = None;
    r.w = None;
    let path = dir().join("MANIFEST");
    let mut bytes = r.fs.read(&path).unwrap();
    let m = read_manifest(&bytes, &STORE_ID).unwrap();
    bytes.truncate(m.valid_end as usize);
    let (rec, unpadded) = record_with_padding(1, m.last_epoch() + 1, extra)?;
    let offset = bytes.len() as u64;
    bytes.extend_from_slice(&rec);
    rewrite(&r, &path, &bytes);
    Some((
        r,
        bytes,
        offset,
        offset + unpadded,
        offset + rec.len() as u64,
    ))
}

/// Every padding width 1..=7.
fn every_padding() -> impl Iterator<Item = (Rig, Vec<u8>, u64, u64, u64)> {
    (0..8).filter_map(store_ending_in_padding)
}

fn reader(r: &Rig) -> LogReader {
    LogReader::open(ReaderConfig::new(
        dir().to_str().unwrap(),
        Arc::new(r.fs.clone()),
        Arc::new(SystemClock::default()),
        Some([1; 16]),
        [9; 16],
    ))
    .unwrap()
}

fn holds_loss(rd: &LogReader, at: u64) -> bool {
    rd.lost_ranges().iter().any(|l| l.identity == (0, at))
}

#[test]
fn the_fixtures_cover_every_padding_width() {
    let widths: Vec<u64> = every_padding().map(|(_, _, _, u, a)| a - u).collect();
    assert_eq!(widths.len(), 7);
    assert!((1..8).all(|w| widths.contains(&w)), "{widths:?}");
}

/// Q-4475: a reader that checks a manifest cut in its padding holds the aligned end, so it sees the record the start
/// keeps and what is appended after it.
#[test]
fn a_reader_that_saw_a_cut_in_the_padding_sees_the_appends_after_the_start() {
    for (mut r, full, _, unaligned, aligned) in every_padding() {
        let path = dir().join("MANIFEST");
        for cut in unaligned..aligned {
            rewrite(&r, &path, &full[..cut as usize]);
            let mut rd = reader(&r);
            rd.refresh().unwrap();
            assert!(holds_loss(&rd, 1), "cut {cut}");
            r.open();
            r.dirs = None;
            r.w = None;
            let after = r.fs.read(&path).unwrap();
            let epoch = read_manifest(&after, &STORE_ID).unwrap().last_epoch() + 1;
            let next = encode_record(RECORD_LOST_RANGE, epoch, 0, T0, Some(&loss(2, None)));
            let f = r.fs.open(&path, OpenMode::ReadWrite).unwrap();
            f.write_at(&next, after.len() as u64).unwrap();
            rd.refresh().unwrap();
            assert!(
                holds_loss(&rd, 1) && holds_loss(&rd, 2),
                "cut {cut} of {unaligned}..{aligned}"
            );
        }
    }
}

/// Q-4475 for the tail read: a reader that held a clean end and then reads a record cut in its padding.
#[test]
fn a_reader_that_read_a_cut_in_the_padding_as_a_tail_sees_the_appends_after_the_start() {
    for (mut r, full, offset, unaligned, aligned) in every_padding() {
        let path = dir().join("MANIFEST");
        for cut in unaligned..aligned {
            rewrite(&r, &path, &full[..offset as usize]);
            let mut rd = reader(&r);
            rd.refresh().unwrap();
            assert!(!holds_loss(&rd, 1), "cut {cut}");
            append(&r, &full[offset as usize..cut as usize], offset);
            rd.refresh().unwrap();
            assert!(holds_loss(&rd, 1), "cut {cut}");
            r.open();
            r.dirs = None;
            r.w = None;
            let after = r.fs.read(&path).unwrap();
            let epoch = read_manifest(&after, &STORE_ID).unwrap().last_epoch() + 1;
            let next = encode_record(RECORD_LOST_RANGE, epoch, 0, T0, Some(&loss(2, None)));
            append(&r, &next, after.len() as u64);
            rd.refresh().unwrap();
            assert!(holds_loss(&rd, 2), "cut {cut} of {unaligned}..{aligned}");
        }
    }
}

/// Writes `bytes` into the manifest at `at` in place, keeping the file's identity.
fn append(r: &Rig, bytes: &[u8], at: u64) {
    let f =
        r.fs.open(&dir().join("MANIFEST"), OpenMode::ReadWrite)
            .unwrap();
    f.write_at(bytes, at).unwrap();
}

#[test]
fn writer_start_keeps_a_record_cut_in_its_padding_and_rewrites_the_padding() {
    for (mut r, full, offset, unaligned, aligned) in every_padding() {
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
}

#[test]
fn writer_start_drops_a_record_cut_one_byte_before_its_body_ends() {
    for (mut r, full, offset, unaligned, _) in every_padding() {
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
}

#[test]
fn writer_start_survives_every_cut_of_the_last_record() {
    for (mut r, full, offset, _, aligned) in every_padding() {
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

/// Q-7093 against the aligned end: a manifest cut in place inside its last record's padding still extends the
/// held one, so a cut stays live; cut inside the record's body, it does not, and every cut ends.
#[test]
fn a_manifest_cut_inside_its_last_records_padding_still_extends_the_held_one() {
    for (r, full, _, unaligned, aligned) in every_padding() {
        let path = dir().join("MANIFEST");
        for cut in unaligned - 1..aligned {
            rewrite(&r, &path, &full);
            let mut rd = reader(&r);
            let c = rd.hold();
            let f = r.fs.open(&path, OpenMode::ReadWrite).unwrap();
            f.set_len(cut).unwrap();
            rd.refresh().unwrap();
            assert_eq!(
                rd.check_cut(c.id).is_ok(),
                cut >= unaligned,
                "cut {cut} of {unaligned}..{aligned}"
            );
        }
    }
}
