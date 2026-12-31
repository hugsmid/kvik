//! A file of a newer major version is a version refusal that names the file and the version found, never damage
//! (`format.md` A.3, A.18; Q-7060).

mod common;

use std::path::Path;

use common::block_on;
use common::durable::World;
use kvik::OpenError;
use kvik_log::NEWER_VERSION;
use kvik_log::header::{FileHeader, HEADER_LEN};
use kvik_log::mark::{MARK_VERSION, SLOT_LEN, SLOT_OFFSETS};

fn newer_major(w: &World, path: &Path) {
    let b = w.fs.read(path).unwrap();
    let mut h = FileHeader::decode(&b[..HEADER_LEN]).unwrap();
    h.format_major = kvik_log::FORMAT_MAJOR + 1;
    w.fs.poke(path, 0, &h.encode());
}

fn assert_refused(r: Result<impl std::fmt::Debug, OpenError>, path: &Path, what: &str) {
    match r {
        Err(OpenError::UnsupportedFormat {
            file,
            found,
            supported,
            offset,
            detail,
        }) => {
            assert!(detail.starts_with(NEWER_VERSION), "{what}: {detail}");
            assert_eq!(file, path, "{what}");
            assert_eq!(found, u32::from(kvik_log::FORMAT_MAJOR) + 1, "{what}");
            assert_eq!(supported, u32::from(kvik_log::FORMAT_MAJOR), "{what}");
            assert_eq!(offset, Some(0), "{what}");
        }
        other => panic!("{what}: {other:?}"),
    }
}

fn refused_everywhere(name: &str, file: &str) {
    let w = World::new(name);
    block_on(w.open().shutdown()).unwrap();
    let path = Path::new(&w.dir).join(file);
    newer_major(&w, &path);
    let r = kvik::Reader::open(kvik::ReaderConfig::new(&w.dir).env(w.env()));
    assert_refused(r.map(|_| ()), &path, "reader");
    let s = block_on(kvik::Store::open(w.config()));
    assert_refused(s.map(|_| ()), &path, "writer");
}

#[test]
fn a_manifest_of_a_newer_major_is_unsupported_with_the_version_found_and_the_file_named() {
    refused_everywhere("newer-manifest", kvik_log::store::MANIFEST);
}

#[test]
fn a_store_file_of_a_newer_major_names_store_and_the_version() {
    refused_everywhere("newer-store", kvik_log::store::STORE);
}

#[test]
fn a_segment_of_a_newer_major_names_the_segment_once() {
    let w = World::new("newer-segment");
    block_on(w.open().shutdown()).unwrap();
    let path = w.segments().last().unwrap().0.clone();
    assert!(path.starts_with(&w.dir) && Path::new(&w.dir).is_relative());
    newer_major(&w, &path);
    let s = block_on(kvik::Store::open(w.config()));
    assert_refused(s.map(|_| ()), &path, "writer");
}

#[test]
fn a_cursor_file_of_a_newer_major_names_the_cursor_file() {
    use kvik_log::fs::{Fs, OpenMode};
    let w = World::new("newer-cursor");
    block_on(w.open().shutdown()).unwrap();
    let dir = Path::new(&w.dir).join(kvik_log::cursor::CURSORS_DIR);
    w.fs.create_dir_all(&dir).unwrap();
    let path = kvik_log::cursor::path(Path::new(&w.dir), "alarm");
    let mut h = FileHeader::new(kvik_log::header::kind::CURSOR, 0, 0, 0, [0; 16]);
    h.format_major = kvik_log::FORMAT_MAJOR + 1;
    let f = w.fs.open(&path, OpenMode::CreateNew).unwrap();
    f.write_at(&h.encode(), 0).unwrap();
    f.sync_all().unwrap();
    let s = block_on(kvik::Store::open(w.config()));
    assert_refused(s.map(|_| ()), &path, "writer");
}

/// Plants an unlisted sealed segment holding only a header at the file id after the mark's, in the mark's generation,
/// closing the store first (Q-12700).
fn unlisted_segment(name: &str, header: impl Fn(&mut FileHeader)) -> (World, std::path::PathBuf) {
    use kvik_log::fs::{Fs, OpenMode};
    let w = World::new(name);
    block_on(w.open().shutdown()).unwrap();
    let store_id = kvik_log::store::read_descriptor(&*w.fs, Path::new(&w.dir))
        .unwrap()
        .store_id;
    let mark = w.mark();
    // Above the segment created ahead: beside its `.open` the file would be a stray (A.12).
    let (generation, file_id) = (mark.generation, mark.file_id + 2);
    let path = Path::new(&w.dir)
        .join(kvik_log::store::LOG_DIR)
        .join(format!("{generation:08x}-{file_id:016x}.kvl"));
    let mut h = FileHeader::new(
        kvik_log::header::kind::LOG_SEGMENT,
        generation,
        file_id,
        0,
        store_id,
    );
    header(&mut h);
    let f = w.fs.open(&path, OpenMode::CreateNew).unwrap();
    f.write_at(&h.encode(), 0).unwrap();
    f.sync_all().unwrap();
    (w, path)
}

#[test]
fn an_unlisted_segment_of_a_newer_major_is_unsupported_at_open() {
    let (w, path) = unlisted_segment("unlisted-newer", |h| {
        h.format_major = kvik_log::FORMAT_MAJOR + 1
    });
    let s = block_on(kvik::Store::open(w.config()));
    assert_refused(s.map(|_| ()), &path, "writer");
    let r = kvik::Reader::open(kvik::ReaderConfig::new(&w.dir).env(w.env()));
    assert_refused(r.map(|_| ()), &path, "reader");
}

#[test]
fn an_unlisted_segment_of_another_kind_is_unsupported_at_open() {
    let (w, path) = unlisted_segment("unlisted-kind", |h| h.kind = kvik_log::header::kind::CURSOR);
    match block_on(kvik::Store::open(w.config())) {
        Err(OpenError::UnsupportedFormat { file, .. }) => assert_eq!(file, path),
        other => panic!("{:?}", other.map(|_| ())),
    }
    match kvik::Reader::open(kvik::ReaderConfig::new(&w.dir).env(w.env())) {
        Err(OpenError::UnsupportedFormat { file, .. }) => assert_eq!(file, path, "reader"),
        other => panic!("reader: {:?}", other.map(|_| ())),
    }
}

/// The refusals of a reader and of a writer.
fn refusals(w: &World) -> [(&'static str, OpenError); 2] {
    let r = kvik::Reader::open(kvik::ReaderConfig::new(&w.dir).env(w.env()));
    let s = block_on(kvik::Store::open(w.config()));
    [
        ("reader", r.map(|_| ()).unwrap_err()),
        ("writer", s.map(|_| ()).unwrap_err()),
    ]
}

#[test]
fn a_file_of_another_kind_does_not_claim_a_newer_version() {
    let (w, _) = unlisted_segment("kind-words", |h| h.kind = kvik_log::header::kind::CURSOR);
    for (who, e) in refusals(&w) {
        let text = e.to_string();
        assert!(matches!(e, OpenError::UnsupportedFormat { .. }), "{who}");
        assert!(!text.contains("newer version"), "{who}: {text}");
        assert!(text.contains("file kind 4, expected 1"), "{who}: {text}");
    }
}

#[test]
fn a_mark_of_a_newer_version_is_refused_with_its_own_versions() {
    let w = World::new("newer-mark");
    block_on(w.open().shutdown()).unwrap();
    let path = Path::new(&w.dir)
        .join(kvik_log::store::LOG_DIR)
        .join(kvik_log::store::MARK);
    let mut bytes = w.fs.read(&path).unwrap();
    let mut first = None;
    for at in SLOT_OFFSETS {
        let slot = &mut bytes[at..at + SLOT_LEN];
        if slot[..8] == kvik_log::mark::MARK_MAGIC {
            slot[8..12].copy_from_slice(&(MARK_VERSION + 1).to_le_bytes());
            let crc = kvik_log::crc::crc32c(&slot[..124]);
            slot[124..].copy_from_slice(&crc.to_le_bytes());
            first.get_or_insert(at as u64);
        }
    }
    assert!(first.is_some());
    w.fs.poke(&path, 0, &bytes);
    for (who, e) in refusals(&w) {
        let text = e.to_string();
        let OpenError::UnsupportedFormat {
            file,
            found,
            supported,
            offset,
            detail,
        } = e
        else {
            panic!("{who}: {text}");
        };
        assert_eq!(file, path, "{who}");
        assert_eq!((found, supported), (4, 3), "{who}");
        assert_eq!(offset, first, "{who}");
        assert!(detail.starts_with(NEWER_VERSION), "{who}: {detail}");
        assert!(
            detail.contains("mark version 4 (supported: 3)"),
            "{who}: {detail}"
        );
    }
    assert_eq!(w.fs.read(&path).unwrap(), bytes);
}

#[test]
fn an_unknown_critical_element_says_a_newer_version_wrote_the_file() {
    let w = World::new("newer-element");
    block_on(w.open().shutdown()).unwrap();
    let dir = Path::new(&w.dir);
    let path = dir.join(kvik_log::store::MANIFEST);
    let store_id = kvik_log::store::read_descriptor(&*w.fs, dir)
        .unwrap()
        .store_id;
    let m = kvik_log::manifest::read_manifest(&w.fs.read(&path).unwrap(), &store_id).unwrap();
    // An empty record (A.14: a 24-byte prefix, then fields) with an unknown critical field 7 of four bytes.
    let mut body = [0u8; 32];
    body[..8].copy_from_slice(&(m.last_epoch() + 1).to_le_bytes());
    body[24..28].copy_from_slice(&[7, 0, 4, 0]);
    let mut block = Vec::new();
    let empty = kvik_files::record::record_type::EMPTY;
    kvik_log::block::encode_block(empty, 0, &body, &mut block).unwrap();
    w.fs.poke(&path, m.valid_end as usize, &block);
    let before = w.fs.read(&path).unwrap();
    for (who, e) in refusals(&w) {
        let text = e.to_string();
        let OpenError::UnsupportedFormat {
            file,
            found,
            supported,
            ..
        } = e
        else {
            panic!("{who}: {text}");
        };
        assert_eq!(file, path, "{who}");
        assert_eq!(found, supported, "{who}");
        assert!(text.contains(NEWER_VERSION), "{who}: {text}");
        assert!(text.contains("field 7 of entry type"), "{who}: {text}");
        assert!(!text.contains("has format"), "{who}: {text}");
    }
    assert_eq!(w.fs.read(&path).unwrap(), before);
}

/// A store stopped by a power loss, with the segment in use, its bytes and the end of its last batch.
fn segment_in_use(name: &str) -> (World, std::path::PathBuf, Vec<u8>, usize) {
    let mut w = World::new(name);
    let s = w.open();
    let id = block_on(s.define_series(common::durable::gauge("plant/line-1/power"))).unwrap();
    for t in 0..3 {
        block_on(s.emit(&[common::durable::num(id, t, 1.5)])).unwrap();
    }
    w.power_loss(s);
    // The segment created ahead holds no block.
    let mut used = w.segments();
    used.retain(|(p, b)| p.extension().is_some_and(|e| e == "open") && b[HEADER_LEN] != 0);
    let [(path, bytes)] = <[_; 1]>::try_from(used).unwrap();
    let mut end = HEADER_LEN;
    while bytes[end] != 0 {
        let body = u32::from_le_bytes(bytes[end + 4..end + 8].try_into().unwrap());
        end += 16 + (body as usize).next_multiple_of(8);
    }
    (w, path, bytes, end)
}

/// Blocks of the reserved type `0x03` (`format.md` A.4), critical and valid.
fn reserved_blocks(n: u8) -> Vec<u8> {
    let mut out = Vec::new();
    for k in 1..=n {
        kvik_log::block::encode_block(0x03, 0, &[k; 32], &mut out).unwrap();
    }
    out
}

/// Replaces every batch by reserved blocks alone.
fn only_reserved(w: &World, path: &Path, end: usize) {
    w.fs.poke(path, HEADER_LEN, &vec![0; end - HEADER_LEN]);
    w.fs.poke(path, HEADER_LEN, &reserved_blocks(4));
}

fn assert_segment_refused(w: &World, path: &Path, versions: (u32, u32), at: usize, what: &str) {
    let manifest = Path::new(&w.dir).join(kvik_log::store::MANIFEST);
    let before = [path, &manifest].map(|p| w.fs.read(p).unwrap());
    let e = block_on(kvik::Store::open(w.config())).map(|_| ());
    let Err(OpenError::UnsupportedFormat {
        file,
        found,
        supported,
        offset,
        detail,
    }) = e
    else {
        panic!("{e:?}");
    };
    assert_eq!(file, path);
    assert_eq!((found, supported), versions);
    assert_eq!(offset, Some(at as u64));
    assert!(detail.contains(what), "{detail}");
    let after = [path, &manifest].map(|p| w.fs.read(p).unwrap());
    assert!(before == after, "a refused start wrote to a file");
}

#[test]
fn a_reserved_block_after_valid_batches_is_refused_and_nothing_is_written() {
    let (w, path, _, end) = segment_in_use("reserved-after");
    w.fs.poke(&path, end, &reserved_blocks(1));
    assert_segment_refused(&w, &path, (1, 1), end, "block type 0x03");
}

#[test]
fn a_segment_of_only_reserved_blocks_is_refused_at_its_first() {
    let (w, path, _, end) = segment_in_use("reserved-only");
    only_reserved(&w, &path, end);
    assert_segment_refused(&w, &path, (1, 1), 64, "block type 0x03");
}

/// Under major 1 the damage ahead of the first reserved block would be read as a loss (Q-13059).
#[test]
fn a_segment_of_major_two_is_refused_before_its_damaged_first_block_is_read() {
    let (w, path, bytes, end) = segment_in_use("reserved-major");
    only_reserved(&w, &path, end);
    w.fs.poke(&path, HEADER_LEN + 20, &[0xFF]);
    let mut h = FileHeader::decode(&bytes[..HEADER_LEN]).unwrap();
    h.format_major = 2;
    w.fs.poke(&path, 0, &h.encode());
    assert_segment_refused(&w, &path, (2, 1), 0, "format major version 2");
}

#[test]
fn a_misnamed_segment_is_reported_before_a_generation_mismatch() {
    let (w, path) = unlisted_segment("misnamed-generation", |h| h.generation += 1);
    match block_on(kvik::Store::open(w.config())) {
        Err(OpenError::Misnamed { file, .. }) => {
            assert_eq!(Path::new(&file).file_name(), path.file_name())
        }
        other => panic!("{:?}", other.map(|_| ())),
    }
    match kvik::Reader::open(kvik::ReaderConfig::new(&w.dir).env(w.env())) {
        Err(OpenError::Misnamed { file, .. }) => {
            assert_eq!(Path::new(&file).file_name(), path.file_name(), "reader")
        }
        other => panic!("reader: {:?}", other.map(|_| ())),
    }
}
