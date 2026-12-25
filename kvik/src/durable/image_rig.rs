//! A store image written byte for byte without a writer, so a test can hold manifest states a writer never leaves
//! (Q-7440, Q-7093, Q-7861): manifest records (and so the catalogue and layouts) and any other file of the store.

use std::path::{Path, PathBuf};

use kvik_files::record::Record;
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::header::HEADER_LEN;
use kvik_log::store::MANIFEST;

/// See the module documentation.
#[derive(Clone, Debug)]
pub(crate) struct StoreImage {
    header: Vec<u8>,
    /// The manifest's records, in file order.
    pub(crate) records: Vec<Record>,
    files: Vec<(PathBuf, Vec<u8>)>,
}

impl StoreImage {
    /// The image of the manifest `bytes` of store `store_id`, to change before writing it back.
    pub(crate) fn of_manifest(bytes: &[u8], store_id: &[u8; 16]) -> Self {
        let image = kvik_files::image::read(bytes, store_id).expect("a readable manifest");
        assert!(!image.is_corrupt(), "a whole manifest");
        StoreImage {
            header: bytes[..HEADER_LEN].to_vec(),
            records: image.records().cloned().collect(),
            files: Vec::new(),
        }
    }

    /// The image of the manifest of the store in `dir`.
    pub(crate) fn read(fs: &dyn Fs, dir: &Path) -> Self {
        let id = kvik_log::store::read_descriptor(fs, dir)
            .expect("a store")
            .store_id;
        let f = fs.open(&dir.join(MANIFEST), OpenMode::Read).unwrap();
        Self::of_manifest(
            &crate::durable::compact::read_whole(&*f, kvik_log::fs::NO_LIMIT).unwrap(),
            &id,
        )
    }

    /// The same image with `r` appended.
    pub(crate) fn push(mut self, r: Record) -> Self {
        self.records.push(r);
        self
    }

    /// The same image with a file of `bytes` at `path`, relative to the store directory: a chunk file or any other.
    pub(crate) fn file(mut self, path: impl Into<PathBuf>, bytes: Vec<u8>) -> Self {
        self.files.push((path.into(), bytes));
        self
    }

    /// The manifest's bytes: its header, then each record's encoded block.
    pub(crate) fn manifest(&self) -> Vec<u8> {
        let mut out = self.header.clone();
        for r in &self.records {
            out.extend(r.encode().expect("an encodable record"));
        }
        out
    }

    /// Writes the image into `dir`, each file replaced by a new one, durable.
    pub(crate) fn write(&self, fs: &dyn Fs, dir: &Path) {
        put(fs, &dir.join(MANIFEST), &self.manifest());
        for (path, bytes) in &self.files {
            put(fs, &dir.join(path), bytes);
        }
        fs.sync_dir(dir).unwrap();
    }
}

/// Writes the manifest of `image` over the existing one in place, so the file keeps its identity.
pub(crate) fn overwrite_manifest(image: &StoreImage, fs: &dyn Fs, dir: &Path) {
    let bytes = image.manifest();
    let f = fs.open(&dir.join(MANIFEST), OpenMode::ReadWrite).unwrap();
    f.set_len(0).unwrap();
    f.write_at(&bytes, 0).unwrap();
    f.sync_all().unwrap();
}

fn put(fs: &dyn Fs, path: &Path, bytes: &[u8]) {
    match fs.remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => panic!("{e}"),
        _ => {}
    }
    let f = fs.open(path, OpenMode::CreateNew).unwrap();
    f.write_at(bytes, 0).unwrap();
    f.sync_all().unwrap();
}
