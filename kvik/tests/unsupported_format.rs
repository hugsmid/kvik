//! A file of a newer major version is a version refusal that names the file and the version found, never damage
//! (`format.md` A.3, A.18; Q-7060).

mod common;

use std::path::Path;

use common::block_on;
use common::durable::World;
use kvik::OpenError;
use kvik_log::header::{FileHeader, HEADER_LEN};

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
            ..
        }) => {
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
