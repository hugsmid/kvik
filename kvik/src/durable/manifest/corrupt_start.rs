//! The manifest rebuild at a writer's open, before the log's start (restore design Amendments 2 and 3; `spec.md` §7
//! Manifest). Runs under the writer's lock; with a readable manifest it reads and writes nothing more.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileRef, kind};
use kvik_files::image::{Image, ReadError, read as read_image};
use kvik_files::rebuild::{
    Finality, LocalFile, LocalState, RebuildManifestError, Verdict, Verifier, rebuild_manifest,
};
use kvik_log::fs::{Fs, OpenMode};
use kvik_log::manifest::{ManifestError, read_manifest};
use kvik_log::mark::read_mark;
use kvik_log::name::SegmentName;
use kvik_log::store::{LEASES_DIR, LOG_DIR, MANIFEST, MARK};

use super::local_scan::scan;
use super::sealed_losses::sealed_losses;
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
    let torn = match read_manifest(&bytes, &store_id) {
        Err(ManifestError::Corrupt(_)) => false,
        Ok(read) if read.torn => true,
        _ => return Ok(None),
    };
    // The log's parser stops at the corrupt record; a version refusal after it is not the rebuild's to leave out (Q-7300).
    let image = match read_image(&bytes, &store_id) {
        Err(ReadError::Unsupported(e)) => return Err(OpenError::unsupported(path, &e)),
        r => r.ok(),
    };
    let io_err = |path: &Path, source| OpenError::Io {
        path: path.to_path_buf(),
        source,
    };
    let files = scan(fs, dir, store_id).map_err(|e| io_err(dir, e))?;
    let present = segments_by_name(fs, dir).map_err(|e| io_err(dir, e))?;
    // Q-13861: with only a torn tail, a segment the scan leaves out for its damage is met by the log's start, as at a
    // plain restart. Under a corrupt record it counts as gone.
    let Some(image) = image else {
        return Err(OpenError::Corrupt { file: path });
    };
    let excused = if torn { &present } else { &BTreeSet::new() };
    if unrestated_input(&image, &files, &present, excused) {
        return Err(match damaged_input(&image, &files, &present) {
            Some((s, lost_whole)) if !torn => OpenError::CorruptBesideDamaged {
                file: path,
                segment: segment_path(fs, dir, s).map_err(|e| io_err(dir, e))?,
                lost_whole,
            },
            _ => OpenError::Corrupt { file: path },
        });
    }
    // Q-8640: a torn tail is the log start's to truncate, once truncating it leaves every row accounted for.
    if torn {
        return Ok(None);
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
    let losses = sealed_losses(fs, dir, store_id, &files).map_err(|e| io_err(dir, e))?;
    let state = LocalState {
        files: &files,
        losses: &losses,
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

/// Q-8510, Q-8640: judged from what the rebuild would leave. A log segment that is not local and is listed with no
/// valid residence record and no valid record's file restating it, or is an input of a valid record's file and listed nowhere, or is an input of a local
/// compacted file no valid record names, may hold rows only the lost records accounted for; a final rebuild would
/// drop them (I-15), so the open is refused as before. Revisit with the copy source (Q-8272).
/// A segment in `excused` is not gone.
fn unrestated_input(
    image: &Image,
    files: &[LocalFile],
    present: &BTreeSet<FileRef>,
    excused: &BTreeSet<FileRef>,
) -> bool {
    let Ok(old) = Catalogue::replay_valid(image.records()) else {
        return true;
    };
    let local: BTreeSet<FileRef> = files.iter().map(|f| f.description.file_ref()).collect();
    let gone =
        |s: &FileRef| s.kind == kind::LOG_SEGMENT && !local.contains(s) && !excused.contains(s);
    let restated: BTreeSet<FileRef> = old
        .files()
        .flat_map(|e| e.description.inputs.iter().copied())
        .collect();
    // Q-13009: a withdrawn segment, or one whose withdrawal was the lost record, is accounted for by its losses. One
    // still in `log/` that the scan leaves out is damaged, and waits for its bytes or the manifest (Q-12745).
    let listed_unreleased = old.files().any(|e| {
        let s = e.description.file_ref();
        gone(&s)
            && !old.released().contains_key(&s)
            && !restated.contains(&s)
            && !old.is_withdrawn(s)
            && (present.contains(&s) || !old.losses_hold(&e.description))
    });
    let named_input_unlisted = old
        .files()
        .flat_map(|e| &e.description.inputs)
        .any(|i| gone(i) && old.file(*i).is_none());
    let unnamed_input_gone = files
        .iter()
        .filter(|f| old.file(f.description.file_ref()).is_none())
        .flat_map(|f| &f.description.inputs)
        .any(|i| gone(i) && !old.is_withdrawn(*i));
    // Q-8821: a retired compacted file that no valid local file holds and no file restates, over inputs not all
    // local, was retired by a loss record; with no valid record naming it lost, the start cannot state it again.
    // A live one is still read, and its damage is reported there.
    let unlisted_file_loss = old.files().any(|e| {
        let f = e.description.file_ref();
        f.kind == kind::COMPACTED
            && !e.is_live()
            && !local.contains(&f)
            && !restated.contains(&f)
            && !old.is_lost_file(f)
            && e.description.inputs.iter().any(gone)
    });
    listed_unreleased || named_input_unlisted || unnamed_input_gone || unlisted_file_loss
}

/// The first damaged segment in `log/` that has [`unrestated_input`] refuse, where such segments are the only cause;
/// and whether removing its file ends its part, recorded losses holding all of it (Q-13009).
fn damaged_input(
    image: &Image,
    files: &[LocalFile],
    present: &BTreeSet<FileRef>,
) -> Option<(FileRef, bool)> {
    if unrestated_input(image, files, present, present) {
        return None;
    }
    let local: BTreeSet<FileRef> = files.iter().map(|f| f.description.file_ref()).collect();
    present.difference(&local).find_map(|s| {
        let mut others = present.clone();
        others.remove(s);
        unrestated_input(image, files, present, &others)
            .then(|| (*s, !unrestated_input(image, files, &others, &others)))
    })
}

fn segment_path(fs: &dyn Fs, dir: &Path, s: FileRef) -> io::Result<PathBuf> {
    let log = dir.join(LOG_DIR);
    let names = fs.read_dir(&log)?;
    let of = |n: &str| SegmentName::parse(n).is_some_and(|n| n.file_id == s.file_id);
    let found = names.iter().find(|e| of(&e.name));
    found
        .map(|e| log.join(&e.name))
        .ok_or_else(|| io::ErrorKind::NotFound.into())
}

/// The segments with a file in `log/`, readable or not.
fn segments_by_name(fs: &dyn Fs, dir: &Path) -> io::Result<BTreeSet<FileRef>> {
    let names = match fs.read_dir(&dir.join(LOG_DIR)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        r => r?,
    };
    Ok(names
        .iter()
        .filter_map(|e| SegmentName::parse(&e.name))
        .map(|n| FileRef {
            kind: kind::LOG_SEGMENT,
            file_id: n.file_id,
        })
        .collect())
}

fn read(fs: &dyn Fs, path: &Path) -> io::Result<Vec<u8>> {
    kvik_log::manifest::read_open(&*fs.open(path, OpenMode::Read)?)
}
