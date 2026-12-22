//! The open-time check of unlisted sealed segments' headers against their names (format.md A.12): a misnamed segment
//! refuses the open, and an identical copy of another sealed segment under a further name is set aside.

use std::path::{Path, PathBuf};

use crate::directory::catalogue::read_exact_at;
use crate::fs::{Fs, OpenMode, read_file};
use crate::header::{FileHeader, HEADER_LEN};
use crate::manifest::MAX_MANIFEST_FILE;
use crate::name::SegmentName;
use crate::store::StoreError;

/// What the check found for the sealed segments of a store.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SealedCheck {
    /// (generation, file id) of identical copies of another sealed segment, to be left out of the log.
    pub duplicates: Vec<(u32, u64)>,
}

impl SealedCheck {
    /// Whether the segment named `n` stays in the log: it is no duplicate set aside.
    pub fn keeps(&self, n: &SegmentName) -> bool {
        !self.duplicates.contains(&(n.generation, n.file_id))
    }
}

/// Checks the header of each sealed segment for which `unlisted` holds against its name. A header that cannot be read
/// or does not decode is left to the segment's own checks (`segment_unreadable`, `segment_damaged`). A header naming
/// another sealed segment whose header agrees with its own name makes the file a duplicate of it when the bytes are
/// equal; any other disagreement refuses with [`StoreError::SegmentMisnamed`].
pub fn check_sealed(
    fs: &dyn Fs,
    store_id: [u8; 16],
    sealed: &[(SegmentName, PathBuf)],
    unlisted: impl Fn(&SegmentName) -> bool,
) -> Result<SealedCheck, StoreError> {
    let agrees = |n: &SegmentName, h: &FileHeader| {
        h.store_id == store_id && h.file_id == n.file_id && h.generation == n.generation
    };
    let mut out = SealedCheck::default();
    for (name, path) in sealed.iter().filter(|(n, _)| unlisted(n)) {
        let Some(h) = header_of(fs, path) else {
            continue;
        };
        refuse_version(path, &h)?;
        if agrees(name, &h) {
            continue;
        }
        let original = sealed.iter().find(|(n, p)| {
            p != path
                && n.file_id == h.file_id
                && n.generation == h.generation
                && header_of(fs, p).is_some_and(|oh| agrees(n, &oh))
        });
        if h.store_id == store_id
            && let Some((_, op)) = original
            && identical(fs, path, op)
        {
            out.duplicates.push((name.generation, name.file_id));
            continue;
        }
        let detail = if h.store_id != store_id {
            "the header names another store".to_owned()
        } else if h.file_id != name.file_id {
            format!(
                "file_id is {} in the header, {} in the name",
                h.file_id, name.file_id
            )
        } else {
            format!(
                "generation is {} in the header, {} in the name",
                h.generation, name.generation
            )
        };
        return Err(StoreError::SegmentMisnamed {
            file: path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            detail,
        });
    }
    Ok(out)
}

/// A newer `format_major` or a kind other than a log segment is a version refusal, judged before the name (A.3).
fn refuse_version(path: &Path, h: &FileHeader) -> Result<(), StoreError> {
    let error = if h.format_major > crate::FORMAT_MAJOR {
        crate::FormatError::Unsupported {
            offset: 0,
            element: crate::Element::FormatMajor(h.format_major),
        }
    } else if h.kind != crate::header::kind::LOG_SEGMENT {
        crate::FormatError::WrongKind {
            found: h.kind,
            expected: crate::header::kind::LOG_SEGMENT,
        }
    } else {
        return Ok(());
    };
    let file = path
        .file_name()
        .map_or_else(PathBuf::new, |n| Path::new(crate::store::LOG_DIR).join(n));
    Err(StoreError::unsupported(file, error))
}

fn header_of(fs: &dyn Fs, path: &Path) -> Option<FileHeader> {
    let f = fs.open(path, OpenMode::Read).ok()?;
    let mut b = [0u8; HEADER_LEN];
    read_exact_at(&*f, &mut b, 0)?;
    FileHeader::decode(&b)
}

/// Whether both files read whole and hold the same bytes; a failed read is not identical.
fn identical(fs: &dyn Fs, a: &Path, b: &Path) -> bool {
    let len = |p: &Path| fs.open(p, OpenMode::Read).and_then(|f| f.len()).ok();
    match (len(a), len(b)) {
        (Some(x), Some(y)) if x == y => {}
        _ => return false,
    }
    let read = |p: &Path| crate::fs::read_file(fs, p, crate::reader::MAX_SEGMENT_FILE);
    match (read(a), read(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// [`check_sealed`] for the store in `dir`, over the sealed segments no manifest record lists; for a reader, which
/// sets no duplicate aside (it reads by position, through the original).
pub fn check_store(fs: &dyn Fs, dir: &Path) -> Result<(), StoreError> {
    let store_id = crate::store::read_descriptor(fs, dir)?.store_id;
    let listed = match read_file(fs, &dir.join(crate::store::MANIFEST), MAX_MANIFEST_FILE) {
        Ok(b) => crate::manifest::read_manifest(&b, &store_id)
            .map(|m| crate::manifest::listed_segments(&b, &m))
            .unwrap_or_default(),
        Err(_) => Default::default(),
    };
    let log_dir = dir.join(crate::store::LOG_DIR);
    let mut sealed: Vec<(SegmentName, PathBuf)> = crate::fs::read_dir_or_absent(fs, &log_dir)?
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| {
            SegmentName::parse(&e.name)
                .filter(|n| n.sealed)
                .map(|n| (n, log_dir.join(&e.name)))
        })
        .collect();
    sealed.sort();
    check_sealed(fs, store_id, &sealed, |n| {
        !listed.contains(&(n.generation, n.file_id))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::MemFs;
    use crate::header::kind;

    const STORE: [u8; 16] = [7; 16];

    #[test]
    fn a_store_whose_log_cannot_be_listed_fails_the_check() {
        let fs = std::sync::Arc::new(MemFs::new());
        let new = crate::store::NewStore {
            store_id: STORE,
            created_at: 0,
            site_zone: "Etc/UTC".into(),
            tzdata: "2026a".into(),
            software: "test".into(),
        };
        crate::store::StoreDir::open(fs.clone(), Path::new("s"), Some(&new)).unwrap();
        check_store(&*fs, Path::new("s")).unwrap();
        fs.fail_nth(
            crate::fs::FaultOp::ReadDir,
            "s/log",
            0,
            std::io::ErrorKind::PermissionDenied,
        );
        assert!(check_store(&*fs, Path::new("s")).is_err());
    }

    fn segment(
        fs: &MemFs,
        generation: u32,
        file_id: u64,
        header: (u32, u64),
    ) -> (SegmentName, PathBuf) {
        let mut h = FileHeader::new(kind::LOG_SEGMENT, header.0, header.1, 0, STORE);
        h.base_sequence = 1;
        let mut b = h.encode().to_vec();
        b.extend_from_slice(&[0xAB; 100]);
        let name = format!("{generation:08x}-{file_id:016x}.kvl");
        let path = PathBuf::from("log").join(&name);
        let f = fs.open(&path, OpenMode::CreateNew).unwrap();
        f.write_at(&b, 0).unwrap();
        (SegmentName::parse(&name).unwrap(), path)
    }

    #[test]
    fn a_copy_in_another_generation_is_set_aside_by_generation_and_file_id() {
        let fs = MemFs::new();
        fs.create_dir_all(Path::new("log")).unwrap();
        let original = segment(&fs, 1, 5, (1, 5));
        let copy_bytes = fs.read(&original.1).unwrap();
        let name = "00000002-0000000000000005.kvl";
        let path = PathBuf::from("log").join(name);
        let f = fs.open(&path, OpenMode::CreateNew).unwrap();
        f.write_at(&copy_bytes, 0).unwrap();
        let copy = (SegmentName::parse(name).unwrap(), path);
        let sealed = vec![copy.clone(), original.clone()];
        let c = check_sealed(&fs, STORE, &sealed, |_| true).unwrap();
        assert_eq!(c.duplicates, vec![(2, 5)]);
        assert!(!c.keeps(&copy.0));
        assert!(c.keeps(&original.0));
    }

    #[test]
    fn a_header_that_cannot_be_read_is_left_to_the_segments_own_checks() {
        let fs = MemFs::new();
        fs.create_dir_all(Path::new("log")).unwrap();
        let a = segment(&fs, 1, 2, (1, 3));
        fs.fail_reads(Some("0000000000000002"));
        assert_eq!(
            check_sealed(&fs, STORE, &[a], |_| true).unwrap(),
            SealedCheck::default()
        );
    }
}
