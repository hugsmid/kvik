//! The manifest rebuild at a writer's open, before the log's start (restore design Amendments 2 and 3; `spec.md` §7
//! Manifest). Runs under the writer's lock; with a readable manifest it reads and writes nothing more.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileRef, kind};
use kvik_files::image::read as read_image;
use kvik_files::rebuild::{
    Finality, LocalFile, LocalState, RebuildManifestError, Verdict, Verifier, rebuild_manifest,
};
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::manifest::{ManifestError, read_manifest};
use kvik_log::mark::read_mark;
use kvik_log::store::{LEASES_DIR, LOG_DIR, MANIFEST, MARK};

use super::super::compact::read_whole;
use super::local_scan::scan;
use crate::error::OpenError;

/// A rebuild this open made: its record's epoch and the outputs it held, carried by value into the manifest writer
/// because the hold lived only in the dropped appender (C.2 step 4).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Rebuilt {
    /// The rebuild record's identity epoch.
    pub(crate) epoch: u64,
    /// Outputs no valid record names whose inputs are all local (Q-2122).
    pub(crate) held: BTreeSet<FileRef>,
}

/// Judges no output against its inputs before the log's start (Q-8295): every run is `CannotSay`, no file is touched.
pub(crate) struct NoContext;

impl Verifier for NoContext {
    fn verify(&self, _: &[&LocalFile], _: &[&LocalFile]) -> Verdict {
        Verdict::CannotSay
    }
}

/// Rebuilds `MANIFEST` when the log's own parser finds a corrupt record (Q-8270); anything else is left to the log's
/// start. One attempt per open.
pub(crate) fn rebuild_if_corrupt(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    wall: i64,
) -> Result<Option<Rebuilt>, OpenError> {
    let path = dir.join(MANIFEST);
    let bytes = match read(fs, &path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(OpenError::Io { path, source: e }),
    };
    if !matches!(
        read_manifest(&bytes, &store_id),
        Err(ManifestError::Corrupt(_))
    ) {
        return Ok(None);
    }
    let io_err = |path: &Path, source| OpenError::Io {
        path: path.to_path_buf(),
        source,
    };
    let files = scan(fs, dir, store_id).map_err(|e| io_err(dir, e))?;
    if unrestated_input(&bytes, &store_id, &files) {
        return Err(OpenError::Corrupt { file: path });
    }
    let leases = dir.join(LEASES_DIR);
    let lease_epoch =
        kvik_log::lease::highest_epoch(fs, &leases, &store_id).map_err(|e| io_err(&leases, e))?;
    let mark = dir.join(LOG_DIR).join(MARK);
    let mark_file_id = match read(fs, &mark) {
        Ok(b) => read_mark(&b, &store_id)
            .ok()
            .flatten()
            .map_or(0, |(_, s)| s.file_id),
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(io_err(&mark, e)),
    };
    let state = LocalState {
        files: &files,
        losses: &[],
        lease_epoch,
        mark_file_id,
    };
    let (appender, plan) =
        rebuild_manifest(fs, dir, store_id, state, &NoContext, Finality::Final, wall).map_err(
            |e| match e {
                RebuildManifestError::Io(e)
                | RebuildManifestError::Write(kvik_files::rebuild::WriteError::Io(e))
                | RebuildManifestError::Open(kvik_files::appender::OpenError::Io(e)) => {
                    io_err(&path, e)
                }
                _ => OpenError::Corrupt { file: path.clone() },
            },
        )?;
    drop(appender);
    debug_assert!(plan.discard.is_empty(), "I-21");
    Ok(Some(Rebuilt {
        epoch: plan.rebuild_epoch,
        held: plan.held.into_iter().collect(),
    }))
}

/// Q-8510: a log segment a valid record names as an input that no valid record lists and no local file restates was
/// listed by the corrupt record alone and may be released; a final rebuild would drop the rows only its outputs hold
/// (I-15), so the open is refused as before. Revisit with the copy source (Q-8272).
fn unrestated_input(bytes: &[u8], store_id: &[u8; 16], files: &[LocalFile]) -> bool {
    let Ok(image) = read_image(bytes, store_id) else {
        return false;
    };
    let Ok(old) = Catalogue::replay(image.records()) else {
        return false;
    };
    let local: BTreeSet<FileRef> = files.iter().map(|f| f.description.file_ref()).collect();
    old.files()
        .flat_map(|e| &e.description.inputs)
        .any(|i| i.kind == kind::LOG_SEGMENT && old.file(*i).is_none() && !local.contains(i))
}

fn read(fs: &dyn Fs, path: &Path) -> io::Result<Vec<u8>> {
    read_whole(&*fs.open(path, OpenMode::Read)?)
}
