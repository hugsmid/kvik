//! A MANIFEST record with an unknown critical element is a version refusal on every open path (`format.md` A.14,
//! common rules), and so is a commit block with an undefined flag (A.7).

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use common::block_on;
use common::durable::{World, gauge, num};
use kvik::{Live, OpenError, QueryError};
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::layout::CompactedLayout;
use kvik_files::record::{Body, Publish, Record};
use kvik_files::restore::RestoreRecord;
use kvik_log::batch::SegmentIdentity;
use kvik_log::block::encode_block;
use kvik_log::crc::crc32c;
use kvik_log::manifest::{LossCause, LostRange, read_manifest};
use kvik_log::mark::ResetStamp;
use kvik_log::name::SegmentName;
use kvik_log::scan::{ScanLimit, scan};

fn desc(k: u8, id: u64, inputs: Vec<FileRef>) -> FileDescription {
    FileDescription {
        kind: k,
        class: if k == kind::COMPACTED {
            FileClass::Current
        } else {
            FileClass::None
        },
        generation: 0,
        file_id: id,
        range: Some(((0, 1), (0, 2))),
        hash: [7; 32],
        inputs,
    }
}

fn compacted(id: u64) -> FileDescription {
    desc(
        kind::COMPACTED,
        id,
        vec![FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: 1,
        }],
    )
}

fn layout(id: u64) -> CompactedLayout {
    CompactedLayout {
        file_id: id,
        level: 0,
        period_start: 0,
        period_len: 86_400_000_000_000,
        run_id: id,
        run_count: 1,
        min_t: 0,
        max_reach: 0,
        first_commit_time: 1,
        last_commit_time: 2,
        fact_count: 2,
        positions: vec![(0, 2)],
        has_entries: false,
        has_set_aside: false,
        complete: true,
        name_range: None,
    }
}

fn record(epoch: u64, body: Body) -> Vec<u8> {
    Record {
        epoch,
        generation: 0,
        written_at: 0,
        old_epoch: None,
        body,
        ignorable: Vec::new(),
    }
    .encode()
    .unwrap()
}

/// `block` with one more field `id` (four zero bytes) at the end of its field list.
fn with_field(block: &[u8], id: u16) -> Vec<u8> {
    with_value(block, id, &[0; 4])
}

/// `block` with one more field `id` holding `v` at the end of its field list.
fn with_value(block: &[u8], id: u16, v: &[u8]) -> Vec<u8> {
    let len = u32::from_le_bytes(block[4..8].try_into().unwrap()) as usize;
    let mut body = block[16..16 + len].to_vec();
    body.resize(body.len().div_ceil(4) * 4, 0);
    body.extend_from_slice(&id.to_le_bytes());
    body.extend_from_slice(&(v.len() as u16).to_le_bytes());
    body.extend_from_slice(v);
    let mut out = Vec::new();
    encode_block(block[0], block[1], &body, &mut out).unwrap();
    out
}

/// `block` with byte `at` of its body set to `v`.
fn with_body_byte(block: &[u8], at: usize, v: u8) -> Vec<u8> {
    let len = u32::from_le_bytes(block[4..8].try_into().unwrap()) as usize;
    let mut body = block[16..16 + len].to_vec();
    body[at] = v;
    let mut out = Vec::new();
    encode_block(block[0], block[1], &body, &mut out).unwrap();
    out
}

fn publish(
    published: Vec<FileDescription>,
    retired: Vec<FileDescription>,
    layouts: Vec<CompactedLayout>,
) -> Body {
    Body::Publish(Publish {
        left_out: Vec::new(),
        layouts,
        published,
        retired,
    })
}

/// A file-scoped lost range whose scope (field 14) is `scope`.
fn lost_with_scope(epoch: u64, scope: u8) -> Vec<u8> {
    let b = record(
        epoch,
        Body::LostRange(LostRange {
            identity: (0, 1),
            first: (0, 1),
            last: (0, 2),
            file_id: 9,
            offset: 0,
            length: 64,
            cause: LossCause::Corruption,
            boot_id: [3; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
            positions: Some(2),
        }),
    );
    let at = find(&b, &[14, 0, 1, 0, 2]) + 4;
    with_body_byte(&b, at, scope)
}

/// The shapes, each as the blocks to append from `epoch`.
fn cases(epoch: u64) -> Vec<(&'static str, Vec<u8>)> {
    let empty = |e| record(e, Body::Empty);
    let p = record(epoch, publish(vec![compacted(9)], vec![], vec![]));
    let s = record(
        epoch,
        Body::Sealed(vec![desc(kind::LOG_SEGMENT, 9, vec![])]),
    );
    let l = record(epoch, publish(vec![compacted(9)], vec![], vec![layout(9)]));
    let flag_at = find(&l, &layout(9).encode()) + 2;
    let r = with_value(&p, 2, &desc(kind::LOG_SEGMENT, 1, vec![]).encode());
    vec![
        ("empty with field 7", with_field(&empty(epoch), 7)),
        (
            "middle publish with field 9",
            [with_field(&p, 9), empty(epoch + 1)].concat(),
        ),
        (
            "middle sealed with field 9",
            [with_field(&s, 9), empty(epoch + 1)].concat(),
        ),
        (
            "publish with layout flag 0x10",
            with_body_byte(&l, flag_at, 0x10 | l[16 + flag_at]),
        ),
        (
            "middle lost range with scope 1",
            [lost_with_scope(epoch, 1), empty(epoch + 1)].concat(),
        ),
        ("publish retiring a .kvl", r),
    ]
}

/// The offset in the block's body of `needle`.
fn find(block: &[u8], needle: &[u8]) -> usize {
    block[16..]
        .windows(needle.len())
        .position(|w| w == needle)
        .unwrap()
}

fn manifest(w: &World) -> (std::path::PathBuf, u64, usize) {
    let dir = Path::new(&w.dir);
    let store_id = kvik_log::store::read_descriptor(&*w.fs, dir)
        .unwrap()
        .store_id;
    let path = dir.join("MANIFEST");
    let m = read_manifest(&w.fs.read(&path).unwrap(), &store_id).unwrap();
    (path, m.last_epoch() + 1, m.valid_end as usize)
}

fn store_with(name: &str, i: usize) -> World {
    let w = World::new(name);
    block_on(w.open().shutdown()).unwrap();
    let (path, epoch, end) = manifest(&w);
    w.fs.poke(&path, end, &cases(epoch)[i].1);
    w
}

/// Every file's bytes, except the lock's, the leases' and the status file's.
fn files(w: &World) -> BTreeMap<PathBuf, Vec<u8>> {
    let kept = |p: &PathBuf| {
        !p.ends_with("LOCK") && !p.ends_with("STATUS") && p.extension().is_none_or(|e| e != "lease")
    };
    let paths = w.fs.paths().into_iter().filter(kept);
    paths
        .filter_map(|p| Some((p.clone(), w.fs.read(&p)?)))
        .collect()
}

fn writer(w: &World, compaction: bool) -> Result<kvik::Store, OpenError> {
    let mut c = w.config();
    c.compaction.enabled = compaction;
    block_on(kvik::Store::open(c))
}

#[test]
fn a_store_whose_manifest_holds_an_unknown_critical_field_does_not_open() {
    for (i, (what, _)) in cases(1).into_iter().enumerate().take(5) {
        let w = store_with(&format!("critical{i}"), i);
        let before = files(&w);
        let r = kvik::Reader::open(kvik::ReaderConfig::new(&w.dir).env(w.env()));
        assert!(
            matches!(r, Err(OpenError::UnsupportedFormat { .. })),
            "{what}: reader"
        );
        for compaction in [false, true] {
            let s = writer(&w, compaction);
            assert!(
                matches!(s, Err(OpenError::UnsupportedFormat { .. })),
                "{what}: writer, compaction {compaction}"
            );
            assert!(
                files(&w) == before,
                "{what}: compaction {compaction}: a file changed"
            );
        }
    }
}

/// A record of a type kept for a later version, at `epoch`, with one field.
fn later(t: u8, epoch: u64) -> Vec<u8> {
    let mut body = epoch.to_le_bytes().to_vec();
    body.resize(24, 0);
    body.extend_from_slice(&[1, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let mut out = Vec::new();
    encode_block(t, 0, &body, &mut out).unwrap();
    out
}

/// Part `i` of 2 of a restore record, at epoch `i`.
fn restore_part(i: u8) -> Vec<u8> {
    let body = RestoreRecord {
        generation: 1,
        stamp: ResetStamp {
            sequence: 1,
            nonce: 9,
        },
        source_generation: 0,
        restored_end: (0, 0),
        carried_ends: vec![],
        losses: vec![],
        acknowledgements: vec![],
        entry_losses: vec![],
        files: vec![],
        file_losses: vec![],
        file_loss_acks: vec![],
        log_loss_acks: Vec::new(),
        drill: false,
    }
    .to_body();
    let whole = record(u64::from(i), body);
    with_value(&whole, 19, &[i, 0, 0, 0, 2, 0, 0, 0])
}

/// The records of `blocks` in place of every record of the manifest, the rest of the file zeroed.
fn with_head(m: &[u8], blocks: &[&[u8]]) -> Vec<u8> {
    let mut out = [&m[..64], &blocks.concat()].concat();
    out.resize(out.len().max(m.len()), 0);
    out
}

/// `m` with one bit of the body of the record at `at` changed.
fn damaged(mut m: Vec<u8>, at: usize) -> Vec<u8> {
    m[at + 16 + 9] ^= 1;
    m
}

/// Q-13538: the types and fields `format.md` A.14 keeps for a later version, as that version could write them.
#[test]
fn a_store_whose_manifest_holds_a_reserved_type_or_field_does_not_open_and_no_byte_changes() {
    let make = |m: &[u8], epoch: u64, end: usize| -> Vec<(&'static str, &'static str, Vec<u8>)> {
        let append = |b: Vec<u8>| [&m[..end], &b].concat();
        let joined = append(later(0x2C, epoch));
        let p = record(epoch, publish(vec![compacted(9)], vec![], vec![]));
        let from_log = append(with_field(&p, 4));
        let run = [later(0x2D, 1), later(0x2D, 2), record(3, Body::Empty)];
        let run = with_head(m, &run.each_ref().map(Vec::as_slice));
        let second = 64 + later(0x2D, 1).len();
        let parts = with_head(m, &[&restore_part(1), &restore_part(2)]);
        let (c, d) = ("block type 0x2c", "block type 0x2d");
        let (f, g) = ("field 4 of entry type 33", "field 19 of entry type 37");
        vec![
            ("joined", c, joined.clone()),
            ("joined after damage", c, damaged(joined, 64)),
            ("snapshot", d, run.clone()),
            ("snapshot, part 1 damaged", d, damaged(run.clone(), 64)),
            ("snapshot, part 2 damaged", d, damaged(run, second)),
            ("made from the log", f, from_log.clone()),
            ("made from the log after damage", f, damaged(from_log, 64)),
            ("restore in parts", g, parts),
        ]
    };
    for i in 0..8 {
        let w = World::new(&format!("reserved{i}"));
        block_on(w.open().shutdown()).unwrap();
        let (path, epoch, end) = manifest(&w);
        let (what, element, bytes) = make(&w.fs.read(&path).unwrap(), epoch, end).remove(i);
        w.fs.poke(&path, 0, &bytes);
        let before = files(&w);
        assert_eq!(before[&path], bytes, "{what}");
        let refused = |r: Option<OpenError>, how: &str| {
            match r {
                Some(OpenError::UnsupportedFormat { file, detail, .. }) => {
                    assert_eq!(file, path, "{what}: {how}");
                    assert!(detail.contains(element), "{what}: {how}: {detail}");
                }
                other => panic!("{what}: {how}: {other:?}"),
            }
            assert!(files(&w) == before, "{what}: {how}: a file changed");
        };
        let r = kvik::Reader::open(kvik::ReaderConfig::new(&w.dir).env(w.env()));
        refused(r.err(), "reader");
        for compaction in [false, true] {
            let how = format!("writer, compaction {compaction}");
            refused(writer(&w, compaction).err(), &how);
        }
    }
}

/// `format.md` A.14: log segments are never retired by compaction; the record is invalid where its checks live, and
/// a writer holds the manifest it cannot trust rather than refusing as a version.
#[test]
fn a_publish_record_retiring_a_log_segment_is_invalid() {
    let (_, block) = cases(2).remove(5);
    let len = u32::from_le_bytes(block[4..8].try_into().unwrap()) as usize;
    assert_eq!(
        Record::decode(block[0], false, &block[16..16 + len]),
        Err(kvik_files::record::RecordError::Invalid(
            "a log segment retired"
        ))
    );
}

/// A reader that opened before the record was written refuses it on its next refresh, naming the manifest.
#[test]
fn a_reader_refuses_an_unknown_critical_field_written_after_it_opened() {
    let w = World::new("critical-late");
    block_on(w.open().shutdown()).unwrap();
    let r = kvik::Reader::open(kvik::ReaderConfig::new(&w.dir).env(w.env())).unwrap();
    let (path, epoch, end) = manifest(&w);
    w.fs.poke(&path, end, &cases(epoch)[0].1);
    match r.refresh() {
        Err(kvik::QueryError::UnsupportedFormat { file, .. }) => assert_eq!(file, path),
        other => panic!("{other:?}"),
    }
}

/// Sets the commit flags of the batch `back` before the last in the segment holding the most, checksums included;
/// its path and the commit block's offset.
fn flag_commit(w: &World, back: usize, flags: u32) -> (PathBuf, usize) {
    let store_id = kvik_log::store::read_descriptor(&*w.fs, Path::new(&w.dir))
        .unwrap()
        .store_id;
    let commits = |path: &Path, bytes: &[u8]| -> Vec<u64> {
        let name = SegmentName::parse(path.file_name().unwrap().to_str().unwrap()).unwrap();
        let id = SegmentIdentity {
            store_id,
            file_id: name.file_id,
            generation: 0,
        };
        scan(bytes, &id, ScanLimit::End).map_or(Vec::new(), |r| {
            r.batches.iter().map(|b| b.commit_offset()).collect()
        })
    };
    let (path, bytes, offsets) = w
        .segments()
        .into_iter()
        .map(|(p, b)| {
            let c = commits(&p, &b);
            (p, b, c)
        })
        .max_by_key(|(_, _, c)| c.len())
        .unwrap();
    let at = offsets[offsets.len() - 1 - back] as usize;
    let mut block = bytes[at..at + 64].to_vec();
    block[60..64].copy_from_slice(&flags.to_le_bytes());
    let body = crc32c(&block[16..]);
    block[8..12].copy_from_slice(&body.to_le_bytes());
    let header = crc32c(&block[..12]);
    block[12..16].copy_from_slice(&header.to_le_bytes());
    w.fs.poke(&path, at, &block);
    (path, at)
}

/// Q-4140, Q-12976. After the power loss the mark lags behind the batch, so a reader process sees nothing of it.
#[test]
fn a_store_whose_log_holds_a_commit_with_an_undefined_flag_does_not_open() {
    for (clean, flags, back) in [(true, 1, 0), (true, 1 << 7, 2), (false, 1, 2)] {
        let case = format!("clean {clean}, flags {flags:#x}, {back} before the last");
        let mut w = World::new(&format!("commit-flag-{clean}-{flags}"));
        let s = w.open();
        let id = block_on(s.define_series(gauge("a/b/c"))).unwrap();
        for k in 0..3 {
            block_on(s.emit(&[num(id, k, k as f64)])).unwrap();
        }
        if clean {
            block_on(s.shutdown()).unwrap();
        } else {
            w.power_loss(s);
        }
        let (path, at) = flag_commit(&w, back, flags);
        let before = files(&w);
        match w.reader().live(id) {
            Err(QueryError::UnsupportedFormat { file, .. }) if clean => {
                assert_eq!(file, path, "{case}");
            }
            Ok(Live::None) if !clean => {}
            other => panic!("{case}: reader {other:?}"),
        }
        match block_on(kvik::Store::open(w.config())) {
            Err(OpenError::UnsupportedFormat { file, offset, .. }) => {
                assert_eq!((file, offset), (path, Some(at as u64)), "{case}");
            }
            Err(e) => panic!("{case}: {e:?}"),
            Ok(_) => panic!("{case}: opened"),
        }
        assert!(files(&w) == before, "{case}: a file changed");
    }
}
