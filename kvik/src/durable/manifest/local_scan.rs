//! The local scan of a manifest rebuild (`spec.md` §7 step 1; restore design Amendment 3 C.3): every file that
//! describes itself, read from the file alone. Never reads `MANIFEST`, never writes.

use std::io;
use std::path::Path;

use kvik_chunk::file::{CompactedFile, Identity};
use kvik_files::rebuild::{LocalFile, Place};
use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::name::SegmentName;
use kvik_log::store::LOG_DIR;
use kvik_log::writer::{DescribeError, describe_sealed};
use sha2::{Digest, Sha256};

use super::super::compact::{describe, layout, read_whole};
use super::listing::description;
use kvik_files::name::{DATA_DIR, parse_compacted};

/// The quarantine directory under the store directory.
pub(crate) const QUARANTINE_DIR: &str = "quarantine";

/// Every valid local file under `log/`, `data/` and `quarantine/`, each once with its place. A file that does not
/// describe itself or does not verify is not listed; an unsealed segment is never listed (C.3 note a). A read error
/// is returned, never taken for a file that does not verify (Q-8511).
pub(crate) fn scan(fs: &dyn Fs, dir: &Path, store_id: [u8; 16]) -> io::Result<Vec<LocalFile>> {
    let mut out = Vec::new();
    for (sub, place) in [
        (LOG_DIR, Place::Hot),
        (DATA_DIR, Place::Hot),
        (QUARANTINE_DIR, Place::Quarantine),
    ] {
        let d = dir.join(sub);
        let names = match fs.read_dir(&d) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for e in names
            .into_iter()
            .filter(|e| !kvik_log::fs::is_side_name(&e.name))
        {
            if let Some(f) = segment(fs, &d, store_id, &e.name)? {
                out.push(LocalFile { place, ..f });
            } else if let Some(f) = compacted(fs, &d, store_id, &e.name)? {
                out.push(LocalFile { place, ..f });
            }
        }
    }
    Ok(out)
}

fn segment(fs: &dyn Fs, d: &Path, store_id: [u8; 16], name: &str) -> io::Result<Option<LocalFile>> {
    let Some(n) = SegmentName::parse(name).filter(|n| n.sealed) else {
        return Ok(None);
    };
    let id = SegmentIdentity {
        store_id,
        file_id: n.file_id,
        generation: n.generation,
    };
    let f = match describe_sealed(fs, d, &id) {
        Ok(f) => f,
        Err(DescribeError::Io(e)) => return Err(e),
        Err(_) => return Ok(None),
    };
    Ok(Some(LocalFile {
        description: description(&f),
        place: Place::Hot,
        verified: true,
        layout: None,
    }))
}

/// Verified under Q-8299's default: it opens under the identity its name gives; the canonical check is not run.
fn compacted(
    fs: &dyn Fs,
    d: &Path,
    store_id: [u8; 16],
    name: &str,
) -> io::Result<Option<LocalFile>> {
    let Some((generation, file_id)) = parse_compacted(name) else {
        return Ok(None);
    };
    let bytes = read_whole(
        &*fs.open(&d.join(name), OpenMode::Read)?,
        kvik_log::fs::NO_LIMIT,
    )?;
    let sha256 = <[u8; 32]>::from(Sha256::digest(&bytes));
    let id = Identity {
        store_id,
        generation,
        file_id,
    };
    let Ok(f) = CompactedFile::open(bytes, &id, None) else {
        return Ok(None);
    };
    let l = f.layout();
    Ok(Some(LocalFile {
        description: describe(&l, sha256),
        place: Place::Hot,
        verified: true,
        layout: Some(layout(&l)),
    }))
}
