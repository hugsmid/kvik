//! A MANIFEST record with an unknown critical element is a version refusal on every open path (`format.md` A.14,
//! common rules).

mod common;

use std::path::Path;

use common::block_on;
use common::durable::World;
use kvik::OpenError;
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::layout::CompactedLayout;
use kvik_files::record::{Body, Publish, Record};
use kvik_log::block::encode_block;
use kvik_log::manifest::read_manifest;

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

/// The five shapes the brief names, each as the blocks to append from `epoch`.
pub fn cases(epoch: u64) -> Vec<(&'static str, Vec<u8>)> {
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

fn writer(w: &World, compaction: bool) -> Result<kvik::Store, OpenError> {
    let mut c = w.config();
    c.compaction.enabled = compaction;
    block_on(kvik::Store::open(c))
}

#[test]
fn a_store_whose_manifest_holds_an_unknown_critical_field_does_not_open() {
    for (i, (what, _)) in cases(1).into_iter().enumerate().take(4) {
        let w = store_with(&format!("critical{i}"), i);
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
        }
    }
}

/// `format.md` A.14: log segments are never retired by compaction; the record is invalid where its checks live, and
/// a writer holds the manifest it cannot trust rather than refusing as a version.
#[test]
fn a_publish_record_retiring_a_log_segment_is_invalid() {
    let (_, block) = cases(2).remove(4);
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
